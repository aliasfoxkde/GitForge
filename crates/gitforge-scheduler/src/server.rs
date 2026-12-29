//! Scheduler HTTP server

use crate::assigner::JobOutcome;
use crate::Scheduler;
use axum::{
    body::Bytes,
    extract::Request,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::IntoResponse,
    response::Response,
    routing::{get, post},
    Json, Router,
};
use gitforge_common::{
    JobExistenceRequest, JobExistenceResponse, JobId, JobRowState, Lane, RunnerId, VolumeSpec,
};
use gitforge_db::models::{Runner, RunnerType};
use gitforge_storage::{Artifact, ArtifactId, ArtifactStore, FileStorage, MAX_ARTIFACT_BYTES};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

/// Application state for scheduler server
#[derive(Clone)]
pub struct SchedulerServerState {
    pub scheduler: Arc<Scheduler>,
    runner_auth_token: Option<Arc<str>>,
    operator_auth_token: Option<Arc<str>>,
    /// Alternate credential accepted only on `POST /runners`
    /// (`GITFORGE_RUNNER_REGISTRATION_TOKEN`, #357). A deployment can rotate
    /// the runner job token without re-provisioning every runner, and the
    /// registration secret never authorizes job fetch/complete/heartbeat.
    registration_auth_token: Option<Arc<str>>,
    artifact_storage: Option<Arc<FileStorage>>,
}

/// Runner registration request
#[derive(Debug, Deserialize)]
pub struct RegisterRunnerRequest {
    pub name: String,
    #[serde(rename = "type")]
    pub runner_type: String,
    pub capacity: i32,
    /// Shared host/storage identity used for same-domain admission.
    #[serde(default)]
    pub storage_domain: String,
    /// Admission features this runner enforces locally. Missing capabilities
    /// are treated as unsupported so a pre-lease runner cannot receive work.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Capability labels the runner advertises for `runs_on` matching
    /// (DRS-505). Distinct from `capabilities`, which gates protocol
    /// features; these describe the workload surface (gpu, arm64, ...).
    #[serde(default)]
    pub labels: Vec<String>,
}

/// Optional heartbeat attestation for the currently paused generation.
#[derive(Debug, Default, Deserialize)]
pub struct RunnerDrainAckRequest {
    pub generation: i64,
    #[serde(default)]
    pub active_job_ids: Vec<String>,
    #[serde(default)]
    pub owned_container_ids: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RunnerHeartbeatRequest {
    #[serde(default)]
    pub drain_ack: Option<RunnerDrainAckRequest>,
}

/// Job info for pending jobs response
#[derive(Debug, Serialize)]
pub struct PendingJobInfo {
    pub contract_version: &'static str,
    pub job_id: String,
    pub name: String,
    pub pipeline_run_id: String,
    pub commands: Vec<String>,
    pub image: String,
    /// Explicit runner-host workspace path for the current assignment.
    pub workspace_path: Option<String>,
    /// Container cwd, separate from the host workspace bind source.
    pub container_working_dir: Option<String>,
    /// Per-command container cwd, aligned with `commands`.
    pub step_working_directories: Vec<Option<String>>,
    /// Legacy host workspace path retained for older runners.
    pub working_dir: Option<String>,
    pub timeout_secs: u64,
    /// Whether this job consumes the shared host storage/build slot.
    pub storage_sensitive: bool,
    /// Environment variables injected into every step exec. Runners on an
    /// older contract never read this key, and this side always sends it,
    /// so no version negotiation is needed.
    pub env: HashMap<String, String>,
    /// Host mounts the job's container needs. Runners on an older contract
    /// never read this key; this side always sends it, so no version
    /// negotiation is needed.
    pub volumes: Vec<VolumeSpec>,
    /// Failure-injection request (M10). Absent (`None`) for every job
    /// enqueued without a fault; runners on an older contract ignore it.
    pub fault: Option<gitforge_common::Fault>,
    pub runner_id: String,
    pub lease_token: String,
}

#[derive(Debug, Deserialize)]
struct PendingJobsQuery {
    runner_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LeaseRequest {
    runner_id: String,
    lease_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeferJobRequest {
    runner_id: String,
    lease_token: String,
    reason: String,
}

#[derive(Debug, Deserialize)]
struct LogAppendRequest {
    runner_id: String,
    lease_token: String,
    chunk: String,
    /// Batched chunks: when present and non-empty, all chunks are appended in
    /// one transaction (one lease check, one COMMIT). `chunk` stays the
    /// back-compat single-chunk form; it is ignored when `chunks` is sent.
    #[serde(default)]
    chunks: Vec<String>,
}

/// Authenticated operator submission. The idempotency key is mandatory so a
/// retry after a lost response cannot start duplicate work.
#[derive(Debug, Deserialize, Serialize)]
pub struct SubmitJobRequest {
    pub pipeline_run_id: String,
    pub repo_id: String,
    pub commands: Vec<String>,
    pub working_dir: Option<String>,
    pub idempotency_key: String,
}

/// Create scheduler server state
pub fn create_state(scheduler: Scheduler) -> SchedulerServerState {
    create_state_with_artifact_storage(scheduler, None)
}

/// Create scheduler state with an optional shared artifact store. The CI
/// service should attach the same root used by the API gateway.
pub fn create_state_with_artifact_storage(
    scheduler: Scheduler,
    artifact_storage: Option<Arc<FileStorage>>,
) -> SchedulerServerState {
    let shared = std::env::var("GITFORGE_SCHEDULER_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .map(Arc::from);
    let runner = std::env::var("GITFORGE_RUNNER_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .map(Arc::from)
        .or_else(|| shared.clone());
    // The dedicated registration token is read here (not in the CI service)
    // so the credential decision stays inside the crate that enforces it.
    let registration = std::env::var("GITFORGE_RUNNER_REGISTRATION_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .map(Arc::from);
    let operator = std::env::var("GITFORGE_SCHEDULER_OPERATOR_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .map(Arc::from)
        .or(shared);
    SchedulerServerState {
        scheduler: Arc::new(scheduler),
        runner_auth_token: runner,
        operator_auth_token: operator,
        registration_auth_token: registration,
        artifact_storage,
    }
}

impl SchedulerServerState {
    /// Attach the shared artifact store used by the API gateway.
    pub fn with_artifact_storage(mut self, storage: Arc<FileStorage>) -> Self {
        self.artifact_storage = Some(storage);
        self
    }
}

/// Create scheduler routes
pub fn scheduler_routes<S: Clone + Send + Sync + 'static>(
    state: SchedulerServerState,
) -> Router<S> {
    let runner_auth_token = state.runner_auth_token.clone();
    let operator_auth_token = state.operator_auth_token.clone();
    scheduler_routes_with_tokens(state, runner_auth_token, operator_auth_token)
}

/// Build scheduler routes with independently scoped runner and operator
/// credentials. Public so integration tests and colocated service harnesses
/// can exercise the real HTTP boundary without relying on process globals.
pub fn scheduler_routes_with_tokens<S: Clone + Send + Sync + 'static>(
    state: SchedulerServerState,
    runner_auth_token: Option<Arc<str>>,
    operator_auth_token: Option<Arc<str>>,
) -> Router<S> {
    let registration_auth_token = state.registration_auth_token.clone();
    let lifecycle_runner_token = runner_auth_token.clone();
    let runner_routes = Router::new()
        .route("/runners/{id}/heartbeat", post(runner_heartbeat))
        .route("/jobs/pending", get(get_pending_jobs))
        .route("/jobs/existence", post(post_job_existence))
        .route("/queue/status", get(get_queue_status))
        .route("/jobs/{id}/claim", post(claim_job))
        .route("/jobs/{id}/defer", post(defer_job))
        .route("/jobs/{id}/started", post(start_job))
        .route("/jobs/{id}/heartbeat", post(job_heartbeat))
        .route("/jobs/{id}/logs", post(append_job_log))
        .route("/jobs/{id}/artifacts", post(upload_job_artifact))
        .layer(DefaultBodyLimit::max(MAX_ARTIFACT_BYTES as usize))
        .route("/jobs/{id}/cancelled", get(job_cancelled))
        .route("/jobs/{id}/complete", post(complete_job))
        .layer(middleware::from_fn(move |request, next: Next| {
            require_scheduler_auth(request, next, lifecycle_runner_token.clone(), "runner")
        }));
    // Registration is its own credential scope: it accepts the runner token
    // (back-compat) or the dedicated registration token (#357), but the
    // registration token must not reach job lifecycle routes.
    let registration_routes = Router::new()
        .route("/runners", post(register_runner))
        .layer(middleware::from_fn(move |request, next: Next| {
            require_registration_auth(
                request,
                next,
                runner_auth_token.clone(),
                registration_auth_token.clone(),
            )
        }));
    let operator_routes = Router::new()
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/jobs", post(submit_job))
        .route("/pipelines/runs/{id}", get(get_pipeline_run))
        .layer(middleware::from_fn(move |request, next: Next| {
            require_scheduler_auth(request, next, operator_auth_token.clone(), "operator")
        }));
    runner_routes
        .merge(registration_routes)
        .merge(operator_routes)
        .with_state(state)
}

/// Answer, per job id, whether the authoritative store has a row for it.
///
/// The runner stamps a job-shaped id on every container it creates. For a
/// real job the store has a row, because the row is written when the job
/// is enqueued — before the job can be dispatched to a runner. A container
/// whose job id the store has never heard of was therefore never a job
/// container, which is the only way to tell the warm pool's leftovers
/// apart from an abandoned job.
///
/// The answer is per id and never global: an id the store cannot speak
/// for is answered `unknown`, and `unknown` never authorises a removal.
async fn post_job_existence(
    State(state): State<SchedulerServerState>,
    Json(request): Json<JobExistenceRequest>,
) -> impl IntoResponse {
    let mut parsed: Vec<JobId> = Vec::with_capacity(request.job_ids.len());
    let mut states: HashMap<String, JobRowState> = HashMap::new();
    for raw in request.job_ids {
        match Uuid::parse_str(raw.trim()) {
            Ok(uuid) => parsed.push(JobId::from(uuid)),
            // A malformed id is not evidence of anything. Answer `unknown`
            // so a parse failure can never become a removal.
            Err(_) => {
                states.insert(raw, JobRowState::Unknown);
            }
        }
    }
    let resolved = state.scheduler.job_row_states(&parsed).await;
    for job_id in parsed {
        let answer = resolved
            .get(&job_id)
            .copied()
            .unwrap_or(JobRowState::Unknown);
        states.insert(job_id.to_string(), answer);
    }
    (StatusCode::OK, Json(JobExistenceResponse { states }))
}

async fn require_scheduler_auth(
    request: Request,
    next: Next,
    expected: Option<Arc<str>>,
    role: &'static str,
) -> Response {
    let Some(expected) = expected else {
        tracing::error!(%role, "scheduler API credential is unset; refusing access");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "scheduler_auth_not_configured"})),
        )
            .into_response();
    };
    let supplied = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if supplied == Some(&format!("Bearer {expected}")) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "scheduler_auth_required"})),
        )
            .into_response()
    }
}

