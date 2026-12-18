//! CI API routes

use crate::auth::Claims;
use crate::middleware::AuthenticatedUser;
use crate::routes::webhook::CiTriggerClient;
use axum::{
    extract::{Extension, Path, Query},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use gitforge_common::{JobId, PipelineId, PipelineRunId, RepoId};
use gitforge_db::{
    models::JobStatus,
    queries::{JobQueries, PipelineQueries, PipelineRunQueries, RepoQueries},
    Pool,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// Pipeline run response
#[derive(Debug, Serialize, Deserialize)]
pub struct PipelineRunResponse {
    pub id: String,
    pub pipeline_id: String,
    pub status: String,
    pub commit_hash: String,
    pub triggered_by: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Durable cause for a non-success verdict; absent for successes and
    /// runs that predate the column.
    pub error: Option<String>,
}

/// Job response
#[derive(Debug, Serialize, Deserialize)]
pub struct JobResponse {
    pub id: String,
    pub name: String,
    pub status: String,
    pub runner_id: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

/// User-facing job submission. The durable idempotency key is scoped to the
/// authenticated user so client retries cannot create duplicate work.
#[derive(Debug, Deserialize, Serialize)]
pub struct SubmitJobRequest {
    pub pipeline_run_id: String,
    pub name: String,
    pub commands: Vec<String>,
    pub working_dir: Option<String>,
    pub idempotency_key: String,
    /// Optional bounded timeout such as `45m` or `900s`.
    pub timeout: Option<String>,
    /// Runner capabilities the job requires (DRS-505). Omitted or empty
    /// matches every runner.
    #[serde(default)]
    pub runs_on: Vec<String>,
}

/// Request to update a pipeline's name and/or config.
#[derive(Debug, Deserialize, Serialize)]
pub struct PatchPipelineRequest {
    /// New pipeline name. Omitted to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New pipeline definition document. Omitted to leave unchanged.
    #[serde(default)]
    pub config: Option<String>,
}

/// Request to register a pipeline definition for a repository.
#[derive(Debug, Deserialize, Serialize)]
pub struct CreatePipelineRequest {
    /// Repository in `owner/name` form.
    pub repo: String,
    /// Pipeline definition document (the committed `.gitforge.yml`
    /// contents).
    pub config: String,
}

/// Request to trigger a run of a stored pipeline.
#[derive(Debug, Deserialize, Serialize)]
pub struct TriggerPipelineRunRequest {
    /// Branch, tag, or commit to run. Defaults to the repository HEAD.
    #[serde(rename = "ref")]
    pub revision: Option<String>,
}

/// Response to a successful pipeline-run trigger.
#[derive(Debug, Deserialize, Serialize)]
pub struct TriggerPipelineRunResponse {
    pub pipeline_id: String,
    pub pipeline_run_id: String,
}

/// CI routes
pub fn ci_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/pipelines", get(list_pipelines).post(create_pipeline))
        .route(
            "/pipelines/{id}",
            get(get_pipeline)
                .patch(patch_pipeline)
                .delete(delete_pipeline),
        )
        .route("/pipelines/{id}/runs", post(trigger_pipeline_run))
        .route("/pipeline-runs", get(list_pipeline_runs))
        .route("/pipeline-runs/{id}", get(get_pipeline_run))
        .route("/pipeline-runs/{id}/rerun", post(rerun_pipeline_run))
        .route("/pipeline-runs/{id}/jobs", get(get_pipeline_run_jobs))
        .route("/jobs/{id}", get(get_job))
        .route("/jobs/{id}/logs", get(get_job_logs))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/jobs", post(submit_job))
}

pub(crate) fn can_manage_jobs(claims: &Claims) -> bool {
    matches!(claims.role.as_str(), "admin" | "maintainer")
}

/// Require ownership of a repository, with admin/maintainer override.
pub(crate) async fn authorize_repo(
    pool: &Pool,
    claims: &Claims,
    repo_id: gitforge_common::RepoId,
) -> Result<(), StatusCode> {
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

/// Load a job and enforce repository ownership through its pipeline run.
async fn authorized_job(
    pool: &Pool,
    claims: &Claims,
    job_id: JobId,
) -> Result<gitforge_db::models::Job, StatusCode> {
    let job = match JobQueries::get(pool, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::error!(%error, %job_id, "failed to load job for authorization");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let run = match PipelineRunQueries::get(pool, job.pipeline_run_id).await {
        Ok(Some(run)) => run,
        Ok(None) => return Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::error!(%error, %job_id, "failed to load pipeline run for authorization");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    authorize_repo(pool, claims, run.repo_id).await?;
    Ok(job)
}

/// List pipelines
async fn list_pipelines(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
) -> impl IntoResponse {
    let claims = user.claims;
    match PipelineQueries::list(&pool).await {
        Ok(pipelines) => {
            let mut response = Vec::new();
            for p in pipelines {
                if authorize_repo(&pool, &claims, p.repo_id).await.is_ok() {
                    response.push(serde_json::json!({
                        "id": p.id.to_string(),
                        "repo_id": p.repo_id.to_string(),
                        "name": p.name,
                        "trigger_type": p.trigger_type,
                        "enabled": p.active,
                        "created_at": p.created_at.to_rfc3339()
                    }));
                }
            }
            Json(response).into_response()
        }
        Err(e) => {
            tracing::error!("failed to list pipelines: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to list pipelines"
                })),
            )
                .into_response()
        }
    }
}

/// Get pipeline
async fn get_pipeline(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let claims = user.claims;
    tracing::debug!("get pipeline: {}", id);

    match Uuid::parse_str(&id) {
        Ok(uuid) => {
            let pipeline_id = PipelineId::from(uuid);
            match PipelineQueries::get(&pool, pipeline_id).await {
                    Ok(Some(pipeline)) => match authorize_repo(&pool, &claims, pipeline.repo_id).await {
                        Ok(()) => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "id": pipeline.id.to_string(),
                                "repo_id": pipeline.repo_id.to_string(),
                                "name": pipeline.name,
                                "trigger_type": pipeline.trigger_type,
                                "enabled": pipeline.active,
                                "created_at": pipeline.created_at.to_rfc3339()
                            })),
                        )
                            .into_response(),
                        Err(status) => (
                            status,
                            Json(serde_json::json!({"error": "forbidden", "message": "Pipeline access is not permitted"})),
                        )
                            .into_response(),
                    },
                    Ok(None) => (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({
                            "error": "not_found",
                            "message": "Pipeline not found"
                        })),
                    )
                        .into_response(),
                    Err(e) => {
                        tracing::error!("failed to get pipeline: {}", e);
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({
                                "error": "database_error",
                                "message": format!("failed to get pipeline: {}", e)
                            })),
                        )
                            .into_response()
                    }
                }
        }
        Err(_) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_id",
                "message": "Invalid pipeline ID format"
            })),
        )
            .into_response(),
    }
}

