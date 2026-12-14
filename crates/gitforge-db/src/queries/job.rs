//! // Job Queries
//!
//! //_job query implementations.

//! [domain] query implementations.

use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::queries::shared::*;
use crate::Pool;
use chrono::{DateTime, Utc};
use gitforge_common::{Error, Result};
use gitforge_common::{JobId, PipelineRunId, RunnerId};
use sqlx::Row;
use uuid::Uuid;

pub struct JobQueries;

/// Maximum size of one runner log append.
pub const MAX_JOB_LOG_CHUNK_BYTES: usize = 64 * 1024;
/// Maximum durable log volume retained for one job.
pub const MAX_JOB_LOG_BYTES: i64 = 16 * 1024 * 1024;

fn is_retryable_log_append_error(error: &Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("database is locked")
        || message.contains("database table is locked")
        || message.contains("database is deadlocked")
        || message.contains("unique constraint failed: job_log_chunks")
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct JobLogChunk {
    pub sequence: i64,
    pub chunk: String,
    pub created_at: String,
}

/// One expired-running row as read by the timeout watchdog: the job id plus
/// the runner/lease/heartbeat/started stamps its reconciliation receipt
/// carries as provenance (F-series audit 2026-10-11).
type ExpiredJobRow = (
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

impl JobQueries {
    /// Total durable job rows, for the metrics entity gauges.
    pub async fn count_all(pool: &Pool) -> Result<i64> {
        let row = sqlx::query("SELECT COUNT(*) FROM jobs")
            .fetch_one(pool.pool())
            .await
            .map_err(|e| Error::database(format!("job count failed: {e}")))?;
        Ok(row.get::<i64, _>(0))
    }

    /// Append multiple log chunks atomically in one transaction.
    ///
    /// Each chunk is validated against the same per-chunk and total-volume
    /// limits as [`Self::append_log_with_lease`]; the whole batch commits or
    /// rolls back — a partial append is never durable. Empty chunks are
    /// treated as no-ops (mirroring the single-chunk path); a batch with no
    /// non-empty chunks returns `Ok(None)`.
    ///
    /// `Ok(Some(first_sequence))` returns the sequence of the first inserted
    /// chunk; `Ok(None)` means the job is missing, terminal, or fenced.
    pub async fn append_log_chunks_with_lease(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        chunks: &[&str],
    ) -> Result<Option<i64>> {
        const MAX_APPEND_ATTEMPTS: usize = 5;
        for attempt in 0..MAX_APPEND_ATTEMPTS {
            match Self::append_log_chunks_with_lease_once(pool, id, runner_id, lease_token, chunks)
                .await
            {
                Ok(result) => return Ok(result),
                Err(error)
                    if attempt + 1 < MAX_APPEND_ATTEMPTS
                        && is_retryable_log_append_error(&error) =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(5 * (attempt as u64 + 1)))
                        .await;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("log batch append retry loop must return")
    }
    async fn append_log_chunks_with_lease_once(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        chunks: &[&str],
    ) -> Result<Option<i64>> {
        // Empty chunks are no-ops; drop them up front so a batch with no
        // real content is a cheap no-op, not a transaction.
        let chunks: Vec<&str> = chunks.iter().copied().filter(|c| !c.is_empty()).collect();
        if chunks.is_empty() {
            return Ok(None);
        }
        for chunk in &chunks {
            if chunk.len() > MAX_JOB_LOG_CHUNK_BYTES {
                return Err(Error::invalid_input(format!(
                    "job log chunk exceeds {MAX_JOB_LOG_CHUNK_BYTES} bytes"
                )));
            }
        }
        let batch_bytes: usize = chunks.iter().map(|c| c.len()).sum();
        if batch_bytes > MAX_JOB_LOG_BYTES as usize {
            return Err(Error::invalid_input(format!(
                "job log batch exceeds {MAX_JOB_LOG_BYTES} bytes"
            )));
        }
        let mut conn = acquire_timed(pool.pool()).await.map_err(|e| {
            Error::database(format!("failed to acquire log append connection: {e}"))
        })?;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .map_err(|e| Error::database(format!("failed to begin log append: {e}")))?;
        let Some(job) = sqlx::query("SELECT runner_id, lease_token, status FROM jobs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| Error::database(format!("failed to authorize log append: {e}")))?
        else {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Ok(None);
        };
        let assigned_runner: Option<String> = job.get("runner_id");
        let current_token: Option<String> = job.get("lease_token");
        let status: String = job.get("status");
        if assigned_runner.as_deref() != Some(&runner_id.to_string())
            || current_token.as_deref() != Some(lease_token)
            || !matches!(status.as_str(), "assigned" | "running")
        {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Ok(None);
        }
        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(length(chunk)), 0) FROM job_log_chunks WHERE job_id = ?",
        )
        .bind(id.to_string())
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| Error::database(format!("failed to measure job logs: {e}")))?;
        if total + batch_bytes as i64 > MAX_JOB_LOG_BYTES {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Err(Error::invalid_input(format!(
                "job logs exceed {MAX_JOB_LOG_BYTES} bytes"
            )));
        }
        let base_sequence: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sequence), -1) + 1 FROM job_log_chunks WHERE job_id = ?",
        )
        .bind(id.to_string())
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| Error::database(format!("failed to allocate log sequence: {e}")))?;
        for (offset, chunk) in chunks.iter().enumerate() {
            sqlx::query(
                "INSERT INTO job_log_chunks (job_id, sequence, chunk, created_at) VALUES (?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(base_sequence + offset as i64)
            .bind(*chunk)
            .bind(Utc::now().to_rfc3339())
            .execute(&mut *conn)
            .await
            .map_err(|e| Error::database(format!("failed to append job log: {e}")))?;
        }
        sqlx::query("COMMIT")
            .execute(&mut *conn)
            .await
            .map_err(|e| Error::database(format!("failed to commit log append: {e}")))?;
        Ok(Some(base_sequence))
    }

    /// Append a log chunk only when the runner still owns the active lease.
    /// `None` means the job is missing, terminal, or fenced by another lease.
    pub async fn append_log_with_lease(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        chunk: &str,
    ) -> Result<Option<i64>> {
        // Runner output can arrive concurrently for stdout and stderr. SQLite
        // transactions are deferred by default, so concurrent writers can
        // both observe the same MAX(sequence) and one loses on the composite
        // primary key. Retry only the two transient write races; lease and
        // validation errors must remain immediate and observable.
        const MAX_APPEND_ATTEMPTS: usize = 5;
        for attempt in 0..MAX_APPEND_ATTEMPTS {
            match Self::append_log_with_lease_once(pool, id, runner_id, lease_token, chunk).await {
                Ok(result) => return Ok(result),
                Err(error)
                    if attempt + 1 < MAX_APPEND_ATTEMPTS
                        && is_retryable_log_append_error(&error) =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(5 * (attempt as u64 + 1)))
                        .await;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("log append retry loop must return")
    }

    async fn append_log_with_lease_once(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        chunk: &str,
    ) -> Result<Option<i64>> {
        if chunk.is_empty() {
            return Ok(None);
        }
        if chunk.len() > MAX_JOB_LOG_CHUNK_BYTES {
            return Err(Error::invalid_input(format!(
                "job log chunk exceeds {MAX_JOB_LOG_CHUNK_BYTES} bytes"
            )));
        }

        // Take SQLite's write lock before the authorization and sequence
        // reads. A deferred transaction lets concurrent appenders all read
        // the same MAX(sequence), then contend while upgrading to a writer;
        // SQLite can report that upgrade as `database is deadlocked` even
        // with a busy timeout. BEGIN IMMEDIATE serializes only this short
        // append transaction and keeps the lease check plus sequence
        // allocation atomic.
        let mut conn = acquire_timed(pool.pool()).await.map_err(|e| {
            Error::database(format!("failed to acquire log append connection: {e}"))
        })?;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .map_err(|e| Error::database(format!("failed to begin log append: {e}")))?;
        let Some(job) = sqlx::query("SELECT runner_id, lease_token, status FROM jobs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| Error::database(format!("failed to authorize log append: {e}")))?
        else {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Ok(None);
        };

        let assigned_runner: Option<String> = job.get("runner_id");
        let current_token: Option<String> = job.get("lease_token");
        let status: String = job.get("status");
        if assigned_runner.as_deref() != Some(&runner_id.to_string())
            || current_token.as_deref() != Some(lease_token)
            || !matches!(status.as_str(), "assigned" | "running")
        {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Ok(None);
        }

        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(length(chunk)), 0) FROM job_log_chunks WHERE job_id = ?",
        )
        .bind(id.to_string())
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| Error::database(format!("failed to measure job logs: {e}")))?;
        if total + chunk.len() as i64 > MAX_JOB_LOG_BYTES {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Err(Error::invalid_input(format!(
                "job logs exceed {MAX_JOB_LOG_BYTES} bytes"
            )));
        }

        let sequence: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sequence), -1) + 1 FROM job_log_chunks WHERE job_id = ?",
        )
        .bind(id.to_string())
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| Error::database(format!("failed to allocate log sequence: {e}")))?;
        sqlx::query(
            "INSERT INTO job_log_chunks (job_id, sequence, chunk, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(sequence)
        .bind(chunk)
        .bind(Utc::now().to_rfc3339())
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(format!("failed to append job log: {e}")))?;
        sqlx::query("COMMIT")
            .execute(&mut *conn)
            .await
            .map_err(|e| Error::database(format!("failed to commit log append: {e}")))?;
        Ok(Some(sequence))
    }

    /// Read durable log chunks in append order.
    pub async fn list_logs(pool: &Pool, id: JobId) -> Result<Vec<JobLogChunk>> {
        let rows = sqlx::query(
            "SELECT sequence, chunk, created_at FROM job_log_chunks WHERE job_id = ? ORDER BY sequence ASC",
        )
        .bind(id.to_string())
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list job logs: {e}")))?;
        Ok(rows
            .into_iter()
            .map(|row| JobLogChunk {
                sequence: row.get("sequence"),
                chunk: row.get("chunk"),
                created_at: row.get("created_at"),
            })
            .collect())
    }

    /// Check a runner lease without mutating job state.
    pub async fn lease_is_active(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> Result<bool> {
        let row = sqlx::query(
            "SELECT 1 FROM jobs WHERE id = ? AND runner_id = ? AND lease_token = ? AND status IN ('assigned', 'running')",
        )
        .bind(id.to_string())
        .bind(runner_id.to_string())
        .bind(lease_token)
        .fetch_optional(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to check job lease: {e}")))?;
        Ok(row.is_some())
    }

    /// Record a per-job liveness proof from the executing runner (#243).
    ///
    /// The write is lease-gated exactly like start/complete, so a stale or
    /// superseded token can never refresh anything. A delivered job
    /// heartbeat also refreshes the OWNING runner's `last_heartbeat` and
    /// recovers it from `offline` (never from `busy`): the request arrived
    /// over the same scheduler endpoint as the global heartbeat, so it is
    /// direct evidence the runner is alive and in contact. Under host load
    /// this is what keeps a healthy long build from being fenced while its
    /// runner's coarser global heartbeat happens to starve.
    pub async fn heartbeat(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> Result<bool> {
        let mut transaction = begin_immediate(pool.pool(), "job heartbeat").await?;
        let now = Utc::now().to_rfc3339();
        let job = sqlx::query(
            "UPDATE jobs SET heartbeat_at = ? WHERE id = ? AND runner_id = ? AND lease_token = ? AND status IN ('assigned', 'running')",
        )
        .bind(&now)
        .bind(id.to_string())
        .bind(runner_id.to_string())
        .bind(lease_token)
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to record job heartbeat: {e}")))?;
        if job.rows_affected() != 1 {
            // Dropping the transaction rolls it back: nothing to undo.
            return Ok(false);
        }
        sqlx::query(
            "UPDATE runners SET last_heartbeat = ?, status = CASE WHEN status = 'offline' THEN 'online' ELSE status END WHERE id = ?",
        )
        .bind(&now)
        .bind(runner_id.to_string())
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to refresh runner heartbeat: {e}")))?;
        transaction
            .commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit job heartbeat: {e}")))?;
        Ok(true)
    }

    /// Persist the scheduler's in-memory lease so durable lease validation
    /// (which reads this row) accepts the lease handed to the runner.
    /// Returns whether a row was updated.
    pub async fn sync_lease(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE jobs SET runner_id = ?, lease_token = ?, status = 'assigned' WHERE id = ? AND status IN ('queued', 'assigned')",
        )
        .bind(runner_id.to_string())
        .bind(lease_token)
        .bind(id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to sync job lease: {e}")))?;
        Ok(result.rows_affected() > 0)
    }

    /// Return the existing submission record for a scoped idempotency key.
    pub async fn get_idempotency(
        pool: &Pool,
        scope: &str,
        idempotency_key: &str,
    ) -> Result<Option<(JobId, String)>> {
        let row = sqlx::query(
            "SELECT job_id, request_fingerprint FROM job_idempotency_keys WHERE scope = ? AND idempotency_key = ?",
        )
        .bind(scope)
        .bind(idempotency_key)
        .fetch_optional(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to get job idempotency key: {e}")))?;
        row.map(|row| {
            let job_id = Uuid::parse_str(&row.get::<String, _>("job_id"))
                .map(JobId::from)
                .map_err(|e| Error::database(format!("invalid stored idempotent job ID: {e}")))?;
            Ok((job_id, row.get("request_fingerprint")))
        })
        .transpose()
    }

    /// Reserve an idempotency key. SQLite's conflict result makes this safe
    /// when multiple control-plane retries arrive concurrently.
    pub async fn reserve_idempotency(
        pool: &Pool,
        scope: &str,
        idempotency_key: &str,
        request_fingerprint: &str,
        job_id: JobId,
    ) -> Result<bool> {
        let result = sqlx::query(
            "INSERT OR IGNORE INTO job_idempotency_keys (scope, idempotency_key, request_fingerprint, job_id, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(scope)
        .bind(idempotency_key)
        .bind(request_fingerprint)
        .bind(job_id.to_string())
        .bind(Utc::now().to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to reserve job idempotency key: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Release a reservation when the first job-row write fails before the
    /// submission has become executable. This avoids poisoning a client key
    /// after a transient database failure.
    pub async fn delete_idempotency(pool: &Pool, scope: &str, idempotency_key: &str) -> Result<()> {
        sqlx::query("DELETE FROM job_idempotency_keys WHERE scope = ? AND idempotency_key = ?")
            .bind(scope)
            .bind(idempotency_key)
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to release job idempotency key: {e}")))?;
        Ok(())
    }

    /// Create a new job
    pub async fn create(pool: &Pool, job: &crate::models::Job) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO jobs (id, pipeline_run_id, name, status, runner_id, started_at, finished_at, retry_count, created_at, commands, image, workspace_path, container_working_dir, step_working_directories, working_dir, timeout_secs, result_json, lane, deferred_reason, runs_on)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(job.id.to_string())
        .bind(job.pipeline_run_id.to_string())
        .bind(&job.name)
        .bind(&job.status)
        .bind(job.runner_id.map(|id| id.to_string()))
        .bind(job.started_at.map(|dt| dt.to_rfc3339()))
        .bind(job.finished_at.map(|dt| dt.to_rfc3339()))
        .bind(job.retry_count)
        .bind(job.created_at.to_rfc3339())
        .bind(serde_json::to_string(&job.commands).unwrap_or_else(|_| "[]".to_string()))
        .bind(&job.image)
        .bind(&job.workspace_path)
        .bind(&job.container_working_dir)
        .bind(serde_json::to_string(&job.step_working_directories).unwrap_or_else(|_| "[]".to_string()))
        .bind(&job.working_dir)
        .bind(i64::try_from(job.timeout_secs).unwrap_or(i64::MAX))
        .bind(&job.result_json)
        .bind(job.lane.as_str())
        .bind(&job.deferred_reason)
        .bind(serde_json::to_string(&job.runs_on).unwrap_or_else(|_| "[]".to_string()))
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create job: {e}")))?;
        Ok(())
    }

    /// Create the job row for an enqueue, or open the queue gate on the row
    /// durable planning already wrote.
    ///
    /// Since durable DAG planning (R6.1), a run's full job set is persisted
    /// as `pending` rows at trigger time; the enqueue that actually releases
    /// a job to a runner must then fill in the execution definition and flip
    /// the status rather than fail on the duplicate id. The conflict update
    /// deliberately touches only the definition columns and the status: the
    /// planned row's name, timestamps, and retry count stay authoritative.
    pub async fn create_or_open_queue(pool: &Pool, job: &crate::models::Job) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO jobs (id, pipeline_run_id, name, status, runner_id, started_at, finished_at, retry_count, created_at, commands, image, workspace_path, container_working_dir, step_working_directories, working_dir, timeout_secs, result_json, lane, deferred_reason, runs_on)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                status = 'queued',
                commands = excluded.commands,
                image = excluded.image,
                workspace_path = excluded.workspace_path,
                container_working_dir = excluded.container_working_dir,
                step_working_directories = excluded.step_working_directories,
                working_dir = excluded.working_dir,
                timeout_secs = excluded.timeout_secs,
                lane = excluded.lane,
                deferred_reason = NULL,
                runs_on = excluded.runs_on
            "#,
        )
        .bind(job.id.to_string())
        .bind(job.pipeline_run_id.to_string())
        .bind(&job.name)
        .bind("queued")
        .bind(job.runner_id.map(|id| id.to_string()))
        .bind(job.started_at.map(|dt| dt.to_rfc3339()))
        .bind(job.finished_at.map(|dt| dt.to_rfc3339()))
        .bind(job.retry_count)
        .bind(job.created_at.to_rfc3339())
        .bind(serde_json::to_string(&job.commands).unwrap_or_else(|_| "[]".to_string()))
        .bind(&job.image)
        .bind(&job.workspace_path)
        .bind(&job.container_working_dir)
        .bind(serde_json::to_string(&job.step_working_directories).unwrap_or_else(|_| "[]".to_string()))
        .bind(&job.working_dir)
        .bind(i64::try_from(job.timeout_secs).unwrap_or(i64::MAX))
        .bind(&job.result_json)
        .bind(job.lane.as_str())
        .bind(&job.deferred_reason)
        .bind(serde_json::to_string(&job.runs_on).unwrap_or_else(|_| "[]".to_string()))
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to enqueue job: {e}")))?;
        Ok(())
    }

    /// Get a job by ID
    pub async fn get(pool: &Pool, id: JobId) -> Result<Option<crate::models::Job>> {
        let row = sqlx::query("SELECT * FROM jobs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get job: {e}")))?;

        row.map(hydrate_job).transpose()
    }

    /// Load several jobs by id in one query.
    ///
    /// The scheduler reconciles every queued and assigned job against the
    /// durable rows each tick (cancellation, F24 terminal-run checks). One
    /// query per job serialized the tick behind dozens of round trips under
    /// load; a single `json_each` read answers them all, matching the
    /// `PipelineRunQueries::get_many` pattern.
    pub async fn get_many(
        pool: &Pool,
        ids: &[JobId],
    ) -> Result<std::collections::HashMap<JobId, crate::models::Job>> {
        let mut loaded = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(loaded);
        }

        let encoded =
            serde_json::to_string(&ids.iter().map(ToString::to_string).collect::<Vec<String>>())
                .map_err(|e| Error::database(format!("failed to encode job ids: {e}")))?;

        let rows = sqlx::query("SELECT * FROM jobs WHERE id IN (SELECT value FROM json_each(?))")
            .bind(encoded)
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to load jobs: {e}")))?;

        for row in rows {
            let job = hydrate_job(row)?;
            loaded.insert(job.id, job);
        }

        Ok(loaded)
    }

    /// Update job status
    pub async fn update_status(pool: &Pool, id: JobId, status: &str) -> Result<()> {
        sqlx::query("UPDATE jobs SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to update job status: {e}")))?;
        Ok(())
    }

    /// Move a job to `queued`, but only while it is not live.
    ///
    /// A job a runner holds is `assigned` or `running`, and that durable
    /// status is the invariant every later write is fenced by: the
    /// heartbeat, the start, and the completion are all gated on it. An
    /// enqueue that demotes such a row to `queued` takes the lease away
    /// from the runner that holds it - the heartbeat is refused, the row
    /// becomes dispatchable again, the scheduler rotates the lease token,
    /// and the completion is rejected (GF-12, measured 2026-11-05 on the
    /// GitForge CI service: a running job was demoted by a duplicate
    /// enqueue, and three executions of that job were then rejected with
    /// `completion_persistence_failed` before the job was fenced as
    /// `runner_lost_while_running`).
    ///
    /// Returns whether a row changed. `false` means the job is live (or
    /// terminal) and must not be queued again.
    pub async fn mark_queued_if_dispatchable(pool: &Pool, id: JobId) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE jobs SET status = 'queued' WHERE id = ? AND status IN ('pending', 'queued')",
        )
        .bind(id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to mark job queued: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Cancel every never-dispatched (`pending`/`queued`) job of one run and
    /// return how many rows changed.
    ///
    /// When a run's lifecycle ends in `failed`/`cancelled`, the rows that
    /// were planned but never dispatched must not outlive it: the run is
    /// terminal, so nothing will ever release their stage, and a zombie
    /// `pending` row both misstates the run's history and keeps `GET
    /// /pipeline-runs/{id}/jobs` showing work that can never run. Only
    /// runner-untouched states are swept, matching `cancel_doomed_rows` —
    /// `assigned`/`running` rows belong to the runner lifecycle.
    pub async fn cancel_unclaimed_for_run(pool: &Pool, run_id: PipelineRunId) -> Result<u64> {
        let result = sqlx::query(
            "UPDATE jobs SET status = ?, finished_at = COALESCE(finished_at, ?) \
             WHERE pipeline_run_id = ? AND status IN ('pending', 'queued')",
        )
        .bind(JobStatus::Cancelled.as_str())
        .bind(Utc::now().to_rfc3339())
        .bind(run_id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to cancel unclaimed jobs: {e}")))?;
        Ok(result.rows_affected())
    }

    /// Cancel every never-dispatched (`pending`/`queued`) job row whose run
    /// is already terminal, across all runs at once.
    ///
    /// A row under a terminal run can never be dispatched again, so it is
    /// inert garbage that keeps job counts wrong forever — the durable
    /// complement to the per-run sweeps performed at finalization time,
    /// catching rows stranded by paths that predate those sweeps (observed
    /// 2026-10-07: 1478 such rows accumulated under failed/cancelled runs).
    /// Only `pending`/`queued` rows are touched: `assigned`/`running` rows
    /// belong to the runner lifecycle and are reaped by the lease and
    /// timeout machinery.
    pub async fn cancel_unclaimed_in_terminal_runs(pool: &Pool) -> Result<u64> {
        let result = sqlx::query(
            "UPDATE jobs SET status = ?, finished_at = COALESCE(finished_at, ?) \
             WHERE status IN ('pending', 'queued') AND pipeline_run_id IN \
             (SELECT id FROM pipeline_runs WHERE status IN \
             ('succeeded', 'failed', 'cancelled', 'timed_out', 'timeout', 'timed-out'))",
        )
        .bind(JobStatus::Cancelled.as_str())
        .bind(Utc::now().to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to cancel jobs under terminal runs: {e}")))?;
        Ok(result.rows_affected())
    }

    /// Requeue an assigned job and clear its runner fencing token.
    ///
    /// A scheduler may have already persisted `queued` while retaining a
    /// stale runner assignment (for example, after a runner-loss recovery
    /// race). Treat that state as requeueable too; leaving `runner_id` set
    /// prevents the next scheduler tick from assigning the job elsewhere.
    pub async fn requeue(pool: &Pool, id: JobId) -> Result<()> {
        sqlx::query(
            "UPDATE jobs SET status = 'queued', runner_id = NULL, started_at = NULL, lease_token = NULL WHERE id = ? AND status IN ('pending', 'queued', 'assigned', 'running') AND runner_id IS NOT NULL",
        )
        .bind(id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to requeue job: {e}")))?;
        Ok(())
    }

    /// Requeue a job for a retry on a different runner after an
    /// infrastructure failure. Only a row actually assigned to
    /// `excluded_runner` is eligible: the lease proves this runner owned the
    /// attempt being retried. The row leaves the failed runner so the
    /// scheduler's eligibility filter can steer the retry elsewhere.
    pub async fn requeue_after_infrastructure_failure(
        pool: &Pool,
        id: JobId,
        excluded_runner: RunnerId,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE jobs SET status = 'queued', runner_id = NULL, started_at = NULL, lease_token = NULL WHERE id = ? AND status IN ('assigned', 'running') AND runner_id = ?",
        )
        .bind(id.to_string())
        .bind(excluded_runner.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to requeue job after infrastructure failure: {e}")))?;
        Ok(result.rows_affected() > 0)
    }

    /// Grade a running job as failed after its runner was lost.
    ///
    /// Runner-loss handling must never requeue a `running` row: the original
    /// sandbox may still be executing, and a second execution of the same job
    /// would race it (duplicate containers, duelling log appends, rejected
    /// completions). Fencing the row as failed matches the recovery contract
    /// of `requeue_inflight` for running rows and lets the pipeline finalize
    /// deterministically; the abandoned-container reconciler collects the
    /// orphaned sandbox after its grace period.
    pub async fn fail_lost(pool: &Pool, id: JobId) -> Result<()> {
        sqlx::query(
            "UPDATE jobs SET status = 'failed', runner_id = NULL, lease_token = NULL, finished_at = ?, result_json = ? WHERE id = ? AND status = 'running'",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(r#"{"status":"failed","reason":"runner_lost_while_running"}"#)
        .bind(id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to fence lost job: {e}")))?;
        Ok(())
    }

    /// Persist the executable definition for a job. This is intentionally
    /// separate from status transitions so queueing remains idempotent.
    pub async fn set_definition(
        pool: &Pool,
        id: JobId,
        commands: &[String],
        working_dir: Option<&str>,
    ) -> Result<()> {
        Self::set_definition_with_image(pool, id, commands, "rust:latest", working_dir).await
    }

    pub async fn set_definition_with_image(
        pool: &Pool,
        id: JobId,
        commands: &[String],
        image: &str,
        working_dir: Option<&str>,
    ) -> Result<()> {
        Self::set_definition_with_image_and_timeout(pool, id, commands, image, working_dir, 300)
            .await
    }

    pub async fn set_definition_with_image_and_timeout(
        pool: &Pool,
        id: JobId,
        commands: &[String],
        image: &str,
        working_dir: Option<&str>,
        timeout_secs: u64,
    ) -> Result<()> {
        Self::set_definition_full(
            pool,
            id,
            commands,
            image,
            working_dir,
            None,
            working_dir,
            &[],
            timeout_secs,
            gitforge_common::Lane::default(),
            &[],
        )
        .await
    }

    /// Persist the execution definition plus the job's scheduling lane
    /// (#338). The lane rides the same update as the definition so the
    /// enqueue path writes it once, atomically with the commands it
    /// governs.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_definition_full(
        pool: &Pool,
        id: JobId,
        commands: &[String],
        image: &str,
        workspace_path: Option<&str>,
        container_working_dir: Option<&str>,
        working_dir: Option<&str>,
        step_working_directories: &[Option<String>],
        timeout_secs: u64,
        lane: gitforge_common::Lane,
        runs_on: &[String],
    ) -> Result<()> {
        let commands_json = serde_json::to_string(commands)
            .map_err(|e| Error::database(format!("failed to encode job commands: {e}")))?;
        let step_working_directories_json = serde_json::to_string(step_working_directories)
            .map_err(|e| {
                Error::database(format!("failed to encode step working directories: {e}"))
            })?;
        let timeout_secs = i64::try_from(timeout_secs)
            .map_err(|_| Error::invalid_input("job timeout exceeds database range"))?;
        sqlx::query(
            "UPDATE jobs SET commands = ?, image = ?, workspace_path = ?, container_working_dir = ?, working_dir = ?, step_working_directories = ?, timeout_secs = ?, lane = ?, runs_on = ? WHERE id = ?",
        )
            .bind(commands_json)
            .bind(image)
            .bind(workspace_path)
            .bind(container_working_dir)
            .bind(working_dir)
            .bind(step_working_directories_json)
            .bind(timeout_secs)
            .bind(lane.as_str())
            .bind(serde_json::to_string(runs_on).map_err(|e| {
                Error::database(format!("failed to encode job capability requirements: {e}"))
            })?)
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to persist job definition: {e}")))?;
        Ok(())
    }

    /// Persist a terminal execution receipt. A repeated identical completion
    /// is idempotent; a conflicting completion is rejected.
    pub async fn complete(pool: &Pool, id: JobId, status: &str, result_json: &str) -> Result<()> {
        let existing = Self::get(pool, id).await?;
        if let Some(job) = existing {
            if let Some(current) = JobStatus::from_str(&job.status) {
                if current.is_terminal() {
                    if job.result_json.as_deref() == Some(result_json) {
                        return Ok(());
                    }
                    return Err(Error::invalid_input(
                        "job already has a different terminal receipt",
                    ));
                }
            }
        } else {
            return Err(Error::not_found("job", id));
        }

        sqlx::query("UPDATE jobs SET status = ?, finished_at = ?, result_json = ? WHERE id = ?")
            .bind(status)
            .bind(Utc::now().to_rfc3339())
            .bind(result_json)
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to persist job receipt: {e}")))?;
        Ok(())
    }

    /// Assign a runner to a job
    pub async fn assign(pool: &Pool, id: JobId, runner_id: RunnerId) -> Result<()> {
        sqlx::query("UPDATE jobs SET runner_id = ?, status = 'assigned' WHERE id = ?")
            .bind(runner_id.to_string())
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to assign job: {e}")))?;
        Ok(())
    }

    /// Atomically assign a queued job and advance its durable fencing
    /// generation. A false result means another scheduler won the race.
    pub async fn assign_with_lease(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE jobs SET runner_id = ?, status = 'assigned', lease_token = ?, lease_generation = lease_generation + 1, deferred_reason = NULL WHERE id = ? AND status IN ('pending', 'queued') AND runner_id IS NULL AND EXISTS (SELECT 1 FROM runners WHERE id = ? AND paused = 0)",
        )
        .bind(runner_id.to_string())
        .bind(lease_token)
        .bind(id.to_string())
        .bind(runner_id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to assign job lease: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Return a runner's still-unstarted assignment to the queue only when
    /// its exact durable lease matches. This is used when host-level
    /// admission changes after assignment but before the runner claims work.
    /// A concurrent start wins by changing status to `running`; a stale
    /// runner or lease cannot requeue another execution.
    pub async fn defer_assigned_with_lease(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        reason: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE jobs SET status = 'queued', runner_id = NULL, started_at = NULL, lease_token = NULL, deferred_reason = ? WHERE id = ? AND status = 'assigned' AND runner_id = ? AND lease_token = ?",
        )
        .bind(reason)
        .bind(id.to_string())
        .bind(runner_id.to_string())
        .bind(lease_token)
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to defer assigned job: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Record why the assigner deferred a queued job (#338). The value is
    /// advisory — read back through queue status so a queued job explains
    /// its wait — and is cleared to NULL by the assignment update.
    pub async fn set_deferred_reason(pool: &Pool, id: JobId, reason: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE jobs SET deferred_reason = ? WHERE id = ? AND status = 'queued'")
            .bind(reason)
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to set job deferred reason: {e}")))?;
        Ok(())
    }

    /// Persist the assigned-to-running lifecycle transition.
    pub async fn start(pool: &Pool, id: JobId) -> Result<()> {
        sqlx::query(
            "UPDATE jobs SET status = 'running', started_at = COALESCE(started_at, ?) WHERE id = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to start job: {e}")))?;
        Ok(())
    }

    /// Start a job only when the durable runner lease still matches.
    pub async fn start_with_lease(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE jobs SET status = 'running', started_at = COALESCE(started_at, ?) WHERE id = ? AND runner_id = ? AND lease_token = ? AND status = 'assigned' AND EXISTS (SELECT 1 FROM runners WHERE id = ? AND paused = 0)",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id.to_string())
        .bind(runner_id.to_string())
        .bind(lease_token)
        .bind(runner_id.to_string())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to start job with lease: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Complete a job only when the durable runner lease still matches. The
    /// lease is cleared as part of the same conditional update, fencing late
    /// completion messages after reassignment or terminal transition.
    pub async fn complete_with_lease(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        status: &str,
        result_json: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE jobs SET status = ?, finished_at = ?, result_json = ?, lease_token = NULL WHERE id = ? AND runner_id = ? AND lease_token = ? AND status IN ('assigned', 'running')",
        )
        .bind(status)
        .bind(Utc::now().to_rfc3339())
        .bind(result_json)
        .bind(id.to_string())
        .bind(runner_id.to_string())
        .bind(lease_token)
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to complete job with lease: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Complete a leased job and enqueue its external publication atomically.
    /// Both writes share one SQLite transaction, so a publication enqueue
    /// failure cannot leave a terminal job without durable publication work.
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_with_lease_and_publication(
        pool: &Pool,
        id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        status: &str,
        result_json: &str,
        provider: &str,
        kind: &str,
        payload: &str,
    ) -> Result<bool> {
        if provider.is_empty() || kind.is_empty() || payload.is_empty() {
            return Err(Error::invalid_input("publication fields must not be empty"));
        }
        let mut tx = begin_immediate(pool.pool(), "completion").await?;
        let updated = sqlx::query(
            "UPDATE jobs SET status = ?, finished_at = ?, result_json = ?, lease_token = NULL WHERE id = ? AND runner_id = ? AND lease_token = ? AND status IN ('assigned', 'running')",
        )
        .bind(status)
        .bind(Utc::now().to_rfc3339())
        .bind(result_json)
        .bind(id.to_string())
        .bind(runner_id.to_string())
        .bind(lease_token)
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::database(format!("failed to complete job: {e}")))?;
        if updated.rows_affected() != 1 {
            return Ok(false);
        }
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT OR IGNORE INTO publication_outbox (id, job_id, provider, kind, payload, state, attempts, next_attempt_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'pending', 0, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(id.to_string())
        .bind(provider)
        .bind(kind)
        .bind(payload)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::database(format!("failed to enqueue publication: {e}")))?;
        let stored: String = sqlx::query_scalar(
            "SELECT payload FROM publication_outbox WHERE job_id = ? AND provider = ? AND kind = ?",
        )
        .bind(id.to_string())
        .bind(provider)
        .bind(kind)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| Error::database(format!("failed to verify publication: {e}")))?;
        if stored != payload {
            return Err(Error::invalid_input(
                "publication already exists with a conflicting payload",
            ));
        }
        tx.commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit completion: {e}")))?;
        Ok(true)
    }

    /// Persist an operator cancellation as a terminal job transition.
    ///
    /// Idempotent: a row that already reached a terminal state is left
    /// untouched and reported as success. The single conditional UPDATE
    /// replaces the old read-then-write pair, which could clobber a
    /// concurrently-completed job back into `cancelled` (the check and the
    /// write were two separate statements with no status guard). The write
    /// goes through `persist_with_retry` because it sits on the API's
    /// interactive path — through a write storm it used to 500 with
    /// "Failed to persist cancellation" while the busy timeout expired.
    pub async fn cancel(pool: &Pool, id: JobId, result_json: &str) -> Result<()> {
        let cancelled = persist_with_retry(|| async {
            sqlx::query(
                "UPDATE jobs SET status = 'cancelled', finished_at = ?, result_json = ? \
                 WHERE id = ? AND status IN ('pending', 'queued', 'assigned', 'running')",
            )
            .bind(Utc::now().to_rfc3339())
            .bind(result_json)
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to cancel job: {e}")))
        })
        .await?;
        if cancelled.rows_affected() > 0 {
            return Ok(());
        }
        // Nothing was updated: the row is either already terminal
        // (idempotent success — an operator double-click, or the scheduler
        // racing the API to the same verdict) or does not exist.
        match Self::get(pool, id).await? {
            Some(_) => Ok(()),
            None => Err(Error::not_found("job", id)),
        }
    }

    /// List jobs by pipeline run
    pub async fn list_by_run(
        pool: &Pool,
        run_id: PipelineRunId,
    ) -> Result<Vec<crate::models::Job>> {
        let rows =
            sqlx::query("SELECT * FROM jobs WHERE pipeline_run_id = ? ORDER BY created_at ASC")
                .bind(run_id.to_string())
                .fetch_all(pool.pool())
                .await
                .map_err(|e| Error::database(format!("failed to list jobs: {e}")))?;

        let jobs = rows
            .into_iter()
            .map(hydrate_job)
            .collect::<Result<Vec<_>>>()?;

        Ok(jobs)
    }

    /// List jobs that are dispatchable right now: durably `queued` and
    /// waiting for a runner.
    ///
    /// Planned rows (durable DAG planning) sit at `pending` until the engine
    /// releases their dependency stage, so they are deliberately excluded —
    /// scheduler recovery loads this list verbatim, and a planned row that
    /// leaked into it would be dispatched before its predecessors finished.
    ///
    /// The read is bounded: the queue is consumed oldest-first, so the
    /// window advances as rows are claimed, and no poll has to carry the
    /// whole backlog. An unbounded read of a large backlog was the reason a
    /// dispatch poll could outlive the runner's own 30 s client timeout.
    pub async fn list_dispatchable(pool: &Pool) -> Result<Vec<crate::models::Job>> {
        let rows = sqlx::query(
            "SELECT * FROM jobs WHERE status = 'queued' ORDER BY created_at ASC LIMIT ?",
        )
        .bind(DISPATCHABLE_PAGE_SIZE)
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list dispatchable jobs: {e}")))?;

        let jobs = rows
            .into_iter()
            .map(hydrate_job)
            .collect::<Result<Vec<_>>>()?;

        Ok(jobs)
    }

    /// Count the jobs in one status.
    ///
    /// The queue listing is bounded so a poll cannot carry the whole
    /// backlog, so the exact queue depth has to be counted separately: an
    /// index-only count over the status column answers it without reading
    /// the rows.
    pub async fn count_by_status(pool: &Pool, status: &str) -> Result<i64> {
        let row = sqlx::query("SELECT COUNT(*) AS count FROM jobs WHERE status = ?")
            .bind(status)
            .fetch_one(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to count jobs by status: {e}")))?;

        let count: i64 = row
            .try_get("count")
            .map_err(|e| Error::database(format!("failed to read job count: {e}")))?;

        Ok(count)
    }

    /// List every job currently recorded as running, with its durable lease
    /// token. This is the restart re-adoption source (#243): rows the restart
    /// fence deliberately left alive must be mirrored back into the scheduler
    /// so their runners can finish reporting against the durable lease.
    pub async fn list_running(pool: &Pool) -> Result<Vec<crate::models::Job>> {
        let rows =
            sqlx::query("SELECT * FROM jobs WHERE status = 'running' ORDER BY created_at ASC")
                .fetch_all(pool.pool())
                .await
                .map_err(|e| Error::database(format!("failed to list running jobs: {e}")))?;

        let jobs = rows
            .into_iter()
            .map(hydrate_job)
            .collect::<Result<Vec<_>>>()?;

        Ok(jobs)
    }

    /// The most recent job starts with their queued→started latency, newest
    /// first — the bounded per-job dispatch-latency sample behind
    /// `/queue/status` (R6.4). Latency is computed from the stored RFC 3339
    /// timestamps; a row whose timestamps fail to parse is skipped rather
    /// than corrupting the sample.
    pub async fn recent_dispatch_latencies(pool: &Pool, limit: i64) -> Result<Vec<(JobId, i64)>> {
        let rows = sqlx::query(
            "SELECT j.id AS job_id, j.started_at AS started_at, j.created_at AS created_at \
             FROM jobs j WHERE j.started_at IS NOT NULL \
             ORDER BY j.started_at DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list dispatch latencies: {e}")))?;

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let job_id = parse_uuid_column(&row, "job_id").ok()?;
                let started_at: String = row.try_get("started_at").ok()?;
                let created_at: String = row.try_get("created_at").ok()?;
                let started = DateTime::parse_from_rfc3339(&started_at).ok()?;
                let created = DateTime::parse_from_rfc3339(&created_at).ok()?;
                let latency = (started - created).num_seconds();
                Some((JobId(job_id), latency))
            })
            .collect())
    }

    /// Recover jobs that were in flight when the scheduler stopped. Assigned
    /// jobs have not started execution and are safe to requeue. Running jobs
    /// are fenced as failed instead of being re-run automatically: the old
    /// runner may still be alive, and requeueing would permit duplicate side
    /// effects without a durable runner-generation lease.
    ///
    /// Since #243 the fence is liveness-gated: a running job whose own proof
    /// of life (`heartbeat_at`, falling back to the runner's heartbeat) is
    /// fresher than `fence_grace_secs` survives the restart. The scheduler
    /// re-adopts those rows into its mirror and their runners complete them
    /// against the durable lease; only jobs that were already silent before
    /// the restart are failed here.
    pub async fn requeue_inflight(pool: &Pool, fence_grace_secs: i64) -> Result<u64> {
        let mut transaction = begin_immediate(pool.pool(), "recovery").await?;
        let queued_with_runner = sqlx::query(
            "UPDATE jobs SET runner_id = NULL, started_at = NULL, lease_token = NULL WHERE status = 'queued' AND runner_id IS NOT NULL",
        )
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to clear queued runner assignments: {e}")))?;
        let assigned = sqlx::query(
            "UPDATE jobs SET status = 'queued', runner_id = NULL, started_at = NULL, lease_token = NULL WHERE status = 'assigned'",
        )
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to requeue assigned jobs: {e}")))?;
        let running = sqlx::query(
            "UPDATE jobs SET status = 'failed', runner_id = NULL, lease_token = NULL, finished_at = ?, result_json = ? WHERE status = 'running' AND id IN (\
                SELECT j.id FROM jobs j LEFT JOIN runners r ON r.id = j.runner_id \
                WHERE j.status = 'running' \
                  AND datetime(COALESCE(j.heartbeat_at, r.last_heartbeat, j.started_at), '+' || ? || ' seconds') <= datetime('now')\
            )",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(r#"{"status":"failed","reason":"scheduler_restart_fenced_running_job"}"#)
        .bind(fence_grace_secs)
        .execute(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to fence running jobs: {e}")))?;
        transaction
            .commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit recovery: {e}")))?;
        Ok(queued_with_runner.rows_affected() + assigned.rows_affected() + running.rows_affected())
    }

    /// Mark running jobs whose persisted deadline has elapsed as timed out.
    /// The status predicate makes this safe against a concurrent completion:
    /// only a still-running job can be reconciled by the watchdog.
    ///
    /// Each expired row is reconciled individually and its forensic trail is
    /// stamped into `result_json` before the lease columns are cleared: which
    /// runner held the job, its lease generation, when it last checked in,
    /// and how far past its deadline the row was. The previous bulk UPDATE
    /// nulled `runner_id` with a static reason, so a timeout with no
    /// runner-side receipt was undiagnosable — no way to tell whether the
    /// runner died mid-job or coasted past the deadline with a live
    /// heartbeat (2026-10-11, F-series audit: every watchdog-reconciled row
    /// carried only `{"status":"timed_out","reason":...}` with runner and
    /// heartbeat NULL). The per-row UPDATE keeps the same status guard as
    /// the bulk form, so a job completing between the listing and the write
    /// keeps its own receipt and the reconcile affects zero rows.
    pub async fn reconcile_expired(pool: &Pool) -> Result<u64> {
        let expired: Vec<ExpiredJobRow> = sqlx::query_as(
            "SELECT id, runner_id, lease_generation, heartbeat_at, started_at FROM jobs \
                 WHERE status = 'running' AND started_at IS NOT NULL \
                 AND datetime(started_at, '+' || timeout_secs || ' seconds') <= datetime('now')",
        )
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list expired jobs: {e}")))?;
        let mut reconciled = 0u64;
        for (job_id, runner_id, lease_generation, heartbeat_at, started_at) in expired {
            let now = Utc::now();
            let heartbeat_age_secs = heartbeat_at.as_deref().and_then(|h| {
                DateTime::parse_from_rfc3339(h)
                    .ok()
                    .map(|h| (now - h.with_timezone(&Utc)).num_seconds())
            });
            let receipt = serde_json::json!({
                "status": "timed_out",
                "reason": "job_timeout_reconciled_by_watchdog",
                "runner_id": runner_id,
                "lease_generation": lease_generation,
                "heartbeat_at": heartbeat_at,
                "started_at": started_at,
                "heartbeat_age_secs": heartbeat_age_secs,
                "reconciled_at": now.to_rfc3339(),
            })
            .to_string();
            let result = sqlx::query(
                "UPDATE jobs SET status = 'timed_out', runner_id = NULL, lease_token = NULL, finished_at = ?, result_json = ? WHERE id = ? AND status = 'running'",
            )
            .bind(now.to_rfc3339())
            .bind(&receipt)
            .bind(&job_id)
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to reconcile expired job {job_id}: {e}")))?;
            reconciled += result.rows_affected();
        }
        Ok(reconciled)
    }

    /// Grade non-terminal job rows that already carry terminal evidence.
    ///
    /// The F21/F23 one-shot-write-loss class could strand a row with its
    /// completion receipt (`finished_at` + `result_json`) persisted while the
    /// status/started-at write was lost; the job never turns terminal, so
    /// `finalize_pipeline_if_terminal` skips the run forever (F31's residual,
    /// repaired by hand for bd5c8664). The verdict is read from the row's own
    /// recorded receipt and the evidence columns are never rewritten;
    /// unrecognized or unparseable evidence fails closed to `failed` so a
    /// stranded run always reaches a terminal grade.
    pub async fn reconcile_evidence_rows(pool: &Pool) -> Result<u64> {
        let stranded: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT id, result_json FROM jobs WHERE status IN ('pending', 'queued', 'assigned', 'running') AND finished_at IS NOT NULL AND result_json IS NOT NULL",
        )
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list evidence-stranded jobs: {e}")))?;
        let mut repaired = 0u64;
        for (job_id, result_json) in stranded {
            let verdict = result_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
                .and_then(|receipt| JobStatus::from_receipt(&receipt))
                .unwrap_or(JobStatus::Failed);
            let result = sqlx::query(
                "UPDATE jobs SET status = ?, runner_id = NULL, lease_token = NULL WHERE id = ? AND status IN ('pending', 'queued', 'assigned', 'running') AND finished_at IS NOT NULL",
            )
            .bind(verdict.as_str())
            .bind(&job_id)
            .execute(pool.pool())
            .await
            .map_err(|e| {
                Error::database(format!("failed to grade evidence-stranded job {job_id}: {e}"))
            })?;
            if result.rows_affected() > 0 {
                tracing::warn!(
                    job = %job_id,
                    verdict = verdict.as_str(),
                    "graded evidence-stranded job from its recorded completion receipt"
                );
                repaired += result.rows_affected();
            }
        }
        Ok(repaired)
    }

    /// Delete terminal jobs older than `retention_days` and their log chunks.
    /// Returns the number of job rows deleted.
    pub async fn prune_old_jobs(pool: &Pool, retention_days: i64) -> Result<u64> {
        let cutoff = (Utc::now() - chrono::Duration::days(retention_days)).to_rfc3339();
        let mut tx = begin_immediate(pool.pool(), "job retention prune").await?;
        // Delete log chunks first (largest table, FK-free).
        sqlx::query(
            "DELETE FROM job_log_chunks WHERE job_id IN (SELECT id FROM jobs WHERE status IN ('cancelled','succeeded','skipped') AND created_at < ?)",
        )
        .bind(&cutoff)
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::database(format!("prune log chunks: {e}")))?;
        let result = sqlx::query(
            "DELETE FROM jobs WHERE status IN ('cancelled','succeeded','skipped') AND created_at < ?",
        )
        .bind(&cutoff)
        .execute(&mut *tx)
        .await
        .map_err(|e| Error::database(format!("prune jobs: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| Error::database(format!("prune commit: {e}")))?;
        Ok(result.rows_affected())
    }
}
