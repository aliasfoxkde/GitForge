//! // Pipeline Trigger Requests
//!
//! trigger query implementations.

//! [domain] query implementations.

use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::Pool;
use gitforge_common::{Error, Result};
use sqlx::Row;
use chrono::{DateTime, Utc};
use uuid::Uuid;
use crate::queries::shared::*;
use gitforge_common::{PipelineId, PipelineRunId, RepoId};


pub struct TriggerRequestQueries;

impl TriggerRequestQueries {
    /// Record a trigger request, or return the in-flight request that
    /// already covers (repo_id, new_hash).
    ///
    /// The second element is `true` when this call created the row. The
    /// dedup covers only `pending`/`processing` rows (partial unique index
    /// `idx_trigger_requests_active`), so the webhook and a manual API
    /// trigger racing on the same commit collapse into one run, while an
    /// explicit re-trigger of an old commit after completion still works.
    pub async fn create_or_existing(
        pool: &Pool,
        request: &crate::models::PipelineTriggerRequest,
    ) -> Result<(crate::models::PipelineTriggerRequest, bool)> {
        if let Some(existing) = Self::find_active(
            pool,
            request.repo_id,
            &request.new_hash,
            request.pipeline_id,
        )
        .await?
        {
            return Ok((existing, false));
        }
        persist_with_retry(|| async {
            let mut transaction =
                begin_immediate(pool.pool(), "trigger request insert").await?;
            let existing_id: Option<String> =
                sqlx::query_scalar(
                    "SELECT id FROM pipeline_trigger_requests \
                     WHERE repo_id = ? AND new_hash = ? \
                     AND COALESCE(pipeline_id, '') = ? \
                     AND status IN ('pending', 'processing') \
                     LIMIT 1",
                )
                .bind(request.repo_id.to_string())
                .bind(&request.new_hash)
                .bind(
                    request
                        .pipeline_id
                        .map_or_default(|id| id.to_string()),
                )
                .fetch_optional(&mut *transaction)
                .await
                .map_err(|e| {
                    Error::database(format!("failed to check trigger request dedup: {e}"))
                })?;
            if let Some(existing_id) = existing_id {
                // Nothing was written; end the transaction and surface the
                // row that already covers this commit.
                transaction
                    .commit()
                    .await
                    .map_err(|e| Error::database(format!("failed to commit dedup check: {e}")))?;
                let existing = Self::get(pool, Uuid::parse_str(&existing_id).map_err(|e| {
                    Error::database(format!("invalid trigger request id: {e}"))
                })?)
                .await?
                .ok_or_else(|| {
                    Error::database("trigger request vanished between check and read".to_string())
                })?;
                return Ok((existing, false));
            }
            sqlx::query(
                r#"
                INSERT INTO pipeline_trigger_requests
                    (id, repo_id, ref_name, old_hash, new_hash, status, run_id, pipeline_id, attempts, error, created_at, updated_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                "#,
            )
            .bind(request.id.to_string())
            .bind(request.repo_id.to_string())
            .bind(&request.ref_name)
            .bind(&request.old_hash)
            .bind(&request.new_hash)
            .bind(&request.status)
            .bind(request.run_id.map(|id| id.to_string()))
            .bind(request.pipeline_id.map(|id| id.to_string()))
            .bind(request.attempts)
            .bind(&request.error)
            .bind(request.created_at.to_rfc3339())
            .bind(request.updated_at.to_rfc3339())
            .execute(&mut *transaction)
            .await
            .map_err(|e| Error::database(format!("failed to insert trigger request: {e}")))?;
            transaction
                .commit()
                .await
                .map_err(|e| Error::database(format!("failed to commit trigger request: {e}")))?;
            Ok((request.clone(), true))
        })
        .await
    }

    /// The in-flight (`pending`/`processing`) request covering (repo, commit),
    /// if any.
    pub async fn find_active(
        pool: &Pool,
        repo_id: RepoId,
        new_hash: &str,
        pipeline_id: Option<PipelineId>,
    ) -> Result<Option<crate::models::PipelineTriggerRequest>> {
        // The dedup key mirrors the partial unique index:
        // COALESCE(pipeline_id, '') so push triggers (NULL pipeline) dedup
        // per (repo, hash) while explicit pipelines dedup per id.
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM pipeline_trigger_requests \
             WHERE repo_id = ? AND new_hash = ? \
             AND COALESCE(pipeline_id, '') = ? \
             AND status IN ('pending', 'processing') \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(repo_id.to_string())
        .bind(new_hash)
        .bind(pipeline_id.map_or_default(|id| id.to_string()))
        .fetch_optional(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to find active trigger request: {e}")))?;
        match id {
            Some(id) => {
                let uuid = Uuid::parse_str(&id)
                    .map_err(|e| Error::database(format!("invalid trigger request id: {e}")))?;
                Self::get(pool, uuid).await
            }
            None => Ok(None),
        }
    }

    /// Fetch one trigger request by id.
    pub async fn get(
        pool: &Pool,
        id: Uuid,
    ) -> Result<Option<crate::models::PipelineTriggerRequest>> {
        let row = sqlx::query("SELECT * FROM pipeline_trigger_requests WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get trigger request: {e}")))?;
        row.map(hydrate_trigger_request).transpose()
    }

