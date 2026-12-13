//! Shared query utilities.
//!
//! Constants, retry discipline, and hydration helpers used by all query modules.

//! Database queries implementation using SQLite
//!
//! This module provides real SQLite query implementations for all database operations.

use chrono::{DateTime, Utc};
use gitforge_common::{
    Error, JobId, PipelineId, PipelineRunId, RepoId, Result, RunnerId, SshKeyId, UserId,
};
use sqlx::Row;
use uuid::Uuid;

pub fn parse_uuid_column(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<Uuid> {
    let value: String = row
        .try_get(column)
        .map_err(|error| Error::database(format!("missing {column} column: {error}")))?;
    Uuid::parse_str(&value)
        .map_err(|error| Error::database(format!("invalid UUID in {column}: {error}")))
}

/// How hard a durable write fights SQLite write-lock contention before
/// giving up. The live instance has recorded 19-40 s COMMIT stalls under
/// co-tenant load; the 30 s busy timeout alone therefore leaves a failure
/// tail, and interactive paths sitting on top of a one-shot write (the API
/// cancel endpoint 500-ing "Failed to persist cancellation" through a
/// storm) turn that tail into user-visible errors. Five attempts with
/// exponential backoff cap the added latency well under the busy timeout's
/// own worst case while covering the bulk of the storm window.
pub const PERSIST_ATTEMPTS: usize = 5;
pub const PERSIST_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_millis(250);
pub const PERSIST_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(4);

/// Inactive pipeline versions retained per (repo_id, name) by the
/// retention sweep in `activate_pipeline_and_create_run` (F4). Run-bearing
/// versions are never deleted regardless of age — run history references
/// them.
pub const PIPELINE_VERSION_RETENTION: u32 = 10;

/// How many dispatchable jobs one queue poll may return.
///
/// The queue is drained oldest-first, so a bounded window still dispatches
/// every job in order: as the head of the window is claimed it leaves the
/// `queued` set and the window advances. The bound exists so a backlog
/// cannot make a single poll carry thousands of rows.
pub const DISPATCHABLE_PAGE_SIZE: i64 = 500;

/// Run a durable write until it commits or the retry budget is exhausted.
///
/// This is the shared persistence discipline for one-shot writes that must
/// not surface `database is busy` to callers (the F21/F23 class). Only
/// database errors are retried — under contention the distinguishing
/// feature of a busy failure is that a retry succeeds — while validation
/// and not-found errors propagate immediately: retrying them cannot change
/// the outcome.
///
/// The `context` tag attributes retry passes to one durable-write site in
/// the `gitforge_db_write_retries_total` metric.
pub async fn persist_with_retry_ctx<T, F, Fut>(context: &str, mut operation: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut last_error = None;
    for attempt in 0..PERSIST_ATTEMPTS {
        if attempt > 0 {
            let backoff = PERSIST_BACKOFF_BASE
                .saturating_mul(1 << (attempt - 1).min(4))
                .min(PERSIST_BACKOFF_CAP);
            tokio::time::sleep(backoff).await;
            if let Some(m) = crate::connection::metrics() {
                m.record_db_write_retry(context);
            }
        }
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                if error.kind != gitforge_common::ErrorKind::Database {
                    return Err(error);
                }
                tracing::warn!(
                    attempt = attempt + 1,
                    %error,
                    "durable write hit a transient failure; retrying"
                );
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| Error::database("durable write made no attempts")))
}

/// Run a durable write until it commits or the retry budget is exhausted,
/// without metrics attribution.
pub async fn persist_with_retry<T, F, Fut>(operation: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    persist_with_retry_ctx("unattributed", operation).await
}

pub fn parse_timestamp_column(
    row: &sqlx::sqlite::SqliteRow,
    column: &str,
) -> Result<DateTime<Utc>> {
    let value: String = row
        .try_get(column)
        .map_err(|error| Error::database(format!("missing {column} column: {error}")))?;
    DateTime::parse_from_rfc3339(&value)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|error| Error::database(format!("invalid timestamp in {column}: {error}")))
}

pub fn parse_optional_timestamp_column(
    row: &sqlx::sqlite::SqliteRow,
    column: &str,
) -> Result<Option<DateTime<Utc>>> {
    let value: Option<String> = row
        .try_get(column)
        .map_err(|error| Error::database(format!("invalid {column} column: {error}")))?;
    value
        .and_then(|value| (!value.trim().is_empty()).then_some(value))
        .map(|value| {
            DateTime::parse_from_rfc3339(&value)
                .map(|date| date.with_timezone(&Utc))
                .map_err(|error| Error::database(format!("invalid timestamp in {column}: {error}")))
        })
        .transpose()
}

