//! // Runner Queries
//!
//! //_runner query implementations.

//! [domain] query implementations.

use crate::connection::begin_immediate;
use crate::queries::shared::*;
use crate::Pool;
use chrono::Utc;
use gitforge_common::RunnerId;
use gitforge_common::{Error, Result};
use sqlx::Row;

pub struct RunnerQueries;

/// Runner attestation for one durable pause generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerDrainReceipt {
    pub runner_id: RunnerId,
    pub generation: i64,
    pub active_job_ids: Vec<String>,
    pub owned_container_ids: Vec<String>,
    pub acknowledged_at: String,
}

/// Result of an operator-requested runner retirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerRetirement {
    Retired,
    AlreadyRetired,
    ActiveJobs(i64),
    NotFound,
}

/// Outcome of a name-keyed runner registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerRegistration {
    /// A new registry row was created for this runner.
    Created,
    /// An existing row carrying the same name was adopted and refreshed.
    Refreshed,
}

impl RunnerQueries {
    /// Create a new runner
    pub async fn create(pool: &Pool, runner: &crate::models::Runner) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO runners (id, name, runner_type, status, capacity, storage_domain, paused, labels, last_heartbeat, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(runner.id.to_string())
        .bind(&runner.name)
        .bind(&runner.runner_type)
        .bind(&runner.status)
        .bind(runner.capacity)
        .bind(&runner.storage_domain)
        .bind(runner.paused)
        .bind(serde_json::to_string(&runner.labels).map_err(|error| {
            Error::database(format!("failed to serialize runner labels: {error}"))
        })?)
        .bind(runner.last_heartbeat.map(|dt| dt.to_rfc3339()))
        .bind(runner.created_at.to_rfc3339())
        .bind(runner.created_at.to_rfc3339()) // updated_at same as created_at for new runner
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create runner: {e}")))?;
        Ok(())
    }

    /// Register a runner by its stable operator-facing name.
    ///
    /// Runner processes are routinely restarted. Registration must therefore
    /// adopt the existing identity instead of inserting a new UUID on every
    /// restart, otherwise the registry accumulates stale capacity. The
    /// unique index on `runners(name)` backs this up under concurrency: the
    /// SELECT-then-INSERT sequence has a race window, and the losing
    /// registration's INSERT trips the index, sending it around the loop
    /// into the refresh path. Exactly one row per name results either way.
    pub async fn register_or_refresh(
        pool: &Pool,
        runner: &crate::models::Runner,
    ) -> Result<(crate::models::Runner, RunnerRegistration)> {
        for _ in 0..3 {
            let existing = sqlx::query(
                "SELECT * FROM runners WHERE name = ? ORDER BY updated_at DESC, created_at DESC LIMIT 1",
            )
                .bind(&runner.name)
                .fetch_optional(pool.pool())
                .await
                .map_err(|error| {
                    Error::database(format!("failed to find runner by name: {error}"))
                })?
                .map(hydrate_runner)
                .transpose()?;

            let Some(mut existing) = existing else {
                match Self::create(pool, runner).await {
                    Ok(()) => return Ok((runner.clone(), RunnerRegistration::Created)),
                    // Lost the race: another registration created the name
                    // first. Loop and refresh that row instead.
                    Err(error) if error.message.contains("UNIQUE constraint failed") => continue,
                    Err(error) => return Err(error),
                }
            };

            sqlx::query(
                "UPDATE runners SET runner_type = ?, status = ?, capacity = ?, storage_domain = ?, labels = ?, last_heartbeat = ?, updated_at = ? WHERE id = ?",
            )
            .bind(&runner.runner_type)
            .bind(&runner.status)
            .bind(runner.capacity)
            .bind(&runner.storage_domain)
            .bind(serde_json::to_string(&runner.labels).map_err(|error| {
                Error::database(format!("failed to serialize runner labels: {error}"))
            })?)
            .bind(runner.last_heartbeat.map(|date| date.to_rfc3339()))
            .bind(Utc::now().to_rfc3339())
            .bind(existing.id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|error| Error::database(format!("failed to refresh runner: {error}")))?;

            existing.runner_type = runner.runner_type.clone();
            existing.status = runner.status.clone();
            existing.capacity = runner.capacity;
            existing.storage_domain = runner.storage_domain.clone();
            existing.labels = runner.labels.clone();
            existing.last_heartbeat = runner.last_heartbeat;
            return Ok((existing, RunnerRegistration::Refreshed));
        }

        Err(Error::database(
            "runner registration raced on the same name repeatedly; giving up",
        ))
    }