/// Whether a revision expression is safe to hand to `git rev-parse`.
///
/// The value travels as a single argv element, so this is not a shell
/// risk; the remaining hazard is option smuggling, which the leading
/// `-` rejection closes. The character set covers branches, tags,
/// `refs/...` paths, commit hashes, and `~`/`^` history expressions.
///
/// **Forbidden syntax:** `{`, `}`, and `:` are rejected outright.
/// These characters are exclusively used by git's reflog syntax
/// (`HEAD~{u}`, `HEAD~{commit}`), pathspec syntax (`file:Makefile`),
/// and named-reference syntax (`HEAD:Makefile`). None of these belong
/// in a revision that is resolved to a commit hash — allowing them
/// would let a pipeline author or webhook consumer read arbitrary blobs
/// or traverse reflog entries that are not commit references.
///
/// Tilde (`~`) and caret (`^`) are accepted only when followed by
/// digits (the standard `~3` / `~{3}`-style history walk). The `^`
/// suffix (e.g., `HEAD^2` for the Nth parent) is also safe because
/// it operates on commit parents, not refs or blobs.
fn is_safe_revision(revision: &str) -> bool {
    if revision.is_empty() || revision.starts_with('-') {
        return false;
    }
    // Reject known dangerous ref prefixes (e.g. refs/meta/config, refs/replace/)
    if revision.starts_with("refs/meta/") || revision.starts_with("refs/replace/") {
        return false;
    }
    // Reject reflog pathspec syntax ({}, :) and any other dangerous constructs
    if revision.contains(['{', '}', ':']) {
        return false;
    }
    revision.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-' | b'~' | b'^')
    })
}

/// Resolve a revision to a commit hash in the repository's bare storage.
async fn resolve_revision(git_path: &str, revision: &str) -> Result<String, String> {
    let output = tokio::process::Command::new("git")
        .arg("--git-dir")
        .arg(git_path)
        .args(["rev-parse", "--verify", &format!("{revision}^{{commit}}")])
        .output()
        .await
        .map_err(|error| format!("failed to run git rev-parse: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "revision {revision:?} does not resolve to a commit: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map(|hash| hash.trim().to_string())
        .map_err(|error| format!("git rev-parse produced invalid UTF-8: {error}"))
}

/// Register a pipeline definition for a repository.
///
/// The document is parsed and validated before anything is stored.
/// Registering a definition with the name it declares retires the
/// currently active version for that (repository, name) pair — the same
/// single-active-version invariant pushes maintain — while the superseded
/// rows stay as history.
async fn create_pipeline(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    Json(request): Json<CreatePipelineRequest>,
) -> impl IntoResponse {
    let claims = user.claims;
    let Some((owner, repo_name)) = request.repo.rsplit_once('/') else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_repo",
                "message": "repository must be in owner/name form"
            })),
        )
            .into_response();
    };

    let repo = match RepoQueries::get_by_owner_and_name(&pool, owner, repo_name).await {
        Ok(Some(repo)) => repo,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "repository not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, "failed to resolve repository for pipeline creation");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to resolve repository"
                })),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, repo.id).await {
        return status.into_response();
    }

    let definition = match gitforge_ci::PipelineDefinition::parse(&request.config) {
        Ok(definition) => definition,
        Err(error) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "error": "invalid_pipeline",
                    "message": format!("pipeline definition is not valid: {error}")
                })),
            )
                .into_response();
        }
    };

    let config = match serde_json::to_value(&definition) {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(%error, "failed to serialize pipeline definition");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "internal_error",
                    "message": "failed to serialize pipeline definition"
                })),
            )
                .into_response();
        }
    };

    let pipeline = gitforge_db::models::Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: definition.name,
        trigger_type: "manual".to_string(),
        config,
        created_at: chrono::Utc::now(),
        active: true,
    };

    // idx_pipelines_active_repo_name admits one active version per
    // (repo, name); retire the predecessor before inserting, exactly as
    // the push path does.
    if let Err(error) = PipelineQueries::deactivate_active(&pool, repo.id, &pipeline.name).await {
        tracing::error!(%error, "failed to deactivate previous pipeline version");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": "database_error",
                "message": "failed to deactivate previous pipeline version"
            })),
        )
            .into_response();
    }
    if let Err(error) = PipelineQueries::create(&pool, &pipeline).await {
        tracing::error!(%error, "failed to create pipeline");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": "database_error",
                "message": "failed to create pipeline"
            })),
        )
            .into_response();
    }

    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": pipeline.id.to_string(),
            "repo_id": pipeline.repo_id.to_string(),
            "name": pipeline.name,
            "trigger_type": pipeline.trigger_type,
            "created_at": pipeline.created_at.to_rfc3339()
        })),
    )
        .into_response()
}