/// Registration bootstrap credential check (#357): accepts the runner job
/// token (single-secret deployments) or the dedicated registration token.
/// When neither is configured the endpoint fails closed with 503, mirroring
/// the gateway's registration-disabled contract.
async fn require_registration_auth(
    request: Request,
    next: Next,
    runner_token: Option<Arc<str>>,
    registration_token: Option<Arc<str>>,
) -> Response {
    let accepted: Vec<Arc<str>> = [runner_token, registration_token]
        .into_iter()
        .flatten()
        .collect();
    if accepted.is_empty() {
        tracing::error!("runner registration refused: no registration credential is configured");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "registration_disabled"})),
        )
            .into_response();
    }
    let supplied = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if supplied.is_some_and(|token| accepted.iter().any(|entry| &**entry == token)) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "scheduler_auth_required"})),
        )
            .into_response()
    }
}

/// Return a durable pipeline run for LAN control-plane adapters.
async fn get_pipeline_run(
    State(state): State<SchedulerServerState>,
    Path(run_id): Path<String>,
) -> impl IntoResponse {
    let run_id = match Uuid::parse_str(&run_id) {
        Ok(id) => gitforge_common::PipelineRunId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_pipeline_run_id"})),
            )
        }
    };
    match state.scheduler.get_pipeline_run(run_id).await {
        Ok(Some(run)) => match state.scheduler.get_pipeline_run_jobs(run_id).await {
            Ok(jobs) => {
                let mut payload = match serde_json::to_value(run) {
                    Ok(serde_json::Value::Object(object)) => object,
                    Ok(_) | Err(_) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error": "pipeline_run_serialize_failed"})),
                        )
                    }
                };
                payload.insert("jobs".to_string(), serde_json::json!(jobs));
                (StatusCode::OK, Json(serde_json::Value::Object(payload)))
            }
            Err(error) => {
                tracing::error!(%error, %run_id, "failed to load pipeline jobs");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "pipeline_job_lookup_failed"})),
                )
            }
        },
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "pipeline_run_not_found"})),
        ),
        Err(error) => {
            tracing::error!(%error, %run_id, "failed to load pipeline run");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "pipeline_run_lookup_failed"})),
            )
        }
    }
}

/// Register a new runner
async fn register_runner(
    State(state): State<SchedulerServerState>,
    Json(request): Json<RegisterRunnerRequest>,
) -> impl IntoResponse {
    if !request
        .capabilities
        .iter()
        .any(|capability| capability.as_str() == gitforge_common::HOST_STORAGE_LEASE_CAPABILITY)
    {
        return (
            StatusCode::UPGRADE_REQUIRED,
            Json(serde_json::json!({
                "error": "runner_capability_required",
                "capability": gitforge_common::HOST_STORAGE_LEASE_CAPABILITY,
            })),
        );
    }

    let runner_type = match request.runner_type.as_str() {
        "docker" => RunnerType::Docker,
        "firecracker" => RunnerType::Firecracker,
        "bare-metal" | "bare_metal" => RunnerType::BareMetal,
        _ => RunnerType::Docker,
    };

    let mut runner = Runner::new(request.name, runner_type, request.capacity);
    runner.storage_domain = request.storage_domain;
    runner.labels = request.labels;

    let runner = state.scheduler.register_runner(runner).await;

    tracing::info!("runner {} registered via HTTP", runner.id);

    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": runner.id.to_string(),
            "name": runner.name,
            "type": runner.runner_type,
            "status": runner.status,
            "capacity": runner.capacity,
            "storage_domain": runner.storage_domain,
        })),
    )
}

/// Runner heartbeat
async fn runner_heartbeat(
    State(state): State<SchedulerServerState>,
    Path(runner_id): Path<String>,
    request: Option<Json<RunnerHeartbeatRequest>>,
) -> impl IntoResponse {
    let runner_id: RunnerId = match Uuid::parse_str(&runner_id) {
        Ok(id) => RunnerId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_runner_id",
                    "message": "Invalid runner ID format"
                })),
            )
        }
    };

    let mut drain_ack_accepted = None;
    if let Some(ack) = request.and_then(|Json(request)| request.drain_ack) {
        match state
            .scheduler
            .record_runner_drain_receipt(
                runner_id,
                ack.generation,
                &ack.active_job_ids,
                &ack.owned_container_ids,
            )
            .await
        {
            Ok(accepted) => drain_ack_accepted = Some(accepted),
            Err(error) => {
                tracing::warn!(%error, %runner_id, "failed to record runner drain receipt");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({"error": "drain_receipt_unavailable"})),
                );
            }
        }
    }

    if !state.scheduler.heartbeat(runner_id).await {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "runner_not_registered"})),
        );
    }

    let Some((paused, pause_generation)) = state.scheduler.runner_control(runner_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "runner_not_registered"})),
        );
    };

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "paused": paused,
            "pause_generation": pause_generation,
            "drain_ack_accepted": drain_ack_accepted
        })),
    )
}

/// Cancel a queued, assigned, or running job and persist the terminal state.
async fn cancel_job(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let job_id = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_id"})),
            )
        }
    };
    if !state.scheduler.job_exists(job_id).await {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "job_not_found", "job_id": job_id.to_string()})),
        );
    }
    state.scheduler.cancel(job_id).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "contract_version": "harness.job.v1",
            "status": "cancelled",
            "job_id": job_id.to_string(),
        })),
    )
}