    /// Get a runner by ID
    pub async fn get(pool: &Pool, id: RunnerId) -> Result<Option<crate::models::Runner>> {
        let row = sqlx::query("SELECT * FROM runners WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to get runner: {e}")))?;

        row.map(hydrate_runner).transpose()
    }

    /// Update runner heartbeat
    pub async fn heartbeat(pool: &Pool, id: RunnerId) -> Result<()> {
        // Durable-write discipline (F21/F23): a heartbeat lost to a transient
        // busy is how a healthy runner gets fenced by the stale sweep while
        // its job is mid-flight (runner_lost, 2026-09-29 incident ledger).
        //
        // A heartbeat is also proof of life, and the stale sweep only ever
        // sets `offline`: it marks a runner whose heartbeat went quiet. A
        // runner that heartbeats again must come back as `online`, because
        // placement reads the durable status (`effective_status` returns the
        // stored status unchanged when it is not `online`). Without the
        // restore, a runner that went quiet for one sweep window stayed
        // unplaceable for the rest of the process's life, however loudly it
        // kept heartbeating (observed 2026-12-10: `fedora-docker` showed
        // `offline` with a current `last_heartbeat` and took no work).
        persist_with_retry(|| async {
            sqlx::query(
                "UPDATE runners \
                 SET last_heartbeat = ?, \
                     status = CASE WHEN status = 'offline' THEN 'online' ELSE status END \
                 WHERE id = ?",
            )
                .bind(Utc::now().to_rfc3339())
                .bind(id.to_string())
                .execute(pool.pool())
                .await
                .map_err(|e| Error::database(format!("failed to update heartbeat: {e}")))
        })
        .await?;
        Ok(())
    }

    /// Persist runner pause and return unstarted assignments to the queue
    /// atomically. Running work remains owned by the runner.
    pub async fn set_paused(pool: &Pool, id: RunnerId, paused: bool) -> Result<Option<(u64, i64)>> {
        let mut transaction = begin_immediate(pool.pool(), "runner pause").await?;
        let current = sqlx::query("SELECT paused, pause_generation FROM runners WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|error| {
                Error::database(format!("failed to load runner pause state: {error}"))
            })?;
        let Some(current) = current else {
            transaction.rollback().await.ok();
            return Ok(None);
        };
        let was_paused: bool = current
            .try_get("paused")
            .map_err(|error| Error::database(format!("invalid runner paused state: {error}")))?;
        let generation: i64 = current.try_get("pause_generation").map_err(|error| {
            Error::database(format!("invalid runner pause generation: {error}"))
        })?;

        if paused && !was_paused {
            sqlx::query(
                "UPDATE runners SET paused = 1, pause_generation = ?, updated_at = ? WHERE id = ?",
            )
            .bind(generation.saturating_add(1))
            .bind(Utc::now().to_rfc3339())
            .bind(id.to_string())
            .execute(&mut *transaction)
            .await
            .map_err(|error| Error::database(format!("failed to update runner pause: {error}")))?;
        } else {
            sqlx::query("UPDATE runners SET paused = ?, updated_at = ? WHERE id = ?")
                .bind(paused)
                .bind(Utc::now().to_rfc3339())
                .bind(id.to_string())
                .execute(&mut *transaction)
                .await
                .map_err(|error| {
                    Error::database(format!("failed to update runner pause: {error}"))
                })?;
        }
        if !paused {
            sqlx::query("DELETE FROM runner_drain_receipts WHERE runner_id = ?")
                .bind(id.to_string())
                .execute(&mut *transaction)
                .await
                .map_err(|error| {
                    Error::database(format!("failed to clear runner drain receipt: {error}"))
                })?;
        }

        let requeued = if paused {
            sqlx::query("UPDATE jobs SET status = 'queued', runner_id = NULL, started_at = NULL, lease_token = NULL, deferred_reason = 'runner_paused' WHERE runner_id = ? AND status = 'assigned'")
                .bind(id.to_string())
                .execute(&mut *transaction)
                .await
                .map_err(|error| Error::database(format!("failed to requeue unstarted runner jobs: {error}")))?
                .rows_affected()
        } else {
            0
        };

        let running = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM jobs WHERE runner_id = ? AND status = 'running'",
        )
        .bind(id.to_string())
        .fetch_one(&mut *transaction)
        .await
        .map_err(|error| {
            Error::database(format!("failed to count running runner jobs: {error}"))
        })?;

        transaction
            .commit()
            .await
            .map_err(|error| Error::database(format!("failed to commit runner pause: {error}")))?;
        Ok(Some((requeued, running)))
    }

    /// Persist a runner's drain snapshot only for the currently paused generation.
    pub async fn record_drain_receipt(
        pool: &Pool,
        runner_id: RunnerId,
        generation: i64,
        active_job_ids: &[String],
        owned_container_ids: &[String],
    ) -> Result<bool> {
        if generation < 1
            || active_job_ids.len() > 1024
            || owned_container_ids.len() > 1024
            || active_job_ids
                .iter()
                .any(|id| id.is_empty() || id.len() > 128)
            || owned_container_ids
                .iter()
                .any(|id| id.is_empty() || id.len() > 256)
        {
            return Ok(false);
        }
        let active_jobs = serde_json::to_string(active_job_ids).map_err(|error| {
            Error::database(format!("failed to encode active job ids: {error}"))
        })?;
        let containers = serde_json::to_string(owned_container_ids)
            .map_err(|error| Error::database(format!("failed to encode container ids: {error}")))?;
        let acknowledged_at = Utc::now().to_rfc3339();
        let result = sqlx::query(
            "INSERT INTO runner_drain_receipts (runner_id, generation, active_job_ids, owned_container_ids, acknowledged_at) SELECT ?, ?, ?, ?, ? WHERE EXISTS (SELECT 1 FROM runners WHERE id = ? AND paused = 1 AND pause_generation = ?) ON CONFLICT(runner_id) DO UPDATE SET generation = excluded.generation, active_job_ids = excluded.active_job_ids, owned_container_ids = excluded.owned_container_ids, acknowledged_at = excluded.acknowledged_at",
        )
        .bind(runner_id.to_string())
        .bind(generation)
        .bind(active_jobs)
        .bind(containers)
        .bind(acknowledged_at)
        .bind(runner_id.to_string())
        .bind(generation)
        .execute(pool.pool())
        .await
        .map_err(|error| Error::database(format!("failed to persist runner drain receipt: {error}")))?;
        Ok(result.rows_affected() == 1)
    }

    /// Read the latest runner drain receipt, if one was recorded.
    pub async fn drain_receipt(
        pool: &Pool,
        runner_id: RunnerId,
    ) -> Result<Option<RunnerDrainReceipt>> {
        let row = sqlx::query("SELECT generation, active_job_ids, owned_container_ids, acknowledged_at FROM runner_drain_receipts WHERE runner_id = ?")
            .bind(runner_id.to_string())
            .fetch_optional(pool.pool())
            .await
            .map_err(|error| Error::database(format!("failed to read runner drain receipt: {error}")))?;
        row.map(|row| {
            let active_job_ids: String = row
                .try_get("active_job_ids")
                .map_err(|error| Error::database(format!("invalid drain active jobs: {error}")))?;
            let owned_container_ids: String = row
                .try_get("owned_container_ids")
                .map_err(|error| Error::database(format!("invalid drain containers: {error}")))?;
            Ok(RunnerDrainReceipt {
                runner_id,
                generation: row.try_get("generation").map_err(|error| {
                    Error::database(format!("invalid drain generation: {error}"))
                })?,
                active_job_ids: serde_json::from_str(&active_job_ids).map_err(|error| {
                    Error::database(format!("invalid drain active jobs JSON: {error}"))
                })?,
                owned_container_ids: serde_json::from_str(&owned_container_ids).map_err(
                    |error| Error::database(format!("invalid drain containers JSON: {error}")),
                )?,
                acknowledged_at: row.try_get("acknowledged_at").map_err(|error| {
                    Error::database(format!("invalid drain receipt timestamp: {error}"))
                })?,
            })
        })
        .transpose()
    }

    /// Update runner status
    pub async fn update_status(pool: &Pool, id: RunnerId, status: &str) -> Result<()> {
        sqlx::query("UPDATE runners SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id.to_string())
            .execute(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to update runner status: {e}")))?;
        Ok(())
    }

    /// Mark every `online` runner whose last activity (heartbeat, or
    /// registration when no heartbeat ever arrived) is older than
    /// `timeout_secs` as `offline`, and return how many rows changed.
    ///
    /// This is the durable counterpart of the scheduler's in-memory sweep:
    /// a row registered by a process that has since restarted is invisible
    /// to the memory sweep forever, and its stale `online` status is
    /// exactly the "online status lies" defect (F3/F26 — observed live as a
    /// legacy row kept `online` for two days past its last heartbeat).
    pub async fn mark_stale_offline(pool: &Pool, timeout_secs: i64) -> Result<u64> {
        // Stored timestamps are RFC3339 TEXT: normalize through datetime()
        // before comparing, or same-day rows sort wrong ('T' > ' ' makes a
        // 10-minute-old heartbeat look newer than 90 seconds ago).
        let result = sqlx::query(
            "UPDATE runners SET status = 'offline' \
             WHERE status = 'online' \
               AND datetime(COALESCE(last_heartbeat, created_at)) < \
                   datetime('now', '-' || ? || ' seconds')",
        )
        .bind(timeout_secs)
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to mark stale runners offline: {e}")))?;
        Ok(result.rows_affected())
    }

    /// Retire a runner without removing its audit record.
    ///
    /// Retirement is refused while the runner owns an assigned or running
    /// job. The check and status transition share one transaction so an
    /// operator cannot accidentally hide a live worker between the two
    /// operations. Retired runners are already excluded by scheduler
    /// policies that select only `online` runners.
    pub async fn retire_if_idle(pool: &Pool, id: RunnerId) -> Result<RunnerRetirement> {
        let mut transaction = begin_immediate(pool.pool(), "runner retirement").await?;

        let status: Option<String> = sqlx::query_scalar("SELECT status FROM runners WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|e| Error::database(format!("failed to load runner for retirement: {e}")))?;

        let Some(status) = status else {
            transaction.rollback().await.ok();
            return Ok(RunnerRetirement::NotFound);
        };
        if status == "retired" {
            transaction.rollback().await.ok();
            return Ok(RunnerRetirement::AlreadyRetired);
        }

        let active_jobs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE runner_id = ? AND status IN ('assigned', 'running')",
        )
        .bind(id.to_string())
        .fetch_one(&mut *transaction)
        .await
        .map_err(|e| Error::database(format!("failed to inspect runner jobs: {e}")))?;

        if active_jobs > 0 {
            transaction.rollback().await.ok();
            return Ok(RunnerRetirement::ActiveJobs(active_jobs));
        }

        sqlx::query("UPDATE runners SET status = 'retired', updated_at = ? WHERE id = ?")
            .bind(Utc::now().to_rfc3339())
            .bind(id.to_string())
            .execute(&mut *transaction)
            .await
            .map_err(|e| Error::database(format!("failed to retire runner: {e}")))?;

        transaction
            .commit()
            .await
            .map_err(|e| Error::database(format!("failed to commit runner retirement: {e}")))?;
        Ok(RunnerRetirement::Retired)
    }

    /// List all runners
    pub async fn list(pool: &Pool) -> Result<Vec<crate::models::Runner>> {
        let rows = sqlx::query("SELECT * FROM runners ORDER BY created_at DESC")
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list runners: {e}")))?;

        let runners = rows
            .into_iter()
            .map(hydrate_runner)
            .collect::<Result<Vec<_>>>()?;

        Ok(runners)
    }

    /// List online runners
    pub async fn list_online(pool: &Pool) -> Result<Vec<crate::models::Runner>> {
        let rows = sqlx::query(
            "SELECT * FROM runners WHERE status = 'online' AND paused = 0 ORDER BY created_at DESC",
        )
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list online runners: {e}")))?;

        let runners = rows
            .into_iter()
            .map(hydrate_runner)
            .collect::<Result<Vec<_>>>()?;

        Ok(runners)
    }
}