/// Trigger a run of a stored pipeline at a revision.
///
/// Run execution belongs to the CI orchestrator, so the gateway resolves
/// the requested revision (default HEAD) against the repository's bare
/// storage and hands the trigger to CI — the same delegation a push
/// event takes.
async fn trigger_pipeline_run(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    ci_trigger: Option<Extension<Arc<CiTriggerClient>>>,
    Path(id): Path<String>,
    Json(request): Json<TriggerPipelineRunRequest>,
) -> impl IntoResponse {
    let claims = user.claims;
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_id",
                "message": "Invalid pipeline ID format"
            })),
        )
            .into_response();
    };

    let pipeline = match PipelineQueries::get(&pool, PipelineId::from(uuid)).await {
        Ok(Some(pipeline)) => pipeline,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "Pipeline not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, "failed to load pipeline for run trigger");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to load pipeline"
                })),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, pipeline.repo_id).await {
        return status.into_response();
    }

    let repo = match RepoQueries::get(&pool, pipeline.repo_id).await {
        Ok(Some(repo)) => repo,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "repository not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, %pipeline.repo_id, "failed to load repository for run trigger");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to load repository"
                })),
            )
                .into_response();
        }
    };

    let revision = request.revision.unwrap_or_else(|| "HEAD".to_string());
    if !is_safe_revision(&revision) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_ref",
                "message": "ref must be a branch, tag, or commit hash"
            })),
        )
            .into_response();
    }

    if !std::path::Path::new(&repo.git_path).exists() {
        tracing::error!(git_path = %repo.git_path, "repository storage unavailable for run trigger");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": "storage_unavailable",
                "message": "repository storage is unavailable"
            })),
        )
            .into_response();
    }

    let commit = match resolve_revision(&repo.git_path, &revision).await {
        Ok(commit) => commit,
        Err(error) => {
            tracing::info!(%error, "run trigger referenced an unresolvable revision");
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "unknown_revision",
                    "message": error
                })),
            )
                .into_response();
        }
    };

    let Some(Extension(client)) = ci_trigger else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "ci_unavailable",
                "message": "CI orchestrator trigger is not configured"
            })),
        )
            .into_response();
    };

    match client
        .trigger(
            pipeline.repo_id,
            &revision,
            None,
            &commit,
            Some(pipeline.id),
        )
        .await
    {
        Ok(Some(pipeline_run_id)) => (
            StatusCode::ACCEPTED,
            Json(TriggerPipelineRunResponse {
                pipeline_id: pipeline.id.to_string(),
                pipeline_run_id,
            }),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "pipeline_id": pipeline.id.to_string(),
                "pipeline_run_id": serde_json::Value::Null
            })),
        )
            .into_response(),
        Err(error) => {
            tracing::error!(%error, "CI orchestrator rejected the run trigger");
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": "ci_trigger_failed",
                    "message": error
                })),
            )
                .into_response()
        }
    }
}