pub fn hydrate_pipeline(row: sqlx::sqlite::SqliteRow) -> Result<crate::models::Pipeline> {
    Ok(crate::models::Pipeline {
        id: PipelineId::from(parse_uuid_column(&row, "id")?),
        repo_id: RepoId::from(parse_uuid_column(&row, "repo_id")?),
        name: row
            .try_get("name")
            .map_err(|error| Error::database(format!("invalid pipeline name: {error}")))?,
        trigger_type: row
            .try_get("trigger_type")
            .map_err(|error| Error::database(format!("invalid pipeline trigger type: {error}")))?,
        config: serde_json::from_str(
            &row.try_get::<String, _>("config")
                .map_err(|error| Error::database(format!("invalid pipeline config: {error}")))?,
        )
        .map_err(|error| Error::database(format!("invalid pipeline config JSON: {error}")))?,
        created_at: parse_timestamp_column(&row, "created_at")?,
        active: row
            .try_get::<i64, _>("active")
            .map(|value| value != 0)
            .map_err(|error| Error::database(format!("invalid pipeline active flag: {error}")))?,
    })
}

pub fn hydrate_repository(row: sqlx::sqlite::SqliteRow) -> Result<crate::models::Repository> {
    Ok(crate::models::Repository {
        id: RepoId::from(parse_uuid_column(&row, "id")?),
        name: row
            .try_get("name")
            .map_err(|error| Error::database(format!("invalid repository name: {error}")))?,
        owner_id: UserId::from(parse_uuid_column(&row, "owner_id")?),
        visibility: row
            .try_get("visibility")
            .map_err(|error| Error::database(format!("invalid repository visibility: {error}")))?,
        git_path: row
            .try_get("git_path")
            .map_err(|error| Error::database(format!("invalid repository git path: {error}")))?,
        required_checks: parse_required_checks_column(&row)?,
        deny_non_fast_forward: row
            .try_get::<i64, _>("deny_non_fast_forward")
            .map(|value| value != 0)
            .map_err(|error| {
                Error::database(format!("invalid repository deny_non_fast_forward: {error}"))
            })?,
        created_at: parse_timestamp_column(&row, "created_at")?,
        updated_at: parse_timestamp_column(&row, "updated_at")?,
    })
}

/// Decode the `required_checks` JSON column into pipeline names. A NULL
/// (pre-migration row) or malformed payload degrades to no required checks
/// rather than poisoning every repository read.
pub fn parse_required_checks_column(row: &sqlx::sqlite::SqliteRow) -> Result<Vec<String>> {
    let raw: Option<String> = row
        .try_get("required_checks")
        .map_err(|error| Error::database(format!("invalid repository required_checks: {error}")))?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).map_err(|error| {
        Error::database(format!("invalid repository required_checks JSON: {error}"))
    })
}

pub fn hydrate_user(row: sqlx::sqlite::SqliteRow) -> Result<crate::models::User> {
    Ok(crate::models::User {
        id: UserId::from(parse_uuid_column(&row, "id")?),
        username: row
            .try_get("username")
            .map_err(|error| Error::database(format!("invalid username: {error}")))?,
        email: row
            .try_get("email")
            .map_err(|error| Error::database(format!("invalid user email: {error}")))?,
        password_hash: row
            .try_get("password_hash")
            .map_err(|error| Error::database(format!("invalid password hash: {error}")))?,
        created_at: parse_timestamp_column(&row, "created_at")?,
    })
}

pub fn hydrate_ssh_key(row: sqlx::sqlite::SqliteRow) -> Result<crate::models::SshKey> {
    Ok(crate::models::SshKey {
        id: SshKeyId::from(parse_uuid_column(&row, "id")?),
        user_id: UserId::from(parse_uuid_column(&row, "user_id")?),
        name: row
            .try_get("name")
            .map_err(|error| Error::database(format!("invalid ssh key name: {error}")))?,
        fingerprint: row
            .try_get("fingerprint")
            .map_err(|error| Error::database(format!("invalid ssh key fingerprint: {error}")))?,
        public_key: row
            .try_get("public_key")
            .map_err(|error| Error::database(format!("invalid ssh key material: {error}")))?,
        created_at: parse_timestamp_column(&row, "created_at")?,
    })
}