    /// Mark a request as being processed by the consumer and count the
    /// attempt. Accepts both `pending` (first pickup, retries) and
    /// `processing` (a redelivery while a previous pass is still counted),
    /// so an at-least-once redelivery never dead-ends on a state mismatch.
    pub async fn mark_processing(pool: &Pool, id: Uuid) -> Result<()> {
        persist_with_retry(|| async {
            sqlx::query(
                "UPDATE pipeline_trigger_requests \
                 SET status = 'processing', attempts = attempts + 1, updated_at = ? \
                 WHERE id = ? AND status IN ('pending', 'processing')",
            )
            .bind(Utc::now().to_rfc3339())
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to mark trigger request processing: {e}")))
        })
        .await?;
        Ok(())
    }

    /// Record the run a request produced. Terminal.
    pub async fn mark_completed(
        pool: &Pool,
        id: Uuid,
        run_id: gitforge_common::PipelineRunId,
    ) -> Result<()> {
        persist_with_retry(|| async {
            sqlx::query(
                "UPDATE pipeline_trigger_requests \
                 SET status = 'completed', run_id = ?, error = NULL, updated_at = ? WHERE id = ?",
            )
            .bind(run_id.to_string())
            .bind(Utc::now().to_rfc3339())
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to complete trigger request: {e}")))
        })
        .await?;
        Ok(())
    }

    /// Record a terminal failure with its cause, and the run row the failure
    /// produced when one exists. Terminal — retry budget is the consumer's
    /// decision to spend by leaving the row `pending` instead; once here,
    /// the failure is visible instead of hollow.
    pub async fn mark_failed(
        pool: &Pool,
        id: Uuid,
        error: &str,
        run_id: Option<gitforge_common::PipelineRunId>,
    ) -> Result<()> {
        persist_with_retry(|| async {
            sqlx::query(
                "UPDATE pipeline_trigger_requests \
                 SET status = 'failed', error = ?, run_id = ?, updated_at = ? WHERE id = ?",
            )
            .bind(error)
            .bind(run_id.map(|id| id.to_string()))
            .bind(Utc::now().to_rfc3339())
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to fail trigger request: {e}")))
        })
        .await?;
        Ok(())
    }

    /// Return a request to `pending` after a retryable failure; the sweep
    /// republishes it once the backoff (the pending-age cutoff) elapses.
    pub async fn mark_retry(pool: &Pool, id: Uuid) -> Result<()> {
        persist_with_retry(|| async {
            sqlx::query(
                "UPDATE pipeline_trigger_requests \
                 SET status = 'pending', updated_at = ? WHERE id = ?",
            )
            .bind(Utc::now().to_rfc3339())
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to retry trigger request: {e}")))
        })
        .await?;
        Ok(())
    }