async fn submit_job(
    State(state): State<SchedulerServerState>,
    Json(request): Json<SubmitJobRequest>,
) -> impl IntoResponse {
    if request.idempotency_key.is_empty() || request.idempotency_key.len() > 128 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid_idempotency_key"})),
        );
    }
    if request.commands.is_empty()
        || request.commands.len() > 64
        || request
            .commands
            .iter()
            .any(|command| command.is_empty() || command.len() > 16 * 1024)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid_commands"})),
        );
    }
    if request
        .working_dir
        .as_deref()
        .is_some_and(|path| path.is_empty() || path.len() > 1024)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid_working_dir"})),
        );
    }
    let pipeline_run_id = match Uuid::parse_str(&request.pipeline_run_id) {
        Ok(id) => gitforge_common::PipelineRunId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_pipeline_run_id"})),
            )
        }
    };
    let repo_id = match Uuid::parse_str(&request.repo_id) {
        Ok(id) => gitforge_common::RepoId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_repo_id"})),
            )
        }
    };
    match state.scheduler.get_pipeline_run(pipeline_run_id).await {
        Ok(Some(run)) if run.repo_id == repo_id => {}
        Ok(Some(_)) => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": "pipeline_run_repository_mismatch"})),
            )
        }
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "pipeline_run_not_found"})),
            )
        }
        Err(error) => {
            tracing::error!(%error, %pipeline_run_id, "failed to validate pipeline run");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "pipeline_run_lookup_failed"})),
            );
        }
    }
    let fingerprint = match serde_json::to_string(&request) {
        Ok(value) => value,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_request"})),
            )
        }
    };
    match state
        .scheduler
        .submit_idempotent(
            pipeline_run_id,
            repo_id,
            request.commands,
            request.working_dir,
            &request.idempotency_key,
            &fingerprint,
        )
        .await
    {
        Ok((job_id, true)) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "contract_version": "harness.job.v1",
                "status": "queued",
                "job_id": job_id.to_string()
            })),
        ),
        Ok((job_id, false)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "contract_version": "harness.job.v1",
                "status": "already_queued",
                "job_id": job_id.to_string()
            })),
        ),
        Err(error) if error.to_string().contains("idempotency_key_reused") => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "idempotency_key_reused_with_different_request"
            })),
        ),
        Err(error) => {
            tracing::error!(%error, "operator job submission failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "durable_scheduler_unavailable"})),
            )
        }
    }
}

/// Let an assigned runner observe operator cancellation and stop its local
/// executor. This does not authorize cancellation and is protected by the
/// same scheduler token as all runner-control routes.
async fn job_cancelled(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let job_id = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_id"})),
            )
        }
    };
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "contract_version": "harness.job.v1",
            "job_id": job_id.to_string(),
            "cancelled": state.scheduler.is_cancelled(job_id).await,
        })),
    )
}

/// Get pending jobs for a runner
async fn get_pending_jobs(
    State(state): State<SchedulerServerState>,
    Query(query): Query<PendingJobsQuery>,
) -> impl IntoResponse {
    // Coalesced: N runner polls must not become N full queue scans; the
    // periodic dispatch tick still reconciles unconditionally.
    state.scheduler.process_queue_coalesced().await;

    // Get jobs assigned to runners (these are pending execution)
    let assigned_jobs = state.scheduler.get_assigned_job_details().await;
    let requested_runner = query
        .runner_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .map(RunnerId::from);

    // Convert to response format
    let mut job_infos = Vec::new();
    for (job_id, runner_id, pipeline_run_id, definition) in assigned_jobs {
        if requested_runner.is_some_and(|requested| requested == runner_id) {
            if let Some(lease_token) = state.scheduler.ensure_job_lease(job_id).await {
                let storage_sensitive = definition.lane == Lane::Heavy
                    || definition
                        .commands
                        .iter()
                        .any(|command| crate::resource_class::storage_sensitive_workload(command));
                job_infos.push(PendingJobInfo {
                    contract_version: "harness.job.v1",
                    job_id: job_id.to_string(),
                    name: format!("job-{job_id}"),
                    pipeline_run_id: pipeline_run_id.to_string(),
                    commands: definition.commands,
                    image: definition.image,
                    workspace_path: definition.workspace_path,
                    container_working_dir: definition.container_working_dir,
                    step_working_directories: definition.step_working_directories,
                    working_dir: definition.working_dir,
                    timeout_secs: definition.timeout_secs,
                    storage_sensitive,
                    env: definition.env,
                    volumes: definition.volumes,
                    fault: definition.fault,
                    runner_id: runner_id.to_string(),
                    lease_token,
                });
            }
        }
    }

    Json(serde_json::json!(job_infos))
}

/// Return durable and in-memory queue counters plus the dispatch
/// observability report (R6.4): what is queued, since when, why next, and
/// who is running — without DB access.
async fn get_queue_status(State(state): State<SchedulerServerState>) -> impl IntoResponse {
    match state.scheduler.queue_status().await {
        Ok(status) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "contract_version": "scheduler.queue.v2",
                // durable_queued is the accurate name; durable_pending is a
                // deprecated alias kept for one transition window.
                "durable_queued": status.durable_queued,
                "durable_pending": status.durable_pending,
                "in_memory_queued": status.in_memory_queued,
                "assigned_jobs": status.assigned_jobs,
                "online_runners": status.online_runners,
                "queued": status.queued.iter().map(|job| serde_json::json!({
                    "job_id": job.job_id,
                    "pipeline_run_id": job.pipeline_run_id,
                    "repo_id": job.repo_id,
                    "name": job.name,
                    "priority": job.priority,
                    "waited_secs": job.waited_secs,
                })).collect::<Vec<_>>(),
                "queued_total": status.queued_total,
                "durable_queued_not_in_memory": status.durable_queued_not_in_memory,
                "next_up": status.next_up.as_ref().map(|head| serde_json::json!({
                    "job_id": head.job_id,
                    "pipeline_run_id": head.pipeline_run_id,
                    "repo_id": head.repo_id,
                    "name": head.name,
                    "priority": head.priority,
                    "waited_secs": head.waited_secs,
                })),
                "next_up_reason": status.next_up_reason,
                "per_repo_running": status.per_repo_running.iter().map(|load| serde_json::json!({
                    "repo_id": load.repo_id,
                    "running": load.running,
                })).collect::<Vec<_>>(),
                "recent_dispatch": status.recent_dispatch.iter().map(|sample| serde_json::json!({
                    "job_id": sample.job_id,
                    "latency_secs": sample.latency_secs,
                })).collect::<Vec<_>>(),
            })),
        ),
        Err(error) => {
            tracing::error!(%error, "failed to read scheduler queue status");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "queue_status_unavailable"})),
            )
        }
    }
}

/// Claim an already scheduler-assigned job with a runner lease.
async fn claim_job(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
    Json(request): Json<LeaseRequest>,
) -> impl IntoResponse {
    let job_id = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_id"})),
            )
        }
    };
    let runner_id = match Uuid::parse_str(&request.runner_id) {
        Ok(id) => RunnerId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_runner_id"})),
            )
        }
    };
    let Some(lease_token) = state.scheduler.ensure_job_lease(job_id).await else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "job_not_assigned"})),
        );
    };
    let assigned = state.scheduler.is_assigned(job_id).await == Some(runner_id);
    if !assigned {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "runner_not_assigned"})),
        );
    }
    let Some(requested) = request.lease_token else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "missing_lease_token"})),
        );
    };
    if requested != lease_token {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "invalid_lease"})),
        );
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "contract_version": "harness.job.v1",
            "status": "assigned",
            "job_id": job_id.to_string(),
            "runner_id": runner_id.to_string(),
            "lease_token": lease_token,
        })),
    )
}

/// Return a matching unstarted assignment to the queue after local admission
/// fails. Only the runner holding the current assignment lease may defer it.
fn valid_defer_reason(reason: &str) -> bool {
    matches!(
        reason,
        "host_resource_admission_busy" | "host_storage_lease_busy"
    )
}

async fn defer_job(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
    Json(request): Json<DeferJobRequest>,
) -> impl IntoResponse {
    let job_id = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_id"})),
            )
        }
    };
    let runner_id = match Uuid::parse_str(&request.runner_id) {
        Ok(id) => RunnerId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_runner_id"})),
            )
        }
    };
    if !valid_defer_reason(&request.reason) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid_defer_reason"})),
        );
    }
    match state
        .scheduler
        .defer_unstarted_assignment(job_id, runner_id, &request.lease_token)
        .await
    {
        Ok(true) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "contract_version": "harness.job.v1",
                "status": "deferred",
                "job_id": job_id.to_string(),
                "reason": request.reason,
            })),
        ),
        Ok(false) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "assignment_not_deferable"})),
        ),
        Err(error) => {
            tracing::error!(%error, %job_id, "failed to defer assigned job");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "defer_unavailable"})),
            )
        }
    }
}

/// Record the assigned-to-running transition.
async fn start_job(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
    Json(request): Json<LeaseRequest>,
) -> impl IntoResponse {
    let job_id = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_id"})),
            )
        }
    };
    let runner_id = match Uuid::parse_str(&request.runner_id) {
        Ok(id) => RunnerId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_runner_id"})),
            )
        }
    };
    let Some(lease_token) = request.lease_token else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "missing_lease_token"})),
        );
    };
    match state
        .scheduler
        .start_job(job_id, runner_id, &lease_token)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "contract_version": "harness.job.v1",
                "status": "running",
                "job_id": job_id.to_string(),
            })),
        ),
        Err(error) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": error.to_string()})),
        ),
    }
}