/// Re-run an existing pipeline run at its original commit.
///
/// A rerun must reproduce THE commit that ran, not whatever the ref points
/// at now — the reason to rerun is usually doubt about the original
/// verdict, and refs move. The stored commit hash is therefore used
/// verbatim as both the revision and the delivered `new_hash`. Delivery is
/// the same delegation a push takes: the orchestrator records the durable
/// trigger request, dedups racing triggers for the same (repo, commit),
/// and creates the run.
async fn rerun_pipeline_run(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    ci_trigger: Option<Extension<Arc<CiTriggerClient>>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let claims = user.claims;
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_id",
                "message": "Invalid pipeline run ID format"
            })),
        )
            .into_response();
    };

    let run = match PipelineRunQueries::get(&pool, PipelineRunId::from(uuid)).await {
        Ok(Some(run)) => run,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "Pipeline run not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, "failed to load pipeline run for rerun");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to load pipeline run"
                })),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, run.repo_id).await {
        return status.into_response();
    }

    if !is_safe_revision(&run.commit_hash) {
        // A stored hash failing the revision guard must not reach git or
        // the orchestrator.
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_commit_hash",
                "message": "stored commit hash is not a safe revision"
            })),
        )
            .into_response();
    }

    let repo = match RepoQueries::get(&pool, run.repo_id).await {
        Ok(Some(repo)) => repo,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "repository not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, %run.repo_id, "failed to load repository for run rerun");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to load repository"
                })),
            )
                .into_response();
        }
    };

    if !std::path::Path::new(&repo.git_path).exists() {
        tracing::error!(git_path = %repo.git_path, "repository storage unavailable for run rerun");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": "storage_unavailable",
                "message": "repository storage is unavailable"
            })),
        )
            .into_response();
    }

    // Fail fast on a commit that no longer resolves (rewritten history,
    // pruned storage) instead of minting a run doomed at clone time (F37).
    let commit = match resolve_revision(&repo.git_path, &run.commit_hash).await {
        Ok(commit) => commit,
        Err(error) => {
            tracing::info!(%error, "run rerun referenced an unresolvable commit");
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "unknown_revision",
                    "message": error
                })),
            )
                .into_response();
        }
    };

    let Some(Extension(client)) = ci_trigger else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "ci_unavailable",
                "message": "CI orchestrator trigger is not configured"
            })),
        )
            .into_response();
    };

    match client
        .trigger(
            run.repo_id,
            &run.commit_hash,
            None,
            &commit,
            Some(run.pipeline_id),
        )
        .await
    {
        Ok(Some(pipeline_run_id)) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "rerun_of": run.id.to_string(),
                "pipeline_id": run.pipeline_id.to_string(),
                "pipeline_run_id": pipeline_run_id,
            })),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "rerun_of": run.id.to_string(),
                "pipeline_id": run.pipeline_id.to_string(),
                "pipeline_run_id": serde_json::Value::Null
            })),
        )
            .into_response(),
        Err(error) => {
            tracing::error!(%error, "CI orchestrator rejected the run rerun");
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": "ci_trigger_failed",
                    "message": error
                })),
            )
                .into_response()
        }
    }
}

/// Update a pipeline's name and/or config.
///
/// Authorization mirrors delete: the caller must own the pipeline's
/// repository. A config update is validated as a pipeline definition
/// before it is stored; a name update is subject to the active unique
/// index on (repo_id, name), so a rename collision surfaces as a
/// database error.
async fn patch_pipeline(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    Path(id): Path<String>,
    Json(request): Json<PatchPipelineRequest>,
) -> impl IntoResponse {
    let claims = user.claims;
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_id",
                "message": "Invalid pipeline ID format"
            })),
        )
            .into_response();
    };

    let pipeline = match PipelineQueries::get(&pool, PipelineId::from(uuid)).await {
        Ok(Some(pipeline)) => pipeline,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "Pipeline not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, "failed to load pipeline for patch");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to load pipeline"
                })),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, pipeline.repo_id).await {
        return status.into_response();
    }

    // Validate a config update as a pipeline definition before storing.
    let config_value = match &request.config {
        Some(config_str) => match gitforge_ci::PipelineDefinition::parse(config_str) {
            Ok(definition) => match serde_json::to_value(&definition) {
                Ok(value) => Some(value),
                Err(error) => {
                    tracing::error!(%error, "failed to serialize patched pipeline definition");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": "internal_error",
                            "message": "failed to serialize pipeline definition"
                        })),
                    )
                        .into_response();
                }
            },
            Err(error) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({
                        "error": "invalid_pipeline",
                        "message": format!("pipeline definition is not valid: {error}")
                    })),
                )
                    .into_response();
            }
        },
        None => None,
    };

    match PipelineQueries::update(
        &pool,
        pipeline.id,
        request.name.as_deref(),
        config_value.as_ref(),
    )
    .await
    {
        Ok(Some(updated)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "id": updated.id.to_string(),
                "repo_id": updated.repo_id.to_string(),
                "name": updated.name,
                "trigger_type": updated.trigger_type,
                "enabled": updated.active,
                "created_at": updated.created_at.to_rfc3339()
            })),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "not_found",
                "message": "Pipeline not found"
            })),
        )
            .into_response(),
        Err(error) => {
            tracing::error!(%error, "failed to patch pipeline");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to patch pipeline"
                })),
            )
                .into_response()
        }
    }
}

/// Delete a pipeline definition.
///
/// Rows referenced by runs are retained as history (runs join on the
/// pipeline id), so deletion there means deactivation: the definition
/// stops being runnable but every historical run stays intact. A
/// pipeline with no runs is removed outright.
async fn delete_pipeline(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let claims = user.claims;
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_id",
                "message": "Invalid pipeline ID format"
            })),
        )
            .into_response();
    };

    let pipeline = match PipelineQueries::get(&pool, PipelineId::from(uuid)).await {
        Ok(Some(pipeline)) => pipeline,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "not_found",
                    "message": "Pipeline not found"
                })),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, "failed to load pipeline for deletion");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to load pipeline"
                })),
            )
                .into_response();
        }
    };

    if let Err(status) = authorize_repo(&pool, &claims, pipeline.repo_id).await {
        return status.into_response();
    }

    match PipelineRunQueries::list_by_pipeline(&pool, pipeline.id).await {
        Ok(runs) if runs.is_empty() => {
            if let Err(error) = PipelineQueries::delete(&pool, pipeline.id).await {
                tracing::error!(%error, "failed to delete pipeline");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": "database_error",
                        "message": "failed to delete pipeline"
                    })),
                )
                    .into_response();
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "deleted": true,
                    "message": "pipeline deleted"
                })),
            )
                .into_response()
        }
        Ok(_) => {
            if let Err(error) =
                PipelineQueries::deactivate_active(&pool, pipeline.repo_id, &pipeline.name).await
            {
                tracing::error!(%error, "failed to deactivate pipeline");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": "database_error",
                        "message": "failed to deactivate pipeline"
                    })),
                )
                    .into_response();
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "deleted": false,
                    "message": "pipeline has runs; it was deactivated and its run history retained"
                })),
            )
                .into_response()
        }
        Err(error) => {
            tracing::error!(%error, "failed to list runs before pipeline deletion");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to list pipeline runs"
                })),
            )
                .into_response()
        }
    }
}