    /// Recover interrupted requests: `pending` rows older than
    /// `pending_after` (their bus event was lost, or a retry's backoff
    /// elapsed) and `processing` rows older than `processing_after` (the
    /// consumer died mid-run-creation). Both are returned for republication
    /// and stamped `updated_at` so a sweep that outruns the consumer cannot
    /// republish in a tight loop. A crashed `processing` row is demoted back
    /// to `pending`; run creation itself is atomic, so a half-created run is
    /// impossible and the redelivery either finds the completed pipeline or
    /// creates it.
    pub async fn requeue_stale(
        pool: &Pool,
        pending_after: chrono::Duration,
        processing_after: chrono::Duration,
    ) -> Result<Vec<crate::models::PipelineTriggerRequest>> {
        let now = Utc::now();
        let pending_cutoff = (now - pending_after).to_rfc3339();
        let processing_cutoff = (now - processing_after).to_rfc3339();
        let mut transaction = begin_immediate(pool.pool(), "trigger requeue").await?;
        let stale_processing: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM pipeline_trigger_requests \
             WHERE status = 'processing' AND updated_at <= ?",
        )
        .bind(&processing_cutoff)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to list stale processing requests: {e}")))?;
        for id in &stale_processing {
            sqlx::query(
                "UPDATE pipeline_trigger_requests SET status = 'pending', updated_at = ? WHERE id = ?",
            )
            .bind(now.to_rfc3339())
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(|e| Error::database(format!("failed to requeue trigger request: {e}")))?;
        }
        let stale_pending: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM pipeline_trigger_requests \
             WHERE status = 'pending' AND updated_at <= ?",
        )
        .bind(&pending_cutoff)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to list stale pending requests: {e}")))?;
        for id in &stale_pending {
            sqlx::query("UPDATE pipeline_trigger_requests SET updated_at = ? WHERE id = ?")
                .bind(now.to_rfc3339())
                .bind(id)
                .execute(&mut *transaction)
                .await
                .map_err(|e| {
                    Error::database(format!(
                        "failed to stamp trigger request for republish: {e}"
                    ))
                })?;
        }
        transaction
            .commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit trigger requeue: {e}")))?;

        let mut requests = Vec::new();
        for id in stale_processing.into_iter().chain(stale_pending) {
            let uuid = Uuid::parse_str(&id)
                .map_err(|e| Error::database(format!("invalid trigger request id: {e}")))?;
            if let Some(request) = Self::get(pool, uuid).await? {
                requests.push(request);
            }
        }
        Ok(requests)
    }

    /// Requests that exhausted their attempts without producing a run —
    /// the set an operator (or a status endpoint) needs to see so a failure
    /// is never silent.
    pub async fn list_failed(
        pool: &Pool,
        limit: i64,
    ) -> Result<Vec<crate::models::PipelineTriggerRequest>> {
        let rows = sqlx::query(
            "SELECT * FROM pipeline_trigger_requests WHERE status = 'failed' \
             ORDER BY updated_at DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list failed trigger requests: {e}")))?;
        rows.into_iter().map(hydrate_trigger_request).collect()
    }
}

fn hydrate_trigger_request(
    row: sqlx::sqlite::SqliteRow,
) -> Result<crate::models::PipelineTriggerRequest> {
    let run_id: Option<String> = row
        .try_get("run_id")
        .map_err(|error| Error::database(format!("invalid trigger request run_id: {error}")))?;
    Ok(crate::models::PipelineTriggerRequest {
        id: parse_uuid_column(&row, "id")?,
        repo_id: RepoId::from(parse_uuid_column(&row, "repo_id")?),
        ref_name: row
            .try_get("ref_name")
            .map_err(|error| Error::database(format!("invalid ref_name: {error}")))?,
        old_hash: row
            .try_get("old_hash")
            .map_err(|error| Error::database(format!("invalid old_hash: {error}")))?,
        new_hash: row
            .try_get("new_hash")
            .map_err(|error| Error::database(format!("invalid new_hash: {error}")))?,
        status: row
            .try_get("status")
            .map_err(|error| Error::database(format!("invalid status: {error}")))?,
        run_id: run_id
            .map(|id| {
                Uuid::parse_str(&id)
                    .map_err(|error| Error::database(format!("invalid run_id: {error}")))
            })
            .transpose()?
            .map(gitforge_common::PipelineRunId::from),
        pipeline_id: row
            .try_get::<Option<String>, _>("pipeline_id")
            .map_err(|error| Error::database(format!("invalid pipeline_id: {error}")))?
            .map(|id| {
                Uuid::parse_str(&id)
                    .map_err(|error| Error::database(format!("invalid pipeline_id: {error}")))
            })
            .transpose()?
            .map(gitforge_common::PipelineId::from),
        attempts: row
            .try_get("attempts")
            .map_err(|error| Error::database(format!("invalid attempts: {error}")))?,
        error: row
            .try_get("error")
            .map_err(|error| Error::database(format!("invalid error: {error}")))?,
        created_at: parse_timestamp_column(&row, "created_at")?,
        updated_at: parse_timestamp_column(&row, "updated_at")?,
    })
}
