//! Runner pause/resume routes.
//!
//! Durable operator controls over a runner's scheduling. Pausing returns
//! unstarted assignments to the queue atomically and keeps running work
//! owned by the runner; resuming clears the drain attestation. Only
//! admin/maintainer roles may drive these.

use crate::middleware::AuthenticatedUser;
use axum::{
    extract::{Extension, Path},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use gitforge_common::RunnerId;
use gitforge_db::queries::RunnerQueries;
use gitforge_db::Pool;
use serde::Serialize;
use std::sync::Arc;
use uuid::Uuid;

/// Pause response: the durable pause generation, job counts, and the
/// runner's current-generation attestation.
#[derive(Debug, Serialize)]
pub struct RunnerPauseResponse {
    pub runner_id: String,
    pub paused: bool,
    pub pause_generation: i64,
    pub requeued_jobs: u64,
    pub running_jobs: i64,
    pub drain_status: String,
    pub active_job_ids: Vec<String>,
    pub owned_container_ids: Vec<String>,
}

/// Shared pause/resume handler. `paused` selects the operator action.
async fn set_runner_paused(
    user: AuthenticatedUser,
    Extension(pool): Extension<Arc<Pool>>,
    Path(id): Path<String>,
    paused: bool,
) -> axum::response::Response {
    if !crate::routes::ci::can_manage_jobs(&user.claims) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "forbidden",
                "message": "runner administration requires maintainer role"
            })),
        )
            .into_response();
    }

    let runner_id = match Uuid::parse_str(&id) {
        Ok(uuid) => RunnerId::from(uuid),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_id",
                    "message": "Invalid runner ID format"
                })),
            )
                .into_response();
        }
    };

    let action = if paused { "pause" } else { "resume" };

    let (requeued, running) = match RunnerQueries::set_paused(&pool, runner_id, paused).await {
        Ok(Some(result)) => result,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "Runner not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, %runner_id, "failed to {action} runner");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": format!("failed to {action} runner")
                })),
            )
                .into_response();
        }
    };

    // Re-read the row so the response reports the durable generation the
    // transaction just persisted (a pause bumps it, a resume keeps it).
    let runner = match RunnerQueries::get(&pool, runner_id).await {
        Ok(Some(runner)) => runner,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "Runner not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, %runner_id, "failed to reload paused runner");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": format!("failed to read runner after {action}")
                })),
            )
                .into_response();
        }
    };

    // The drain attestation is only meaningful for the generation the
    // runner is currently paused at. A receipt from an earlier generation
    // (or a stale one after a resume) must not be reported as current.
    let receipt = if paused {
        match RunnerQueries::drain_receipt(&pool, runner_id).await {
            Ok(receipt) => receipt,
            Err(error) => {
                tracing::error!(%error, %runner_id, "failed to read drain receipt");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": "database_error",
                        "message": "failed to read drain receipt"
                    })),
                )
                    .into_response();
            }
        }
    } else {
        None
    };
    let receipt = receipt.filter(|receipt| receipt.generation == runner.pause_generation);

    let (drain_status, active_job_ids, owned_container_ids) = if !paused {
        ("not_paused".to_string(), Vec::new(), Vec::new())
    } else if let Some(receipt) = receipt {
        if receipt.active_job_ids.is_empty() && receipt.owned_container_ids.is_empty() {
            (
                "drained".to_string(),
                receipt.active_job_ids,
                receipt.owned_container_ids,
            )
        } else {
            (
                "draining".to_string(),
                receipt.active_job_ids,
                receipt.owned_container_ids,
            )
        }
    } else if running > 0 {
        ("draining".to_string(), Vec::new(), Vec::new())
    } else {
        (
            "awaiting_runner_receipt".to_string(),
            Vec::new(),
            Vec::new(),
        )
    };

    Json(RunnerPauseResponse {
        runner_id: runner_id.to_string(),
        paused: runner.paused,
        pause_generation: runner.pause_generation,
        requeued_jobs: requeued,
        running_jobs: running,
        drain_status,
        active_job_ids,
        owned_container_ids,
    })
    .into_response()
}

/// Pause a runner: requeue unstarted assignments, keep running jobs.
pub async fn set_runner_paused_pause(
    user: AuthenticatedUser,
    Extension(pool): Extension<Arc<Pool>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    set_runner_paused(user, Extension(pool), Path(id), true).await
}

/// Resume a runner: clear the pause and any drain attestation.
pub async fn set_runner_paused_resume(
    user: AuthenticatedUser,
    Extension(pool): Extension<Arc<Pool>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    set_runner_paused(user, Extension(pool), Path(id), false).await
}