pub fn hydrate_pipeline_run(row: sqlx::sqlite::SqliteRow) -> Result<crate::models::PipelineRun> {
    Ok(crate::models::PipelineRun {
        id: PipelineRunId::from(parse_uuid_column(&row, "id")?),
        pipeline_id: PipelineId::from(parse_uuid_column(&row, "pipeline_id")?),
        repo_id: RepoId::from(parse_uuid_column(&row, "repo_id")?),
        status: row
            .try_get("status")
            .map_err(|error| Error::database(format!("invalid pipeline run status: {error}")))?,
        triggered_by: row
            .try_get("triggered_by")
            .map_err(|error| Error::database(format!("invalid pipeline run actor: {error}")))?,
        commit_hash: row
            .try_get("commit_hash")
            .map_err(|error| Error::database(format!("invalid pipeline run commit: {error}")))?,
        started_at: parse_optional_timestamp_column(&row, "started_at")?,
        finished_at: parse_optional_timestamp_column(&row, "finished_at")?,
        created_at: parse_timestamp_column(&row, "created_at")?,
        error: row
            .try_get("error")
            .map_err(|error| Error::database(format!("invalid pipeline run error: {error}")))?,
        ref_name: row
            .try_get("ref_name")
            .map_err(|error| Error::database(format!("invalid pipeline run ref: {error}")))?,
        push_base_sha: row
            .try_get("push_base_sha")
            .map_err(|error| Error::database(format!("invalid pipeline run push base: {error}")))?,
    })
}

/// Parse a JSON array-of-strings column that defaults to `[]`. Capability
/// metadata is advisory: a malformed value reads as an empty requirement
/// list rather than failing the job load.
fn parse_json_string_list(
    row: &sqlx::sqlite::SqliteRow,
    column: &str,
    what: &str,
) -> Result<Vec<String>> {
    let raw: Option<String> = row
        .try_get(column)
        .map_err(|error| Error::database(format!("invalid {what} column `{column}`: {error}")))?;
    let parsed: serde_json::Value = serde_json::from_str(raw.as_deref().unwrap_or("[]").trim())
        .unwrap_or(serde_json::Value::Null);
    Ok(parsed.as_array().map_or_default(|items| {
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect()
    }))
}

/// Parse the runners.labels JSON column; an empty or malformed value is
/// treated as no advertised capabilities rather than a load failure —
/// capability matching is advisory metadata, not identity data.
fn parse_runner_labels(row: &sqlx::sqlite::SqliteRow) -> Result<Vec<String>> {
    let raw: String = row
        .try_get("labels")
        .map_err(|error| Error::database(format!("invalid runner labels column: {error}")))?;
    let parsed: serde_json::Value =
        serde_json::from_str(raw.trim()).unwrap_or(serde_json::Value::Null);
    Ok(parsed.as_array().map_or_default(|items| {
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect()
    }))
}

