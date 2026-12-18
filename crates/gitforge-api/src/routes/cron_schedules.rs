//! Cron schedule API routes

use crate::auth::Claims;
use crate::middleware::AuthenticatedUser;
use crate::server::ErrorResponse;
use axum::{
    extract::{Extension, Path, Query},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use gitforge_common::{PipelineId, RepoId};
use gitforge_db::{
    models::CronSchedule,
    queries::{CronScheduleQueries, RepoQueries},
    Pool,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// Request to create a cron schedule.
#[derive(Debug, Deserialize)]
pub struct CreateCronScheduleRequest {
    pub repo_id: String,
    pub expression: String,
    #[serde(default)]
    pub pipeline_id: Option<String>,
}

/// Request to update a cron schedule.
#[derive(Debug, Deserialize)]
pub struct UpdateCronScheduleRequest {
    #[serde(default)]
    pub expression: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub pipeline_id: Option<Option<String>>,
}

/// Query parameters for listing cron schedules.
#[derive(Debug, Deserialize)]
pub struct ListCronSchedulesQuery {
    pub repo_id: String,
}

/// Cron schedule response.
#[derive(Debug, Serialize)]
pub struct CronScheduleResponse {
    pub id: String,
    pub repo_id: String,
    pub pipeline_id: Option<String>,
    pub expression: String,
    pub enabled: bool,
    pub last_fired_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Cron schedule routes.
pub fn cron_schedule_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(
            "/cron-schedules",
            get(list_cron_schedules).post(create_cron_schedule),
        )
        .route(
            "/cron-schedules/{id}",
            get(get_cron_schedule)
                .put(update_cron_schedule)
                .delete(delete_cron_schedule),
        )
}

fn can_manage_jobs(claims: &Claims) -> bool {
    matches!(claims.role.as_str(), "admin" | "maintainer")
}

/// Authorize access to a repository.
async fn authorize_repo(pool: &Pool, claims: &Claims, repo_id: RepoId) -> Result<(), StatusCode> {
    if can_manage_jobs(claims) {
        return Ok(());
    }
    match RepoQueries::get(pool, repo_id).await {
        Ok(Some(repo)) if repo.owner_id == claims.user_id => Ok(()),
        Ok(Some(_)) => Err(StatusCode::FORBIDDEN),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::error!(%error, %repo_id, "failed to authorize repository access");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Convert a CronSchedule model to a response.
fn schedule_to_response(schedule: &CronSchedule) -> CronScheduleResponse {
    CronScheduleResponse {
        id: schedule.id.to_string(),
        repo_id: schedule.repo_id.to_string(),
        pipeline_id: schedule.pipeline_id.map(|pid| pid.to_string()),
        expression: schedule.expression.clone(),
        enabled: schedule.enabled,
        last_fired_at: schedule.last_fired_at.map(|dt| dt.to_rfc3339()),
        created_at: schedule.created_at.to_rfc3339(),
        updated_at: schedule.updated_at.to_rfc3339(),
    }
}

/// Validate a cron expression (6-field standard format: second minute
/// hour day-of-month month day-of-week, or 7 fields with year).
fn validate_cron_expression(expr: &str) -> Result<(), String> {
    if expr.is_empty() {
        return Err("Cron expression cannot be empty".to_string());
    }
    if expr.len() > 100 {
        return Err("Cron expression too long (max 100 characters)".to_string());
    }
    // Use the cron crate to validate
    match expr.parse::<cron::Schedule>() {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("Invalid cron expression: {e}")),
    }
}

/// List cron schedules for a repository.
async fn list_cron_schedules(
    user: AuthenticatedUser,
    Extension(pool): Extension<Arc<Pool>>,
    Query(query): Query<ListCronSchedulesQuery>,
) -> impl IntoResponse {
    let claims = user.claims;
    let repo_id = match Uuid::parse_str(&query.repo_id) {
        Ok(uuid) => RepoId::from(uuid),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "invalid_id".to_string(),
                    message: "Invalid repository ID format".to_string(),
                }),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, repo_id).await {
        return (
            status,
            Json(ErrorResponse {
                error: "forbidden".to_string(),
                message: "Repository access denied".to_string(),
            }),
        )
            .into_response();
    }

    match CronScheduleQueries::list_by_repo(&pool, repo_id).await {
        Ok(schedules) => {
            let responses: Vec<CronScheduleResponse> =
                schedules.iter().map(schedule_to_response).collect();
            Json(responses).into_response()
        }
        Err(e) => {
            tracing::error!(%e, %repo_id, "failed to list cron schedules");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "database_error".to_string(),
                    message: "Failed to list cron schedules".to_string(),
                }),
            )
                .into_response()
        }
    }
}