/// Per-job liveness proof from the executing runner (#243).
///
/// Distinct from the runner-global heartbeat on purpose: this is lease-gated
/// evidence that THIS execution is still being driven, and it is what the
/// fence grace (#243) is measured against, so a starved global heartbeat can
/// no longer fail a healthy build.
async fn job_heartbeat(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
    Json(request): Json<LeaseRequest>,
) -> impl IntoResponse {
    let job_id = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_id"})),
            )
        }
    };
    let runner_id = match Uuid::parse_str(&request.runner_id) {
        Ok(id) => RunnerId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_runner_id"})),
            )
        }
    };
    let Some(lease_token) = request.lease_token else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "missing_lease_token"})),
        );
    };
    if state
        .scheduler
        .job_heartbeat(job_id, runner_id, &lease_token)
        .await
    {
        (
            StatusCode::OK,
            Json(serde_json::json!({
                "contract_version": "harness.job.v1",
                "job_id": job_id.to_string(),
                "status": "alive",
            })),
        )
    } else {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "invalid_job_lease"})),
        )
    }
}

/// Append bounded runner output while the durable lease is active.
async fn append_job_log(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
    Json(request): Json<LogAppendRequest>,
) -> impl IntoResponse {
    let job_id = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_id"})),
            )
        }
    };
    let runner_id = match Uuid::parse_str(&request.runner_id) {
        Ok(id) => RunnerId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_runner_id"})),
            )
        }
    };
    // Batch append when the runner sends a chunk list: one lease check, one
    // transaction, one COMMIT for the whole batch. The single-chunk path is
    // preserved for back-compat clients.
    let result = if !request.chunks.is_empty() {
        let refs: Vec<&str> = request.chunks.iter().map(String::as_str).collect();
        state
            .scheduler
            .append_log_chunks_with_lease(job_id, runner_id, &request.lease_token, &refs)
            .await
    } else {
        state
            .scheduler
            .append_log_with_lease(job_id, runner_id, &request.lease_token, &request.chunk)
            .await
    };
    match result {
        Ok(Some(sequence)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "contract_version": "harness.job.v1",
                "job_id": job_id.to_string(),
                "sequence": sequence,
            })),
        ),
        Ok(None) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "invalid_job_lease"})),
        ),
        Err(error) if error.to_string().contains("exceeds") => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"error": "log_limit_exceeded", "message": error.to_string()})),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(
                serde_json::json!({"error": "log_persistence_failed", "message": error.to_string()}),
            ),
        ),
    }
}