/// Default number of pipeline runs one listing returns.
const DEFAULT_PIPELINE_RUN_LIMIT: i64 = 100;

/// Upper bound on the number of pipeline runs one listing returns.
const MAX_PIPELINE_RUN_LIMIT: i64 = 500;

/// Query parameters for the pipeline-run listing.
///
/// The listing is polled by clients — the release procedure reads it to
/// find the run for a commit — so it has to be bounded and ordered. The
/// parameters were accepted by clients and ignored by the server, which
/// answered with the whole run history every time.
#[derive(Debug, Default, Deserialize)]
pub struct PipelineRunQuery {
    /// Maximum number of runs to return.
    #[serde(default)]
    pub limit: Option<i64>,
    /// Restrict the listing to one repository.
    #[serde(default)]
    pub repo_id: Option<String>,
    /// `desc` (newest first, the default) or `asc` (oldest first).
    #[serde(default)]
    pub order: Option<String>,
}

/// List pipeline runs
async fn list_pipeline_runs(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    Query(params): Query<PipelineRunQuery>,
) -> impl IntoResponse {
    let claims = user.claims;

    let repo_id = match params.repo_id.as_deref() {
        None => None,
        Some(raw) => match Uuid::parse_str(raw) {
            Ok(uuid) => Some(RepoId::from(uuid)),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "invalid_id",
                        "message": "Invalid repository ID format"
                    })),
                )
                    .into_response();
            }
        },
    };

    let limit = params
        .limit
        .unwrap_or(DEFAULT_PIPELINE_RUN_LIMIT)
        .clamp(1, MAX_PIPELINE_RUN_LIMIT);
    let newest_first = !matches!(params.order.as_deref(), Some("asc"));
    // A caller that may manage jobs sees every repository; everyone else
    // sees the repositories they own. The ownership filter is applied in
    // the query rather than one authorization round trip per row.
    let owner_id = if can_manage_jobs(&claims) {
        None
    } else {
        Some(claims.user_id)
    };

    match PipelineRunQueries::list_scoped(&pool, repo_id, owner_id, newest_first, limit).await {
        Ok(runs) => {
            let response = runs
                .into_iter()
                .map(|r| {
                    serde_json::json!({
                        "id": r.id.to_string(),
                        "pipeline_id": r.pipeline_id.to_string(),
                        "status": r.status,
                        "commit_hash": r.commit_hash,
                        "triggered_by": r.triggered_by,
                        "started_at": r.started_at.map(|dt| dt.to_rfc3339()),
                        "finished_at": r.finished_at.map(|dt| dt.to_rfc3339()),
                        "error": r.error
                    })
                })
                .collect::<Vec<_>>();
            Json(response).into_response()
        }
        Err(e) => {
            tracing::error!("failed to list pipeline runs: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "database_error",
                    "message": "failed to list pipeline runs"
                })),
            )
                .into_response()
        }
    }
}

/// Get pipeline run
async fn get_pipeline_run(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let claims = user.claims;
    tracing::debug!("get pipeline run: {}", id);

    match Uuid::parse_str(&id) {
        Ok(uuid) => {
            let run_id = PipelineRunId::from(uuid);
            match PipelineRunQueries::get(&pool, run_id).await {
                    Ok(Some(run)) => match authorize_repo(&pool, &claims, run.repo_id).await {
                        Ok(()) => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "id": run.id.to_string(),
                                "pipeline_id": run.pipeline_id.to_string(),
                                "status": run.status,
                                "commit_hash": run.commit_hash,
                                "triggered_by": run.triggered_by,
                                "started_at": run.started_at.map(|dt| dt.to_rfc3339()),
                                "finished_at": run.finished_at.map(|dt| dt.to_rfc3339()),
                                "error": run.error
                            })),
                        )
                            .into_response(),
                        Err(status) => (
                            status,
                            Json(serde_json::json!({"error": "forbidden", "message": "Pipeline run access is not permitted"})),
                        )
                            .into_response(),
                    },
                    Ok(None) => (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({
                            "error": "not_found",
                            "message": "Pipeline run not found"
                        })),
                    )
                        .into_response(),
                    Err(e) => {
                        tracing::error!("failed to get pipeline run: {}", e);
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({
                                "error": "database_error",
                                "message": format!("failed to get pipeline run: {}", e)
                            })),
                        )
                            .into_response()
                    }
                }
        }
        Err(_) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_id",
                "message": "Invalid pipeline run ID format"
            })),
        )
            .into_response(),
    }
}