pub fn hydrate_job(row: sqlx::sqlite::SqliteRow) -> Result<crate::models::Job> {
    let commands: Option<String> = row
        .try_get("commands")
        .map_err(|error| Error::database(format!("invalid job commands column: {error}")))?;
    let step_working_directories: Option<String> =
        row.try_get("step_working_directories").map_err(|error| {
            Error::database(format!(
                "invalid job step working directories column: {error}"
            ))
        })?;
    Ok(crate::models::Job {
        id: JobId::from(parse_uuid_column(&row, "id")?),
        pipeline_run_id: PipelineRunId::from(parse_uuid_column(&row, "pipeline_run_id")?),
        name: row
            .try_get("name")
            .map_err(|error| Error::database(format!("invalid job name: {error}")))?,
        status: row
            .try_get("status")
            .map_err(|error| Error::database(format!("invalid job status: {error}")))?,
        runner_id: row
            .try_get::<Option<String>, _>("runner_id")
            .map_err(|error| Error::database(format!("invalid job runner ID: {error}")))?
            .map(|value| {
                Uuid::parse_str(&value)
                    .map(RunnerId::from)
                    .map_err(|error| Error::database(format!("invalid job runner ID: {error}")))
            })
            .transpose()?,
        started_at: parse_optional_timestamp_column(&row, "started_at")?,
        finished_at: parse_optional_timestamp_column(&row, "finished_at")?,
        retry_count: row
            .try_get("retry_count")
            .map_err(|error| Error::database(format!("invalid job retry count: {error}")))?,
        created_at: parse_timestamp_column(&row, "created_at")?,
        commands: serde_json::from_str(&commands.unwrap_or_else(|| "[]".to_string()))
            .map_err(|error| Error::database(format!("invalid job commands JSON: {error}")))?,
        image: row
            .try_get::<Option<String>, _>("image")
            .map_err(|error| Error::database(format!("invalid job image: {error}")))?
            .unwrap_or_else(|| "rust:latest".to_string()),
        workspace_path: row
            .try_get("workspace_path")
            .map_err(|error| Error::database(format!("invalid job workspace path: {error}")))?,
        container_working_dir: row.try_get("container_working_dir").map_err(|error| {
            Error::database(format!("invalid job container working directory: {error}"))
        })?,
        step_working_directories: serde_json::from_str(
            &step_working_directories.unwrap_or_else(|| "[]".to_string()),
        )
        .map_err(|error| {
            Error::database(format!(
                "invalid job step working directories JSON: {error}"
            ))
        })?,
        working_dir: row
            .try_get("working_dir")
            .map_err(|error| Error::database(format!("invalid job working directory: {error}")))?,
        timeout_secs: row
            .try_get::<i64, _>("timeout_secs")
            .map_err(|error| Error::database(format!("invalid job timeout: {error}")))?
            .try_into()
            .map_err(|_| Error::database("job timeout cannot be negative"))?,
        result_json: row
            .try_get("result_json")
            .map_err(|error| Error::database(format!("invalid job result: {error}")))?,
        heartbeat_at: parse_optional_timestamp_column(&row, "heartbeat_at")?,
        lease_token: row
            .try_get::<Option<String>, _>("lease_token")
            .map_err(|error| Error::database(format!("invalid job lease token: {error}")))?,
        lane: row
            .try_get::<Option<String>, _>("lane")
            .map_err(|error| Error::database(format!("invalid job lane: {error}")))?
            .and_then(|value| gitforge_common::Lane::from_str(&value))
            .unwrap_or_default(),
        deferred_reason: row
            .try_get("deferred_reason")
            .map_err(|error| Error::database(format!("invalid job deferred reason: {error}")))?,
        runs_on: parse_json_string_list(&row, "runs_on", "job capability requirements")?,
    })
}

pub fn hydrate_runner(row: sqlx::sqlite::SqliteRow) -> Result<crate::models::Runner> {
    Ok(crate::models::Runner {
        id: RunnerId::from(parse_uuid_column(&row, "id")?),
        name: row
            .try_get("name")
            .map_err(|error| Error::database(format!("invalid runner name: {error}")))?,
        runner_type: row
            .try_get("runner_type")
            .map_err(|error| Error::database(format!("invalid runner type: {error}")))?,
        status: row
            .try_get("status")
            .map_err(|error| Error::database(format!("invalid runner status: {error}")))?,
        last_heartbeat: parse_optional_timestamp_column(&row, "last_heartbeat")?,
        capacity: row
            .try_get("capacity")
            .map_err(|error| Error::database(format!("invalid runner capacity: {error}")))?,
        storage_domain: row
            .try_get("storage_domain")
            .map_err(|error| Error::database(format!("invalid runner storage domain: {error}")))?,
        paused: row
            .try_get("paused")
            .map_err(|error| Error::database(format!("invalid runner paused state: {error}")))?,
        pause_generation: row.try_get("pause_generation").map_err(|error| {
            Error::database(format!("invalid runner pause generation: {error}"))
        })?,
        labels: parse_runner_labels(&row)?,
        created_at: parse_timestamp_column(&row, "created_at")?,
    })
}

pub fn hydrate_event(row: sqlx::sqlite::SqliteRow) -> Result<crate::models::Event> {
    let payload: String = row
        .try_get("payload")
        .map_err(|error| Error::database(format!("invalid event payload column: {error}")))?;
    Ok(crate::models::Event {
        id: parse_uuid_column(&row, "id")?,
        event_type: row
            .try_get("event_type")
            .map_err(|error| Error::database(format!("invalid event type: {error}")))?,
        payload: serde_json::from_str(&payload)
            .map_err(|error| Error::database(format!("invalid event payload JSON: {error}")))?,
        created_at: parse_timestamp_column(&row, "created_at")?,
    })
}

// ============================================================================