/// Create a new cron schedule.
async fn create_cron_schedule(
    user: AuthenticatedUser,
    Extension(pool): Extension<Arc<Pool>>,
    Json(request): Json<CreateCronScheduleRequest>,
) -> impl IntoResponse {
    let claims = user.claims;
    let repo_id = match Uuid::parse_str(&request.repo_id) {
        Ok(uuid) => RepoId::from(uuid),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "invalid_id".to_string(),
                    message: "Invalid repository ID format".to_string(),
                }),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, repo_id).await {
        return (
            status,
            Json(ErrorResponse {
                error: "forbidden".to_string(),
                message: "Repository access denied".to_string(),
            }),
        )
            .into_response();
    }

    if let Err(e) = validate_cron_expression(&request.expression) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "invalid_expression".to_string(),
                message: e,
            }),
        )
            .into_response();
    }

    let pipeline_id = match &request.pipeline_id {
        Some(pid_str) => match Uuid::parse_str(pid_str) {
            Ok(uuid) => Some(PipelineId::from(uuid)),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorResponse {
                        error: "invalid_id".to_string(),
                        message: "Invalid pipeline ID format".to_string(),
                    }),
                )
                    .into_response();
            }
        },
        None => None,
    };

    let schedule = CronSchedule::new(repo_id, request.expression.clone(), pipeline_id);
    match CronScheduleQueries::create(&pool, &schedule).await {
        Ok(()) => {
            let response = schedule_to_response(&schedule);
            (StatusCode::CREATED, Json(response)).into_response()
        }
        Err(e) => {
            tracing::error!(%e, %repo_id, "failed to create cron schedule");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "database_error".to_string(),
                    message: "Failed to create cron schedule".to_string(),
                }),
            )
                .into_response()
        }
    }
}

/// Get a single cron schedule.
async fn get_cron_schedule(
    user: AuthenticatedUser,
    Extension(pool): Extension<Arc<Pool>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let claims = user.claims;
    let schedule_id = match Uuid::parse_str(&id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "invalid_id".to_string(),
                    message: "Invalid schedule ID format".to_string(),
                }),
            )
                .into_response();
        }
    };

    match CronScheduleQueries::get(&pool, schedule_id).await {
        Ok(Some(schedule)) => {
            if let Err(status) = authorize_repo(&pool, &claims, schedule.repo_id).await {
                return (
                    status,
                    Json(ErrorResponse {
                        error: "not_found".to_string(),
                        message: "Schedule not found".to_string(),
                    }),
                )
                    .into_response();
            }
            let response = schedule_to_response(&schedule);
            (StatusCode::OK, Json(response)).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "not_found".to_string(),
                message: "Schedule not found".to_string(),
            }),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(%e, %schedule_id, "failed to get cron schedule");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "database_error".to_string(),
                    message: "Failed to get cron schedule".to_string(),
                }),
            )
                .into_response()
        }
    }
}