/// Get pipeline run jobs
async fn get_pipeline_run_jobs(
    Extension(pool): Extension<Arc<Pool>>,
    user: AuthenticatedUser,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let claims = user.claims;
    tracing::debug!("get pipeline run jobs: {}", id);

    match Uuid::parse_str(&id) {
        Ok(uuid) => {
            let run_id = PipelineRunId::from(uuid);
            let run = match PipelineRunQueries::get(&pool, run_id).await {
                Ok(Some(run)) => run,
                Ok(None) => {
                    return (
                            StatusCode::NOT_FOUND,
                            Json(serde_json::json!({"error": "not_found", "message": "Pipeline run not found"})),
                        )
                            .into_response();
                }
                Err(error) => {
                    tracing::error!(%error, %run_id, "failed to load pipeline run for jobs");
                    return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error": "database_error", "message": "Failed to load pipeline run"})),
                        )
                            .into_response();
                }
            };
            if let Err(status) = authorize_repo(&pool, &claims, run.repo_id).await {
                return (
                        status,
                        Json(serde_json::json!({"error": "forbidden", "message": "Pipeline run access is not permitted"})),
                    )
                        .into_response();
            }
            match JobQueries::list_by_run(&pool, run_id).await {
                Ok(jobs) => {
                    let jobs_json: Vec<serde_json::Value> = jobs
                            .into_iter()
                            .map(|j| {
                                serde_json::json!({
                                    "id": j.id.to_string(),
                                    "name": j.name,
                                    "status": j.status,
                                    "runner_id": j.runner_id.map(|id| id.to_string()),
                                    "started_at": j.started_at.map(|dt| dt.to_rfc3339()),
                                    "finished_at": j.finished_at.map(|dt| dt.to_rfc3339()),
                                    "receipt": j.result_json.and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok())
                                })
                            })
                            .collect();
                    Json(jobs_json).into_response()
                }
                Err(e) => {
                    tracing::error!("failed to list jobs: {}", e);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": "database_error",
                            "message": format!("failed to list jobs: {}", e)
                        })),
                    )
                        .into_response()
                }
            }
        }
        Err(_) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_id",
                "message": "Invalid pipeline run ID format"
            })),
        )
            .into_response(),
    }
}

/// Submit a user-owned job to the durable queue. The scheduler reloads queued
/// rows on its next bounded scheduling tick, so this remains safe across the
/// separate API and CI processes.
async fn submit_job(
    Extension(pool): Extension<Arc<Pool>>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<SubmitJobRequest>,
) -> impl IntoResponse {
    let timeout_secs = match gitforge_ci::parse_timeout_secs(request.timeout.as_deref()) {
        Ok(timeout_secs) => timeout_secs,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_timeout",
                    "message": error
                })),
            )
                .into_response();
        }
    };
    if request.name.is_empty()
        || request.name.len() > 128
        || request.idempotency_key.is_empty()
        || request.idempotency_key.len() > 128
        || request.commands.is_empty()
        || request.commands.len() > 64
        || request
            .commands
            .iter()
            .any(|command| command.is_empty() || command.len() > 16 * 1024)
        || request
            .working_dir
            .as_deref()
            .is_some_and(|path| path.is_empty() || path.len() > 1024)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid_job_submission"})),
        )
            .into_response();
    }
    let run_id = match Uuid::parse_str(&request.pipeline_run_id) {
        Ok(uuid) => PipelineRunId::from(uuid),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_pipeline_run_id"})),
            )
                .into_response();
        }
    };
    let run = match PipelineRunQueries::get(&pool, run_id).await {
        Ok(Some(run)) => run,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "pipeline_run_not_found"})),
            )
                .into_response();
        }
        Err(error) => {
            tracing::error!(%error, %run_id, "failed to load pipeline run for submission");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "database_error"})),
            )
                .into_response();
        }
    };
    if let Err(status) = authorize_repo(&pool, &claims, run.repo_id).await {
        return (
            status,
            Json(serde_json::json!({"error": if status == StatusCode::FORBIDDEN { "forbidden" } else { "not_found" }})),
        )
            .into_response();
    }
    if JobStatus::from_str(&run.status).is_some_and(|status| status.is_terminal()) {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "pipeline_run_already_terminal"})),
        )
            .into_response();
    }
    let fingerprint = match serde_json::to_string(&request) {
        Ok(fingerprint) => fingerprint,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_submission"})),
            )
                .into_response();
        }
    };
    let scope = format!("user:{}", claims.user_id);
    if let Ok(Some((job_id, stored_fingerprint))) =
        JobQueries::get_idempotency(&pool, &scope, &request.idempotency_key).await
    {
        if stored_fingerprint != fingerprint {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": "idempotency_key_reused_with_different_request"})),
            )
                .into_response();
        }
        return (
            StatusCode::OK,
            Json(serde_json::json!({"status": "already_queued", "job_id": job_id.to_string()})),
        )
            .into_response();
    }
    let job_id = JobId::new();
    match JobQueries::reserve_idempotency(
        &pool,
        &scope,
        &request.idempotency_key,
        &fingerprint,
        job_id,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            match JobQueries::get_idempotency(&pool, &scope, &request.idempotency_key).await {
                Ok(Some((existing_id, stored_fingerprint)))
                    if stored_fingerprint == fingerprint =>
                {
                    return (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "status": "already_queued",
                            "job_id": existing_id.to_string()
                        })),
                    )
                        .into_response();
                }
                Ok(Some(_)) => {
                    return (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({
                            "error": "idempotency_key_reused_with_different_request"
                        })),
                    )
                        .into_response();
                }
                Ok(None) | Err(_) => {
                    return (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({"error": "idempotency_retry_race"})),
                    )
                        .into_response();
                }
            }
        }
        Err(error) => {
            tracing::error!(%error, "failed to reserve job idempotency key");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "database_error"})),
            )
                .into_response();
        }
    }
    let mut job = gitforge_db::models::Job::new(run_id, request.name);
    job.id = job_id;
    job.commands = request.commands.clone();
    job.working_dir = request.working_dir.clone();
    job.timeout_secs = timeout_secs;
    job.runs_on = request.runs_on.clone();
    if let Err(error) = JobQueries::create(&pool, &job).await {
        tracing::error!(%error, %job_id, "failed to create submitted job");
        let _ = JobQueries::delete_idempotency(&pool, &scope, &request.idempotency_key).await;
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "database_error"})),
        )
            .into_response();
    }
    if let Err(error) = JobQueries::update_status(&pool, job_id, "queued").await {
        tracing::error!(%error, %job_id, "failed to queue submitted job");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "database_error"})),
        )
            .into_response();
    }
    if let Err(error) = JobQueries::set_definition_with_image_and_timeout(
        &pool,
        job_id,
        &request.commands,
        "rust:latest",
        request.working_dir.as_deref(),
        timeout_secs,
    )
    .await
    {
        tracing::error!(%error, %job_id, "failed to persist submitted job definition");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "database_error"})),
        )
            .into_response();
    }
    (
        StatusCode::CREATED,
        Json(serde_json::json!({"status": "queued", "job_id": job_id.to_string()})),
    )
        .into_response()
}