/// Upload one bounded artifact from a runner into the shared store.
/// Metadata is created server-side; the runner can provide only a safe name
/// and optional media type, never an arbitrary filesystem path.
async fn upload_job_artifact(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if body.len() as u64 > MAX_ARTIFACT_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"error": "artifact_too_large"})),
        );
    }
    let job_id = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_job_id"})),
            )
        }
    };
    let runner_id = match headers
        .get("x-runner-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Uuid::parse_str(value).ok())
    {
        Some(id) => RunnerId::from(id),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "missing_runner_id"})),
            )
        }
    };
    let Some(lease_token) = headers
        .get("x-lease-token")
        .and_then(|value| value.to_str().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "missing_lease_token"})),
        );
    };
    let Some(name) = headers
        .get("x-artifact-name")
        .and_then(|value| value.to_str().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "missing_artifact_name"})),
        );
    };
    if name.is_empty() || name.len() > 256 || name.contains('\0') || name.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid_artifact_name"})),
        );
    }
    let Some(storage) = state.artifact_storage else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "artifact_storage_not_configured"})),
        );
    };
    let active = state
        .scheduler
        .job_lease_active(job_id, runner_id, lease_token)
        .await;
    if !active {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "invalid_job_lease"})),
        );
    }

    let checksum = sha256_hex(&body);
    if let Some(expected) = headers
        .get("x-artifact-sha256")
        .and_then(|value| value.to_str().ok())
    {
        if expected != checksum {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "artifact_checksum_mismatch"})),
            );
        }
    }
    let artifact_id = ArtifactId::new();
    let artifact = Artifact {
        id: artifact_id,
        job_id,
        name: name.to_string(),
        path: format!("gitforge://artifact/{artifact_id}"),
        checksum: checksum.clone(),
        size_bytes: body.len() as u64,
        content_type: headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        created_at: chrono::Utc::now(),
    };
    let artifact_id = artifact.id.to_string();
    if let Err(error) = storage.put(&artifact, &body).await {
        tracing::error!(%error, %job_id, "failed to persist runner artifact");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "artifact_persistence_failed"})),
        );
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "contract_version": "harness.job.v1",
            "artifact_id": artifact_id,
            "job_id": job_id.to_string(),
            "name": name,
            "sha256": checksum,
            "bytes": body.len(),
        })),
    )
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Complete a job. Completion requires lease proof: the runner identity and
/// the lease token issued when the scheduler assigned the job. There is no
/// anonymous completion path — an unauthenticated completion would let any
/// runner finalize a job it was never assigned.
async fn complete_job(
    State(state): State<SchedulerServerState>,
    Path(job_id): Path<String>,
    Json(request): Json<serde_json::Value>,
) -> impl IntoResponse {
    let job_id: JobId = match Uuid::parse_str(&job_id) {
        Ok(id) => JobId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_job_id",
                    "message": "Invalid job ID format"
                })),
            )
        }
    };

    let success = request["success"].as_bool().unwrap_or(false);
    let exit_code = request["exit_code"].as_i64().unwrap_or(-1);
    let error = request["error"].as_str();
    let runner_id = request["runner_id"]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .map(RunnerId::from);
    let lease_token = request["lease_token"].as_str();

    // An explicit, known `outcome` classifies the terminal row; anything
    // else keeps the historical boolean mapping (older runners).
    let outcome = JobOutcome::from_request(success, request["outcome"].as_str());
    // The receipt records the classification the durable row was graded
    // with, not just the runner's boolean. A receipt that kept only
    // `success` could not say "the backend failed, not the commit", so a
    // stranded infrastructure failure was indistinguishable from a code
    // failure when the durable status write was lost (GF-01).
    let receipt = serde_json::json!({
        "job_id": job_id.to_string(),
        "success": success,
        "outcome": outcome.as_str(),
        "exit_code": exit_code,
        "error": error,
        "step_results": request["step_results"].clone(),
        "artifacts": request["artifacts"].clone(),
    })
    .to_string();

    if !state.scheduler.job_exists(job_id).await {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "job_not_found", "job_id": job_id.to_string()})),
        );
    }

    let assigned_runner = state.scheduler.is_assigned(job_id).await;
    let completion = match (runner_id, lease_token, assigned_runner) {
        (Some(runner_id), Some(lease_token), Some(_)) => {
            state
                .scheduler
                .complete_job_with_lease(job_id, runner_id, lease_token, outcome, receipt)
                .await
        }
        // Credentialed completions for an unassigned job are the signature of
        // an orphaned execution: restart recovery finalized the job while the
        // runner was still executing it. Say so instead of implying the
        // runner sent a malformed request.
        (Some(_), Some(_), None) => Err(anyhow::anyhow!(
            "job is no longer assigned to a runner; its durable outcome was \
             decided without this completion"
        )),
        _ => Err(anyhow::anyhow!("runner_id and lease_token are required")),
    };
    if let Err(error) = completion {
        tracing::error!("failed to persist job {} completion: {}", job_id, error);
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "completion_persistence_failed",
                "message": error.to_string(),
            })),
        );
    }

    tracing::info!(
        "job {} completed via HTTP: success={}, exit_code={}",
        job_id,
        success,
        exit_code
    );

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "completed",
            "job_id": job_id.to_string()
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Request, StatusCode};
    use gitforge_common::{PipelineRunId, RepoId};
    use tower::ServiceExt;

    fn assert_status(response: axum::response::Response, expected: StatusCode) {
        let status = response.status();
        assert_eq!(
            status, expected,
            "Expected status {expected:?}, got {status:?}"
        );
    }

    #[test]
    fn defer_reason_accepts_current_and_legacy_runner_contracts() {
        assert!(valid_defer_reason("host_resource_admission_busy"));
        assert!(valid_defer_reason("host_storage_lease_busy"));
        assert!(!valid_defer_reason("arbitrary_reason"));
    }

    #[tokio::test]
    async fn test_register_runner_handler() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);

        let request = RegisterRunnerRequest {
            name: "test-runner".to_string(),
            runner_type: "docker".to_string(),
            capacity: 4,
            storage_domain: "test-domain".to_string(),
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
        };

        let response = register_runner(axum::extract::State(state), axum::Json(request)).await;

        assert_status(response.into_response(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn test_register_runner_bare_metal_handler() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);

        let request = RegisterRunnerRequest {
            name: "bare-runner".to_string(),
            runner_type: "bare-metal".to_string(),
            capacity: 8,
            storage_domain: "bare-domain".to_string(),
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
        };

        let response = register_runner(axum::extract::State(state), axum::Json(request)).await;

        assert_status(response.into_response(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn test_runner_heartbeat_valid_uuid() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);
        let runner = Runner::new("heartbeat-runner".to_string(), RunnerType::Docker, 1);
        let runner_id = runner.id;
        state.scheduler.register_runner(runner).await;

        let response = runner_heartbeat(
            axum::extract::State(state),
            axum::extract::Path(runner_id.to_string()),
            None,
        )
        .await;

        assert_status(response.into_response(), StatusCode::OK);
    }

    #[tokio::test]
    async fn runner_heartbeat_reports_pause_generation_and_rejects_stale_drain_ack() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let scheduler = crate::Scheduler::with_db(pool.clone());
        let state = create_state(scheduler);
        let runner = Runner::new("drain-ack-runner".to_string(), RunnerType::Docker, 1);
        let runner_id = runner.id;
        state.scheduler.register_runner(runner).await;
        gitforge_db::queries::RunnerQueries::set_paused(&pool, runner_id, true)
            .await
            .unwrap();

        let response = runner_heartbeat(
            axum::extract::State(state.clone()),
            axum::extract::Path(runner_id.to_string()),
            Some(Json(RunnerHeartbeatRequest {
                drain_ack: Some(RunnerDrainAckRequest {
                    generation: 1,
                    active_job_ids: Vec::new(),
                    owned_container_ids: Vec::new(),
                }),
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["paused"], true);
        assert_eq!(body["pause_generation"], 1);
        assert_eq!(body["drain_ack_accepted"], true);

        gitforge_db::queries::RunnerQueries::set_paused(&pool, runner_id, false)
            .await
            .unwrap();
        gitforge_db::queries::RunnerQueries::set_paused(&pool, runner_id, true)
            .await
            .unwrap();
        let response = runner_heartbeat(
            axum::extract::State(state),
            axum::extract::Path(runner_id.to_string()),
            Some(Json(RunnerHeartbeatRequest {
                drain_ack: Some(RunnerDrainAckRequest {
                    generation: 1,
                    active_job_ids: Vec::new(),
                    owned_container_ids: Vec::new(),
                }),
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["pause_generation"], 2);
        assert_eq!(body["drain_ack_accepted"], false);
        assert!(
            gitforge_db::queries::RunnerQueries::drain_receipt(&pool, runner_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_runner_heartbeat_unknown_runner_is_not_found() {
        let state = create_state(crate::Scheduler::new());
        let response = runner_heartbeat(
            axum::extract::State(state),
            axum::extract::Path(uuid::Uuid::new_v4().to_string()),
            None,
        )
        .await;
        assert_status(response.into_response(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_runner_heartbeat_invalid_uuid() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);

        let response = runner_heartbeat(
            axum::extract::State(state),
            axum::extract::Path("not-a-uuid".to_string()),
            None,
        )
        .await;

        assert_status(response.into_response(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_job_heartbeat_handler_accepts_active_lease_only() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);
        let runner = Runner::new("job-beat-runner".to_string(), RunnerType::Docker, 1);
        let runner_id = runner.id;
        state.scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        state
            .scheduler
            .enqueue(
                job_id,
                gitforge_common::PipelineRunId::new(),
                gitforge_common::RepoId::new(),
            )
            .await
            .unwrap();
        state.scheduler.process_queue().await;
        let lease = state.scheduler.ensure_job_lease(job_id).await.unwrap();
        state
            .scheduler
            .start_job(job_id, runner_id, &lease)
            .await
            .unwrap();

        // The active lease proves liveness.
        let response = job_heartbeat(
            axum::extract::State(state.clone()),
            axum::extract::Path(job_id.to_string()),
            axum::Json(LeaseRequest {
                runner_id: runner_id.to_string(),
                lease_token: Some(lease.clone()),
            }),
        )
        .await;
        assert_status(response.into_response(), StatusCode::OK);

        // A rotated or fabricated token is rejected, not silently accepted.
        let response = job_heartbeat(
            axum::extract::State(state),
            axum::extract::Path(job_id.to_string()),
            axum::Json(LeaseRequest {
                runner_id: runner_id.to_string(),
                lease_token: Some("superseded-lease".to_string()),
            }),
        )
        .await;
        assert_status(response.into_response(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_get_pending_jobs_handler() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);

        let response = get_pending_jobs(
            axum::extract::State(state),
            axum::extract::Query(PendingJobsQuery { runner_id: None }),
        )
        .await;

        let resp = response.into_response();
        assert_status(resp, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_claim_job_requires_exact_assignment_lease() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);
        let runner = Runner::new("claim-runner".to_string(), RunnerType::Docker, 1);
        let runner_id = runner.id;
        state.scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        state
            .scheduler
            .enqueue(
                job_id,
                gitforge_common::PipelineRunId::new(),
                gitforge_common::RepoId::new(),
            )
            .await
            .unwrap();
        state.scheduler.process_queue().await;
        let lease = state.scheduler.ensure_job_lease(job_id).await.unwrap();

        let missing = claim_job(
            axum::extract::State(state.clone()),
            axum::extract::Path(job_id.to_string()),
            axum::Json(LeaseRequest {
                runner_id: runner_id.to_string(),
                lease_token: None,
            }),
        )
        .await
        .into_response();
        assert_status(missing, StatusCode::BAD_REQUEST);

        let stale = claim_job(
            axum::extract::State(state.clone()),
            axum::extract::Path(job_id.to_string()),
            axum::Json(LeaseRequest {
                runner_id: runner_id.to_string(),
                lease_token: Some("stale-lease".to_string()),
            }),
        )
        .await
        .into_response();
        assert_status(stale, StatusCode::CONFLICT);

        let valid = claim_job(
            axum::extract::State(state),
            axum::extract::Path(job_id.to_string()),
            axum::Json(LeaseRequest {
                runner_id: runner_id.to_string(),
                lease_token: Some(lease),
            }),
        )
        .await
        .into_response();
        assert_status(valid, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_get_queue_status_handler_reports_empty_in_memory_state() {
        let state = create_state(crate::Scheduler::new());
        let response = get_queue_status(axum::extract::State(state)).await;
        let response = response.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["contract_version"], "scheduler.queue.v2");
        assert_eq!(payload["durable_pending"], serde_json::Value::Null);
        assert_eq!(payload["in_memory_queued"], 0);
        assert_eq!(payload["assigned_jobs"], 0);
        assert_eq!(payload["online_runners"], 0);
        // The dispatch report is present and honestly empty in a fresh
        // in-memory scheduler: nothing queued, nothing next, no divergence.
        assert_eq!(payload["queued"], serde_json::json!([]));
        assert_eq!(payload["queued_total"], 0);
        assert_eq!(payload["next_up"], serde_json::Value::Null);
        assert_eq!(payload["next_up_reason"], serde_json::Value::Null);
        assert_eq!(payload["durable_queued_not_in_memory"], 0);
        assert_eq!(payload["per_repo_running"], serde_json::json!([]));
        assert_eq!(payload["recent_dispatch"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn test_get_queue_status_handler_reports_durable_pending_rows() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (queued_job, planned_job) = seed_restart_scenario(&pool, "queue-status").await;
        // durable_pending counts dispatchable rows only: the queued row is
        // waiting for a runner, while the still-planned row (durable DAG
        // planning parks unreleased stages at `pending`) must not read as
        // queue depth.
        gitforge_db::queries::JobQueries::update_status(&pool, queued_job, "queued")
            .await
            .unwrap();
        assert_eq!(
            gitforge_db::queries::JobQueries::get(&pool, planned_job)
                .await
                .unwrap()
                .expect("planned row")
                .status,
            "pending"
        );
        let state = create_state(crate::Scheduler::with_db(pool));
        let response = get_queue_status(axum::extract::State(state)).await;
        let response = response.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["durable_queued"], 1);
        assert_eq!(
            payload["durable_pending"], payload["durable_queued"],
            "the deprecated alias carries the same count during the transition"
        );
        assert_eq!(payload["in_memory_queued"], 0);
        // The durable row is not mirrored in this scheduler's queue (fresh
        // instance, recovery not run), so the report must say so: this is
        // the divergence signature that used to read as silent starvation
        // and is now visible without DB access (R6.4).
        assert_eq!(payload["durable_queued_not_in_memory"], 1);
        assert_eq!(payload["queued"], serde_json::json!([]));
        assert_eq!(payload["next_up"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn test_http_runner_protocol_uses_durable_lease() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "http-lease-owner".to_string(),
            "http-lease-owner@example.com".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo = gitforge_db::models::Repository::new(
            "http-lease-repo".to_string(),
            user.id,
            "/git/http-lease-repo".to_string(),
        );
        gitforge_db::queries::RepoQueries::create(&pool, &repo)
            .await
            .unwrap();
        let pipeline = gitforge_db::models::Pipeline {
            id: gitforge_common::PipelineId::new(),
            repo_id: repo.id,
            name: "http-lease-pipeline".to_string(),
            trigger_type: "manual".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        gitforge_db::queries::PipelineQueries::create(&pool, &pipeline)
            .await
            .unwrap();
        let run = gitforge_db::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "http-lease-owner".to_string(),
            "http-lease-commit".to_string(),
        );
        gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
            .await
            .unwrap();
        let job = gitforge_db::models::Job::new(run.id, "http-lease-job".to_string());
        let job_id = job.id;
        gitforge_db::queries::JobQueries::create(&pool, &job)
            .await
            .unwrap();

        let scheduler = crate::Scheduler::with_db(pool.clone());
        let runner = Runner::new("http-lease-runner".to_string(), RunnerType::Docker, 1);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;
        scheduler
            .enqueue_with_definition(
                job_id,
                run.id,
                repo.id,
                vec!["cargo test".to_string()],
                None,
            )
            .await
            .unwrap();
        let artifact_root =
            std::env::temp_dir().join(format!("gitforge-scheduler-artifacts-{}", Uuid::new_v4()));
        let artifact_storage = Arc::new(FileStorage::new(&artifact_root).await.unwrap());
        let state = create_state_with_artifact_storage(scheduler, Some(artifact_storage.clone()));
        let app = scheduler_routes_with_tokens(
            state,
            Some(Arc::from("runner-token")),
            Some(Arc::from("operator-token")),
        );

        let pending = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/jobs/pending?runner_id={runner_id}"))
                    .header("Authorization", "Bearer runner-token")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pending.status(), StatusCode::OK);
        let pending_body = axum::body::to_bytes(pending.into_body(), 64 * 1024)
            .await
            .unwrap();
        let assignments: Vec<serde_json::Value> = serde_json::from_slice(&pending_body).unwrap();
        assert_eq!(assignments.len(), 1);
        let lease_token = assignments[0]["lease_token"].as_str().unwrap();

        let started = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{job_id}/started"))
                    .header("Authorization", "Bearer runner-token")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({"runner_id": runner_id.to_string(), "lease_token": lease_token}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(started.status(), StatusCode::OK);

        let artifact_body = b"runner artifact";
        let artifact_checksum = sha256_hex(artifact_body);
        let artifact = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{job_id}/artifacts"))
                    .header("Authorization", "Bearer runner-token")
                    .header("Content-Type", "application/octet-stream")
                    .header("x-runner-id", runner_id.to_string())
                    .header("x-lease-token", lease_token)
                    .header("x-artifact-name", "result.txt")
                    .header("x-artifact-sha256", artifact_checksum)
                    .body(axum::body::Body::from(artifact_body.as_slice()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(artifact.status(), StatusCode::OK);
        let artifact_payload = axum::body::to_bytes(artifact.into_body(), 64 * 1024)
            .await
            .unwrap();
        let artifact_id: String = serde_json::from_slice::<serde_json::Value>(&artifact_payload)
            .unwrap()["artifact_id"]
            .as_str()
            .unwrap()
            .to_string();

        let stale_log = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{job_id}/logs"))
                    .header("Authorization", "Bearer runner-token")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "runner_id": runner_id.to_string(),
                            "lease_token": "stale",
                            "chunk": "must be fenced"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_log.status(), StatusCode::CONFLICT);

        let log = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{job_id}/logs"))
                    .header("Authorization", "Bearer runner-token")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "runner_id": runner_id.to_string(),
                            "lease_token": lease_token,
                            "chunk": "live output\n"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(log.status(), StatusCode::OK);

        let completed = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{job_id}/complete"))
                    .header("Authorization", "Bearer runner-token")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "runner_id": runner_id.to_string(),
                            "lease_token": lease_token,
                            "success": true,
                            "receipt": {"http": true}
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(completed.status(), StatusCode::OK);
        assert_eq!(
            gitforge_db::queries::JobQueries::get(&pool, job_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "succeeded"
        );
        assert_eq!(
            gitforge_db::queries::JobQueries::list_logs(&pool, job_id)
                .await
                .unwrap()[0]
                .chunk,
            "live output\n"
        );
        let stored = artifact_storage
            .get(gitforge_storage::ArtifactId::from(
                Uuid::parse_str(&artifact_id).unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(stored, artifact_body);
        let _ = tokio::fs::remove_dir_all(artifact_root).await;
    }

    #[tokio::test]
    async fn test_job_cancelled_probe_tracks_operator_cancellation() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);
        let job_id = JobId::new();

        assert!(!state.scheduler.is_cancelled(job_id).await);
        state.scheduler.cancel(job_id).await;

        let response = job_cancelled(
            axum::extract::State(state),
            axum::extract::Path(job_id.to_string()),
        )
        .await
        .into_response();
        assert_status(response, StatusCode::OK);
    }

    /// Seed user/repo/pipeline/run rows plus two jobs in `pool`, returning
    /// the job ids so tests can drive each job's durable status.
    async fn seed_restart_scenario(pool: &gitforge_db::Pool, name: &str) -> (JobId, JobId) {
        let user = gitforge_db::models::User::new(
            format!("{name}-owner"),
            format!("{name}-owner@example.com"),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(pool, &user)
            .await
            .unwrap();
        let repo = gitforge_db::models::Repository::new(
            format!("{name}-repo"),
            user.id,
            format!("/git/{name}-repo"),
        );
        gitforge_db::queries::RepoQueries::create(pool, &repo)
            .await
            .unwrap();
        let pipeline = gitforge_db::models::Pipeline {
            id: gitforge_common::PipelineId::new(),
            repo_id: repo.id,
            name: format!("{name}-pipeline"),
            trigger_type: "manual".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        gitforge_db::queries::PipelineQueries::create(pool, &pipeline)
            .await
            .unwrap();
        let run = gitforge_db::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            format!("{name}-owner"),
            format!("{name}-commit"),
        );
        gitforge_db::queries::PipelineRunQueries::create(pool, &run)
            .await
            .unwrap();
        let first = gitforge_db::models::Job::new(run.id, format!("{name}-first"));
        let second = gitforge_db::models::Job::new(run.id, format!("{name}-second"));
        gitforge_db::queries::JobQueries::create(pool, &first)
            .await
            .unwrap();
        gitforge_db::queries::JobQueries::create(pool, &second)
            .await
            .unwrap();
        (first.id, second.id)
    }

    /// After a scheduler restart, recovery fails in-flight rows: a live
    /// execution is orphaned the moment its durable row goes terminal. The
    /// read-only cancellation probe is how the runner learns this.
    #[tokio::test]
    async fn test_job_cancelled_probe_reports_terminal_durable_status() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (orphaned_job, live_job) = seed_restart_scenario(&pool, "probe-terminal").await;
        // Mirror what requeue_inflight writes for a running row on restart.
        gitforge_db::queries::JobQueries::update_status(&pool, orphaned_job, "failed")
            .await
            .unwrap();
        gitforge_db::queries::JobQueries::update_status(&pool, live_job, "running")
            .await
            .unwrap();

        let scheduler = crate::Scheduler::with_db(pool);
        assert!(!scheduler.is_cancelled(live_job).await);
        assert!(scheduler.is_cancelled(orphaned_job).await);
    }

    /// A credentialed completion for a job the restarted scheduler no longer
    /// has assigned must be rejected, and the rejection must name the
    /// orphaned execution instead of implying a malformed request.
    #[tokio::test]
    async fn test_complete_job_unassigned_reports_orphaned_outcome() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (orphaned_job, _) = seed_restart_scenario(&pool, "complete-orphan").await;
        gitforge_db::queries::JobQueries::update_status(&pool, orphaned_job, "failed")
            .await
            .unwrap();

        let scheduler = crate::Scheduler::with_db(pool);
        let state = create_state(scheduler);
        let response = complete_job(
            axum::extract::State(state),
            axum::extract::Path(orphaned_job.to_string()),
            axum::Json(serde_json::json!({
                "runner_id": uuid::Uuid::new_v4().to_string(),
                "lease_token": "pre-restart-lease",
                "success": true,
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], "completion_persistence_failed");
        assert!(
            payload["message"]
                .as_str()
                .is_some_and(|message| message.contains("no longer assigned")),
            "unexpected rejection: {payload}"
        );
    }

    /// Register a runner, enqueue one job, and drive scheduler assignment so
    /// the job carries a live lease. Returns everything needed to complete it.
    async fn assigned_job_with_lease(
        name: &str,
    ) -> (SchedulerServerState, JobId, RunnerId, String) {
        let scheduler = crate::Scheduler::new();
        let runner = Runner::new(name.to_string(), RunnerType::Docker, 1);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                gitforge_common::PipelineRunId::new(),
                gitforge_common::RepoId::new(),
                vec!["/bin/true".to_string()],
                None,
            )
            .await
            .unwrap();
        scheduler.process_queue().await;
        let lease_token = scheduler
            .ensure_job_lease(job_id)
            .await
            .expect("assigned job must have a lease");
        (create_state(scheduler), job_id, runner_id, lease_token)
    }

    #[tokio::test]
    async fn test_complete_job_unknown_job_is_not_found() {
        let state = create_state(crate::Scheduler::new());
        let response = complete_job(
            axum::extract::State(state),
            axum::extract::Path(JobId::new().to_string()),
            axum::Json(serde_json::json!({"success": true})),
        )
        .await;
        assert_status(response.into_response(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_complete_job_without_lease_proof_is_rejected() {
        let (state, job_id, _runner_id, _lease) = assigned_job_with_lease("no-lease-runner").await;
        // Assigned job, but the completion carries no runner identity or
        // lease: this must never finalize the job.
        let response = complete_job(
            axum::extract::State(state),
            axum::extract::Path(job_id.to_string()),
            axum::Json(serde_json::json!({"success": true})),
        )
        .await;
        assert_status(response.into_response(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_complete_job_success_handler() {
        let (state, job_id, runner_id, lease) = assigned_job_with_lease("success-runner").await;
        let response = complete_job(
            axum::extract::State(state.clone()),
            axum::extract::Path(job_id.to_string()),
            axum::Json(serde_json::json!({
                "runner_id": runner_id.to_string(),
                "lease_token": lease,
                "success": true
            })),
        )
        .await;
        assert_status(response.into_response(), StatusCode::OK);
        assert_eq!(state.scheduler.is_assigned(job_id).await, None);
    }

    #[tokio::test]
    async fn test_complete_job_failure_handler() {
        let (state, job_id, runner_id, lease) = assigned_job_with_lease("failure-runner").await;
        let response = complete_job(
            axum::extract::State(state.clone()),
            axum::extract::Path(job_id.to_string()),
            axum::Json(serde_json::json!({
                "runner_id": runner_id.to_string(),
                "lease_token": lease,
                "success": false,
                "error": "test error"
            })),
        )
        .await;
        assert_status(response.into_response(), StatusCode::OK);
        assert_eq!(state.scheduler.is_assigned(job_id).await, None);
    }

    /// R6.3 + DRS-505: an explicit `outcome` on the completion request
    /// requeues the durable row for another eligible runner (the
    /// infrastructure failure is not the job's verdict) while the response
    /// stays a normal 200 for the runner. The failed attempt's receipt is
    /// preserved in the row's result.
    #[tokio::test]
    async fn test_complete_job_with_infrastructure_outcome_classifies_durable_row() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        // The durable job row carries FKs, so seed user → repo → pipeline →
        // run before enqueueing; otherwise the upsert fails and the
        // scheduler fences the assignment as already-won.
        let user = gitforge_db::models::User::new(
            "infra-owner".to_string(),
            "infra-owner@example.com".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo = gitforge_db::models::Repository::new(
            "infra-repo".to_string(),
            user.id,
            "/git/infra-repo".to_string(),
        );
        gitforge_db::queries::RepoQueries::create(&pool, &repo)
            .await
            .unwrap();
        let pipeline = gitforge_db::models::Pipeline {
            id: gitforge_common::PipelineId::new(),
            repo_id: repo.id,
            name: "infra-pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        gitforge_db::queries::PipelineQueries::create(&pool, &pipeline)
            .await
            .unwrap();
        let run = gitforge_db::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "infra-owner".to_string(),
            "infra-commit".to_string(),
        );
        gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
            .await
            .unwrap();

        let scheduler = crate::Scheduler::with_db(pool.clone());
        let runner = Runner::new("infra-runner".to_string(), RunnerType::Docker, 1);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(job_id, run.id, repo.id, vec!["/bin/true".to_string()], None)
            .await
            .expect("enqueue must persist against the seeded run");
        scheduler.process_queue().await;
        let lease = scheduler
            .ensure_job_lease(job_id)
            .await
            .expect("assigned job must have a lease");
        let state = create_state(scheduler);

        let response = complete_job(
            axum::extract::State(state.clone()),
            axum::extract::Path(job_id.to_string()),
            axum::Json(serde_json::json!({
                "runner_id": runner_id.to_string(),
                "lease_token": lease,
                "success": false,
                "outcome": "infrastructure_failure",
                "error": "container backend preflight failed: preflight exec error: \
                          daemon unavailable; backend probe: ping did not answer within 10s",
            })),
        )
        .await;
        assert_status(response.into_response(), StatusCode::OK);
        assert_eq!(state.scheduler.is_assigned(job_id).await, None);

        let stored = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.status, "queued",
            "within the retry budget the row is requeued, not graded terminal"
        );
        assert!(
            stored.runner_id.is_none(),
            "the failed runner's lease must be released"
        );
        // The requeue path keeps the attempt receipt in memory
        // (completed_receipts) rather than grading the durable row, so the
        // row must show a clean queued state, not a stale error payload.
        assert!(
            stored.result_json.is_none(),
            "a requeued attempt must not leave the previous failure receipt on the durable row"
        );
    }

    #[tokio::test]
    async fn test_complete_job_invalid_uuid() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);

        let response = complete_job(
            axum::extract::State(state),
            axum::extract::Path("not-a-uuid".to_string()),
            axum::Json(serde_json::json!({
                "success": true
            })),
        )
        .await;

        assert_status(response.into_response(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_register_runner_request_deserialize() {
        let json = r#"{"name":"test-runner","type":"docker","capacity":4}"#;
        let request: RegisterRunnerRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.name, "test-runner");
        assert_eq!(request.runner_type, "docker");
        assert_eq!(request.capacity, 4);
        assert!(request.capabilities.is_empty());
    }

    #[tokio::test]
    async fn legacy_runner_registration_is_rejected_before_runner_creation() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);
        let request = RegisterRunnerRequest {
            name: "legacy-runner".to_string(),
            runner_type: "docker".to_string(),
            capacity: 2,
            storage_domain: "legacy-domain".to_string(),
            capabilities: Vec::new(),
            labels: Vec::new(),
        };

        let response = register_runner(axum::extract::State(state), axum::Json(request)).await;

        assert_status(response.into_response(), StatusCode::UPGRADE_REQUIRED);
    }

    #[test]
    fn test_pending_job_info_serialize() {
        let info = PendingJobInfo {
            contract_version: "harness.job.v1",
            job_id: "job-123".to_string(),
            name: "build".to_string(),
            pipeline_run_id: "run-456".to_string(),
            commands: vec!["cargo build".to_string()],
            image: "rust:latest".to_string(),
            workspace_path: Some("/workspace/host/run-1".to_string()),
            container_working_dir: Some("/workspace".to_string()),
            step_working_directories: Vec::new(),
            working_dir: Some("/workspace".to_string()),
            timeout_secs: 300,
            storage_sensitive: true,
            env: HashMap::from([("RUST_BACKTRACE".to_string(), "1".to_string())]),
            volumes: Vec::new(),
            fault: None,
            runner_id: "runner-123".to_string(),
            lease_token: "lease-123".to_string(),
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("job-123"));
        assert!(json.contains("build"));
        assert!(json.contains("RUST_BACKTRACE"));
        assert!(json.contains("\"storage_sensitive\":true"));
    }

    #[test]
    fn test_create_state_fn() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);
        let _ = state.scheduler;
    }

    #[test]
    fn test_scheduler_routes_creation() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);
        let _routes: Router = scheduler_routes(state);
    }

    #[tokio::test]
    async fn test_register_runner_firecracker_handler() {
        let scheduler = crate::Scheduler::new();
        let state = create_state(scheduler);

        let request = RegisterRunnerRequest {
            name: "fire-runner".to_string(),
            runner_type: "firecracker".to_string(),
            capacity: 2,
            storage_domain: "fire-domain".to_string(),
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
        };

        let response = register_runner(axum::extract::State(state), axum::Json(request)).await;

        assert_status(response.into_response(), StatusCode::CREATED);
    }

    fn authenticated_test_state() -> SchedulerServerState {
        SchedulerServerState {
            scheduler: Arc::new(crate::Scheduler::new()),
            runner_auth_token: Some(Arc::from("runner-secret")),
            operator_auth_token: Some(Arc::from("operator-secret")),
            registration_auth_token: None,
            artifact_storage: None,
        }
    }

    #[tokio::test]
    async fn runner_can_defer_matching_unstarted_assignment() {
        let scheduler = crate::Scheduler::new();
        let runner = Runner::new("defer-runner".to_string(), RunnerType::Docker, 1);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                gitforge_common::PipelineRunId::new(),
                gitforge_common::RepoId::new(),
                vec!["/bin/true".to_string()],
                None,
            )
            .await
            .unwrap();
        let low_pressure = crate::io_pressure::HostIoPressure::from_text(
            "some avg10=1 avg60=1 avg300=1 total=1\nfull avg10=1 avg60=1 avg300=1 total=2\n",
            25.0,
        );
        scheduler.process_queue_with_io_pressure(low_pressure).await;
        let lease_token = scheduler.ensure_job_lease(job_id).await.unwrap();
        let state = create_state(scheduler);
        let app: Router = scheduler_routes_with_tokens(
            state.clone(),
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{job_id}/defer"))
                    .header("authorization", "Bearer runner-secret")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "runner_id": runner_id.to_string(),
                            "lease_token": lease_token,
                            "reason": "host_resource_admission_busy"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.scheduler.is_assigned(job_id).await.is_none());
        assert_eq!(state.scheduler.queue_len().await, 1);
    }

    #[tokio::test]
    async fn test_runner_token_can_read_runner_route() {
        let app: Router = scheduler_routes_with_tokens(
            authenticated_test_state(),
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/jobs/pending")
                    .header("authorization", "Bearer runner-secret")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_runner_token_cannot_cancel_job() {
        let app: Router = scheduler_routes_with_tokens(
            authenticated_test_state(),
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{}/cancel", JobId::new()))
                    .header("authorization", "Bearer runner-secret")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// Registration credential contract (#357): the dedicated registration
    /// token registers, a wrong token is refused, the registration token
    /// never reaches job lifecycle routes, and with no credential configured
    /// the endpoint fails closed with 503.
    #[tokio::test]
    async fn test_registration_token_scoping() {
        let state = SchedulerServerState {
            scheduler: Arc::new(crate::Scheduler::new()),
            runner_auth_token: Some(Arc::from("runner-secret")),
            operator_auth_token: Some(Arc::from("operator-secret")),
            registration_auth_token: Some(Arc::from("registration-secret")),
            artifact_storage: None,
        };
        let app: Router = scheduler_routes_with_tokens(
            state,
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );

        let payload = |name: &str| {
            axum::body::Body::from(
                serde_json::json!({
                    "name": name,
                    "type": "docker",
                    "capacity": 1,
                    "capabilities": [gitforge_common::HOST_STORAGE_LEASE_CAPABILITY],
                })
                .to_string(),
            )
        };
        let register = |app: Router, token: Option<&str>, name: &str| {
            let mut builder = Request::builder()
                .method("POST")
                .uri("/runners")
                .header("content-type", "application/json");
            if let Some(token) = token {
                builder = builder.header("authorization", format!("Bearer {token}"));
            }
            app.oneshot(builder.body(payload(name)).unwrap())
        };

        let response = register(app.clone(), Some("registration-secret"), "reg-token-runner")
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = register(app.clone(), Some("runner-secret"), "runner-token-reg")
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = register(app.clone(), Some("wrong-secret"), "attacker")
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = register(app.clone(), None, "anonymous").await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // The registration token must not authorize the job lifecycle: it is
        // a bootstrap credential, not a runner credential.
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/jobs/pending")
                    .header("authorization", "Bearer registration-secret")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_registration_without_credentials_fails_closed() {
        let state = SchedulerServerState {
            scheduler: Arc::new(crate::Scheduler::new()),
            runner_auth_token: None,
            operator_auth_token: None,
            registration_auth_token: None,
            artifact_storage: None,
        };
        let app: Router = scheduler_routes_with_tokens(state, None, None);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/runners")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({"name": "orphan", "type": "docker"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn test_operator_token_can_cancel_job() {
        let state = authenticated_test_state();
        let job_id = JobId::new();
        state
            .scheduler
            .enqueue(
                job_id,
                gitforge_common::PipelineRunId::new(),
                gitforge_common::RepoId::new(),
            )
            .await
            .unwrap();
        let app: Router = scheduler_routes_with_tokens(
            state,
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{job_id}/cancel"))
                    .header("authorization", "Bearer operator-secret")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_operator_cancel_unknown_job_is_not_found() {
        let app: Router = scheduler_routes_with_tokens(
            authenticated_test_state(),
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{}/cancel", JobId::new()))
                    .header("authorization", "Bearer operator-secret")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_operator_submit_unknown_pipeline_run_is_not_found() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let state = SchedulerServerState {
            scheduler: Arc::new(crate::Scheduler::with_db(pool)),
            runner_auth_token: Some(Arc::from("runner-secret")),
            operator_auth_token: Some(Arc::from("operator-secret")),
            registration_auth_token: None,
            artifact_storage: None,
        };
        let app: Router = scheduler_routes_with_tokens(
            state,
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/jobs")
                    .header("authorization", "Bearer operator-secret")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "pipeline_run_id": PipelineRunId::new().to_string(),
                            "repo_id": RepoId::new().to_string(),
                            "commands": ["/bin/true"],
                            "idempotency_key": "unknown-run-test"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_missing_runner_credential_is_service_unavailable() {
        let app: Router = scheduler_routes_with_tokens(
            authenticated_test_state(),
            None,
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/jobs/pending")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// The bulk existence endpoint answers per id against the authoritative
    /// store: a durable job row reads `present`, an id the store has never
    /// heard of reads `absent`, and a malformed id reads `unknown`.
    ///
    /// The distinction matters because the store row is written at enqueue
    /// time, before dispatch: "no row" means "never was a job", which is
    /// the only thing that separates a warm-pool leftover from an
    /// abandoned job container.
    #[tokio::test]
    async fn test_job_existence_answers_present_absent_and_unknown() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (known, _other) = seed_restart_scenario(&pool, "job-existence").await;
        let absent = JobId::new();
        let app: Router = scheduler_routes_with_tokens(
            create_state(crate::Scheduler::with_db(pool)),
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/jobs/existence")
                    .header("authorization", "Bearer runner-secret")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "job_ids": [
                                known.to_string(),
                                absent.to_string(),
                                "not-a-uuid",
                            ],
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(status, StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let payload: JobExistenceResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            payload.states.get(&known.to_string()),
            Some(&JobRowState::Present),
            "a seeded job row must read present"
        );
        assert_eq!(
            payload.states.get(&absent.to_string()),
            Some(&JobRowState::Absent),
            "an id the store has never heard of must read absent"
        );
        assert_eq!(
            payload.states.get("not-a-uuid"),
            Some(&JobRowState::Unknown),
            "a malformed id must read unknown, never absent"
        );
    }

    /// A scheduler that owns no store cannot speak for jobs another process
    /// planned, so every id reads `unknown` — the answer that never
    /// authorises a removal.
    #[tokio::test]
    async fn test_job_existence_without_a_store_answers_unknown() {
        let job_id = JobId::new();
        let app: Router = scheduler_routes_with_tokens(
            create_state(crate::Scheduler::new()),
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/jobs/existence")
                    .header("authorization", "Bearer runner-secret")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "job_ids": [job_id.to_string()] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(status, StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let payload: JobExistenceResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            payload.states.get(&job_id.to_string()),
            Some(&JobRowState::Unknown),
            "a store-less scheduler must answer unknown, never absent"
        );
    }

    /// The endpoint sits in the runner's credential scope, because the
    /// runner is the only component that needs to ask. A wrong or absent
    /// credential is refused before the store is consulted.
    #[tokio::test]
    async fn test_job_existence_requires_the_runner_credential() {
        let app: Router = scheduler_routes_with_tokens(
            create_state(crate::Scheduler::new()),
            Some(Arc::from("runner-secret")),
            Some(Arc::from("operator-secret")),
        );
        let refused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/jobs/existence")
                    .header("authorization", "Bearer wrong-secret")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "job_ids": [JobId::new().to_string()] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

        let anonymous = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/jobs/existence")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "job_ids": [JobId::new().to_string()] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    }
}