/// Update a cron schedule.
async fn update_cron_schedule(
    user: AuthenticatedUser,
    Extension(pool): Extension<Arc<Pool>>,
    Path(id): Path<String>,
    Json(request): Json<UpdateCronScheduleRequest>,
) -> impl IntoResponse {
    let claims = user.claims;
    let schedule_id = match Uuid::parse_str(&id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "invalid_id".to_string(),
                    message: "Invalid schedule ID format".to_string(),
                }),
            )
                .into_response();
        }
    };

    // Load the schedule to check authorization
    let existing = match CronScheduleQueries::get(&pool, schedule_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "not_found".to_string(),
                    message: "Schedule not found".to_string(),
                }),
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(%e, %schedule_id, "failed to load cron schedule for update");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "database_error".to_string(),
                    message: "Failed to load cron schedule".to_string(),
                }),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, existing.repo_id).await {
        return (
            status,
            Json(ErrorResponse {
                error: "not_found".to_string(),
                message: "Schedule not found".to_string(),
            }),
        )
            .into_response();
    }

    // Validate expression if provided
    if let Some(expr) = &request.expression {
        if let Err(e) = validate_cron_expression(expr) {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "invalid_expression".to_string(),
                    message: e,
                }),
            )
                .into_response();
        }
    }

    // Parse pipeline_id if provided
    let pipeline_id = match request.pipeline_id {
        Some(outer) => match outer {
            Some(inner) => match Uuid::parse_str(&inner) {
                Ok(uuid) => Some(Some(PipelineId::from(uuid))),
                Err(_) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(ErrorResponse {
                            error: "invalid_id".to_string(),
                            message: "Invalid pipeline ID format".to_string(),
                        }),
                    )
                        .into_response();
                }
            },
            None => Some(None), // Explicitly clear pipeline_id
        },
        None => None, // Leave unchanged
    };

    match CronScheduleQueries::update(
        &pool,
        schedule_id,
        request.expression.as_deref(),
        request.enabled,
        pipeline_id,
    )
    .await
    {
        Ok(Some(schedule)) => {
            let response = schedule_to_response(&schedule);
            (StatusCode::OK, Json(response)).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "not_found".to_string(),
                message: "Schedule not found".to_string(),
            }),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(%e, %schedule_id, "failed to update cron schedule");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "database_error".to_string(),
                    message: "Failed to update cron schedule".to_string(),
                }),
            )
                .into_response()
        }
    }
}

/// Delete a cron schedule.
async fn delete_cron_schedule(
    user: AuthenticatedUser,
    Extension(pool): Extension<Arc<Pool>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let claims = user.claims;
    let schedule_id = match Uuid::parse_str(&id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "invalid_id".to_string(),
                    message: "Invalid schedule ID format".to_string(),
                }),
            )
                .into_response();
        }
    };

    // Load the schedule to check authorization
    let existing = match CronScheduleQueries::get(&pool, schedule_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "not_found".to_string(),
                    message: "Schedule not found".to_string(),
                }),
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(%e, %schedule_id, "failed to load cron schedule for delete");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "database_error".to_string(),
                    message: "Failed to load cron schedule".to_string(),
                }),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, existing.repo_id).await {
        return (
            status,
            Json(ErrorResponse {
                error: "not_found".to_string(),
                message: "Schedule not found".to_string(),
            }),
        )
            .into_response();
    }

    match CronScheduleQueries::delete(&pool, schedule_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "not_found".to_string(),
                message: "Schedule not found".to_string(),
            }),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(%e, %schedule_id, "failed to delete cron schedule");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "database_error".to_string(),
                    message: "Failed to delete cron schedule".to_string(),
                }),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_cron_expression_rejects_garbage() {
        assert!(validate_cron_expression("asdf").is_err());
        assert!(validate_cron_expression("not a cron").is_err());
        assert!(validate_cron_expression("").is_err());
        assert!(validate_cron_expression("0 0 * * *").is_err());
    }

    #[test]
    fn validate_cron_expression_accepts_valid() {
        // cron 0.15 requires 6 fields (sec min hour dom mon dow) or 7
        // (with year).
        assert!(validate_cron_expression("0 0 * * * *").is_ok());
        assert!(validate_cron_expression("30 4 * * * 1").is_ok());
        assert!(validate_cron_expression("0 0 12 * * * 2026").is_ok());
    }
}