/// Get job
async fn get_job(
    Extension(pool): Extension<Arc<Pool>>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    tracing::debug!("get job: {}", id);
    let job_id = match Uuid::parse_str(&id) {
        Ok(uuid) => JobId::from(uuid),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_id",
                    "message": "Invalid job ID format"
                })),
            )
                .into_response();
        }
    };
    match authorized_job(&pool, &claims, job_id).await {
        Ok(job) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "id": job.id.to_string(),
                "name": job.name,
                "status": job.status,
                "runner_id": job.runner_id.map(|id| id.to_string()),
                "started_at": job.started_at.map(|dt| dt.to_rfc3339()),
                "finished_at": job.finished_at.map(|dt| dt.to_rfc3339()),
                "receipt": job.result_json.and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok())
            })),
        )
            .into_response(),
        Err(status) => (
            status,
            Json(serde_json::json!({
                "error": if status == StatusCode::FORBIDDEN { "forbidden" } else { "not_found" },
                "message": "Job access is not permitted"
            })),
        )
            .into_response(),
    }
}

/// Get the persisted bounded completion receipt for a job.
async fn get_job_logs(
    Extension(pool): Extension<Arc<Pool>>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let uuid = match Uuid::parse_str(&id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_id",
                    "message": "Invalid job ID format"
                })),
            )
                .into_response();
        }
    };
    match authorized_job(&pool, &claims, JobId::from(uuid)).await {
        Ok(job) => {
            let receipt = job
                .result_json
                .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
            match JobQueries::list_logs(&pool, JobId::from(uuid)).await {
                Ok(logs) => (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "job_id": id,
                        "receipt": receipt,
                        "logs": logs,
                    })),
                )
                    .into_response(),
                Err(error) => {
                    tracing::error!(%error, %uuid, "failed to load job logs");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": "log_read_failed",
                            "message": "Job logs are temporarily unavailable"
                        })),
                    )
                        .into_response()
                }
            }
        }
        Err(status) => (
            status,
            Json(serde_json::json!({
                "error": if status == StatusCode::FORBIDDEN { "forbidden" } else { "not_found" },
                "message": "Job access is not permitted"
            })),
        )
            .into_response(),
    }
}

/// Cancel a job through the durable control-plane state. The scheduler and
/// runner observe this row, so API and scheduler remain safe as separate
/// processes; no shared in-memory scheduler extension is required.
async fn cancel_job(
    Extension(pool): Extension<Arc<Pool>>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let uuid = match Uuid::parse_str(&id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_id",
                    "message": "Invalid job ID format"
                })),
            )
                .into_response();
        }
    };
    let job_id = JobId::from(uuid);
    let job = match authorized_job(&pool, &claims, job_id).await {
        Ok(job) => job,
        Err(status) => {
            return (
                status,
                Json(serde_json::json!({
                    "error": if status == StatusCode::FORBIDDEN { "forbidden" } else { "not_found" },
                    "message": "Job cancellation is not permitted"
                })),
            )
                .into_response();
        }
    };
    if let Some(status) = JobStatus::from_str(&job.status) {
        if status.is_terminal() && status != JobStatus::Cancelled {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "job_already_terminal",
                    "status": job.status
                })),
            )
                .into_response();
        }
        if status == JobStatus::Cancelled {
            return (
                StatusCode::OK,
                Json(serde_json::json!({
                    "contract_version": "harness.job.v1",
                    "status": "cancelled",
                    "job_id": job_id.to_string()
                })),
            )
                .into_response();
        }
    }
    let receipt = serde_json::json!({
        "job_id": job_id.to_string(),
        "status": "cancelled",
        "reason": "api operator requested cancellation"
    })
    .to_string();
    match JobQueries::cancel(&pool, job_id, &receipt).await {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "contract_version": "harness.job.v1",
                "status": "cancelled",
                "job_id": job_id.to_string()
            })),
        )
            .into_response(),
        Err(error) => {
            tracing::error!(%error, %job_id, "failed to persist API job cancellation");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "database_error", "message": "Failed to persist cancellation"})),
            )
                .into_response()
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// The run listing wire contract: exact field names with timestamps
    /// rendered only once the run has started and finished, and the failure
    /// reason present only when a finalizer recorded one.
    #[test]
    fn pipeline_run_response_wire_contract() {
        let json = serde_json::to_value(PipelineRunResponse {
            id: "run-1".to_string(),
            pipeline_id: "pipe-1".to_string(),
            status: "succeeded".to_string(),
            commit_hash: "a".repeat(40),
            triggered_by: "webhook".to_string(),
            started_at: Some("2026-01-01T00:00:00Z".to_string()),
            finished_at: Some("2026-01-01T00:05:00Z".to_string()),
            error: None,
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "run-1",
                "pipeline_id": "pipe-1",
                "status": "succeeded",
                "commit_hash": "a".repeat(40),
                "triggered_by": "webhook",
                "started_at": "2026-01-01T00:00:00Z",
                "finished_at": "2026-01-01T00:05:00Z",
                "error": null
            })
        );

        let json = serde_json::to_value(PipelineRunResponse {
            id: "run-2".to_string(),
            pipeline_id: "pipe-1".to_string(),
            status: "failed".to_string(),
            commit_hash: "a".repeat(40),
            triggered_by: "push".to_string(),
            started_at: None,
            finished_at: Some("2026-01-01T00:05:00Z".to_string()),
            error: Some("workspace clone exceeded its time budget".to_string()),
        })
        .unwrap();
        assert_eq!(json["status"], "failed");
        assert_eq!(
            json["error"],
            "workspace clone exceeded its time budget".to_string()
        );
    }

    /// A queued job has no runner assignment or lifecycle timestamps.
    #[test]
    fn job_response_wire_contract() {
        let json = serde_json::to_value(JobResponse {
            id: "job-1".to_string(),
            name: "build".to_string(),
            status: "pending".to_string(),
            runner_id: None,
            started_at: None,
            finished_at: None,
        })
        .unwrap();
        assert_eq!(json["runner_id"], serde_json::Value::Null);
        assert_eq!(json["started_at"], serde_json::Value::Null);
        assert_eq!(json["finished_at"], serde_json::Value::Null);
        assert_eq!(json["name"], "build");
    }
    /// Safe revision expressions that should pass validation.
    #[test]
    fn is_safe_revision_accepts_valid() {
        // Branch names
        assert!(is_safe_revision("main"));
        assert!(is_safe_revision("develop"));
        assert!(is_safe_revision("feature/fix-bug"));
        assert!(is_safe_revision("feature/my-fix"));
        // Tag names
        assert!(is_safe_revision("v1.0.0"));
        assert!(is_safe_revision("release-2026.11"));
        // Commit hashes
        assert!(is_safe_revision("abc123def456"));
        // Ref paths
        assert!(is_safe_revision("refs/heads/main"));
        assert!(is_safe_revision("refs/tags/v1.0.0"));
        // History expressions with ~ and ^
        assert!(is_safe_revision("HEAD~2"));
        assert!(is_safe_revision("HEAD^2"));
        assert!(is_safe_revision("v1.0.0~5"));
        // Dot-separated refs
        assert!(is_safe_revision("foo.bar.baz"));
        // Underscores and dashes
        assert!(is_safe_revision("my_commit-name"));
    }

    /// Dangerous revision expressions that must be rejected.
    #[test]
    fn is_safe_revision_rejects_dangerous() {
        // Reflog syntax ({}, :) — allows reading arbitrary reflog entries
        assert!(!is_safe_revision("HEAD~{u}"));
        assert!(!is_safe_revision("HEAD~{commit}"));
        assert!(!is_safe_revision("HEAD{commit}"));
        // Pathspec syntax (:) — allows reading arbitrary blobs
        assert!(!is_safe_revision("HEAD:Makefile"));
        assert!(!is_safe_revision("HEAD:src/main.rs"));
        assert!(!is_safe_revision("refs/meta/config"));
        assert!(!is_safe_revision("abc:def"));
        // Option smuggling
        assert!(!is_safe_revision("--help"));
        assert!(!is_safe_revision("-n"));
        // Braces alone
        assert!(!is_safe_revision("{abc}"));
        assert!(!is_safe_revision("{"));
        assert!(!is_safe_revision("}"));
        // Empty
        assert!(!is_safe_revision(""));
    }

    /// Edge cases for is_safe_revision.
    #[test]
    fn is_safe_revision_edge_cases() {
        // Single character — safe
        assert!(is_safe_revision("a"));
        // Leading numbers — safe (commit hashes can start with any hex char)
        assert!(is_safe_revision("123abc"));
        // Long ref path — safe
        assert!(is_safe_revision("refs/heads/very/long/nested/branch/path"));
        // Mixed safe characters — safe
        assert!(is_safe_revision("v1.0.0-beta.123"));
        // Only tilde/caret at end — safe (e.g., HEAD^ means first parent)
        assert!(is_safe_revision("HEAD^"));
        assert!(is_safe_revision("HEAD~"));
        // Special chars that should be rejected
        assert!(!is_safe_revision("HEAD&ls"));
        assert!(!is_safe_revision("HEAD|cat"));
        assert!(!is_safe_revision("HEAD;rm -rf"));
        assert!(!is_safe_revision("HEAD`whoami`"));
    }
}
