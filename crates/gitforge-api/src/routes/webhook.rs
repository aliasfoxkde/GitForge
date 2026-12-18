//! Webhook receiver routes for CI triggers
//!
//! Allows external services to trigger pipeline runs via webhooks.

use crate::middleware::AuthenticatedUser;
use crate::routes::ci::authorize_repo;
use axum::{
    extract::{Extension, Path},
    http::StatusCode,
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use gitforge_common::{JobId, PipelineId, RepoId};
use gitforge_db::{
    models::JobStatus,
    queries::{JobQueries, PipelineQueries, PipelineRunQueries},
    Pool,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

const CI_TRIGGER_URL: &str = "http://127.0.0.1:42781/pipelines/trigger";

/// Extra budget over the orchestrator's correlation window, covering its
/// request parsing, the response write, and loopback connect latency.
const CI_TRIGGER_TIMEOUT_MARGIN: Duration = Duration::from_secs(10);

/// Total request budget for the trigger endpoint: the orchestrator's
/// correlation window plus margin. Derived from the shared constant so the
/// two services cannot drift apart silently.
fn trigger_client_timeout() -> Duration {
    gitforge_common::CI_TRIGGER_CORRELATION_WINDOW + CI_TRIGGER_TIMEOUT_MARGIN
}

/// Event kinds a webhook delivery can carry.
///
/// The kind is derived from the payload's explicit fields (a `tag`, a
/// `pull_request`) or the optional `event` discriminator. It selects both
/// the CI trigger type the run should produce and the git ref the run is
/// attributed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookEventKind {
    Push,
    Tag,
    PullRequest,
    Manual,
}

impl WebhookEventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            WebhookEventKind::Push => "push",
            WebhookEventKind::Tag => "tag",
            WebhookEventKind::PullRequest => "pull_request",
            WebhookEventKind::Manual => "manual",
        }
    }

    /// The CI engine trigger type this webhook delivery should produce.
    pub fn trigger_type(&self) -> gitforge_ci::pipeline::TriggerType {
        match self {
            WebhookEventKind::Push => gitforge_ci::pipeline::TriggerType::Push,
            WebhookEventKind::Tag => gitforge_ci::pipeline::TriggerType::Tag,
            WebhookEventKind::PullRequest => gitforge_ci::pipeline::TriggerType::PullRequest,
            WebhookEventKind::Manual => gitforge_ci::pipeline::TriggerType::Manual,
        }
    }
}

/// Pull request details carried by a `pull_request` webhook delivery.
///
/// Every field is optional: providers disagree on payload shapes, and the
/// run only needs the head commit, which the payload's `commit_hash`
/// already carries.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WebhookPullRequestEvent {
    /// Provider action ("opened", "synchronize", "closed", ...).
    #[serde(default)]
    pub action: Option<String>,
    /// Head commit the pull request points at, when the provider sends it.
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Base ref the pull request targets.
    #[serde(default)]
    pub base_ref: Option<String>,
    /// Pull request number, when the provider sends it.
    #[serde(default)]
    pub number: Option<i64>,
}

/// Webhook payload for triggering a pipeline
#[derive(Debug, Deserialize, Serialize)]
pub struct WebhookTriggerPayload {
    /// Repository ID
    pub repo_id: String,
    /// Commit hash
    pub commit_hash: String,
    /// Branch name. Omitted for tag and workflow_dispatch deliveries, where
    /// the event's own ref identifies the run.
    #[serde(default)]
    pub branch: String,
    /// Previous commit hash when supplied by the webhook provider. A missing
    /// value is treated as an initial push by the CI bridge.
    #[serde(default)]
    pub old_commit_hash: Option<String>,
    /// Optional pipeline name (defaults to "default")
    pub pipeline_name: Option<String>,
    /// Tag name for `tag` webhook deliveries.
    #[serde(default)]
    pub tag: Option<String>,
    /// Pull request details for `pull_request` webhook deliveries.
    #[serde(default)]
    pub pull_request: Option<WebhookPullRequestEvent>,
    /// Explicit event discriminator ("push", "tag", "pull_request",
    /// "workflow_dispatch"). Field presence alone identifies tag and pull
    /// request deliveries; this exists for workflow_dispatch, which has no
    /// dedicated field, and to reject unknown event names.
    #[serde(default)]
    pub event: Option<String>,
}

/// Webhook trigger response
impl WebhookTriggerPayload {
    /// Validate the webhook payload. Returns an error string if the payload
    /// is malformed. Call this after deserialization.
    pub fn validate(&self) -> Result<(), String> {
        if self.commit_hash.is_empty() || self.commit_hash.len() > 256 {
            return Err("commit_hash: must be 1-256 characters".to_string());
        }
        if self.branch.len() > 256 {
            return Err("branch: must be 1-256 characters".to_string());
        }
        // Reject obviously invalid SHA-1/SHA-256 hex strings
        if self.commit_hash.len() != 40
            && self.commit_hash.len() != 64
            && !self.commit_hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err("commit_hash: must be valid hex (40 or 64 chars)".to_string());
        }
        if let Some(tag) = &self.tag {
            if tag.is_empty() {
                return Err("tag: must not be empty".to_string());
            }
            if tag.len() > 256 {
                return Err("tag: must be 1-256 characters".to_string());
            }
        }
        if let Some(pull_request) = &self.pull_request {
            if let Some(head_sha) = &pull_request.head_sha {
                if head_sha.len() > 256 || !head_sha.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err("pull_request.head_sha: must be valid hex".to_string());
                }
            }
        }
        Ok(())
    }

    /// Resolve the event this delivery carries. An explicit `event`
    /// discriminator that names an unknown event is rejected; a `tag` or
    /// `pull_request` event without its dedicated field is malformed.
    pub fn event_kind(&self) -> Result<WebhookEventKind, String> {
        if let Some(event) = self.event.as_deref() {
            match event {
                "push" => {}
                "tag" => {
                    if self.tag.is_none() {
                        return Err("event 'tag' requires a 'tag' field".to_string());
                    }
                }
                "pull_request" => {
                    if self.pull_request.is_none() {
                        return Err(
                            "event 'pull_request' requires a 'pull_request' field".to_string()
                        );
                    }
                }
                "workflow_dispatch" => return Ok(WebhookEventKind::Manual),
                other => {
                    return Err(format!("unknown webhook event '{other}'"));
                }
            }
        }
        if self.pull_request.is_some() {
            return Ok(WebhookEventKind::PullRequest);
        }
        if self.tag.is_some() {
            return Ok(WebhookEventKind::Tag);
        }
        Ok(WebhookEventKind::Push)
    }

    /// Git ref the run is attributed to for this event kind. Push and manual
    /// dispatch runs are attributed to the branch; tag runs to the full tag
    /// ref; pull request runs to the PR head ref when the provider sent a
    /// number.
    pub fn event_ref(&self, kind: WebhookEventKind) -> String {
        match kind {
            WebhookEventKind::Push | WebhookEventKind::Manual => self.branch.clone(),
            WebhookEventKind::Tag => match &self.tag {
                Some(tag) => format!("refs/tags/{tag}"),
                None => self.branch.clone(),
            },
            WebhookEventKind::PullRequest => {
                match self.pull_request.as_ref().and_then(|pr| pr.number) {
                    Some(number) => format!("refs/pull/{number}/head"),
                    None => self.branch.clone(),
                }
            }
        }
    }

    /// Human-readable description of the event for log lines and responses.
    pub fn event_description(&self, kind: WebhookEventKind) -> String {
        match kind {
            WebhookEventKind::Push => format!("branch '{}'", self.branch),
            WebhookEventKind::Tag => {
                format!("tag '{}'", self.tag.as_deref().unwrap_or("<unknown>"))
            }
            WebhookEventKind::PullRequest => {
                match self.pull_request.as_ref().and_then(|pr| pr.number) {
                    Some(number) => format!("pull request #{number}"),
                    None => "pull request".to_string(),
                }
            }
            WebhookEventKind::Manual => {
                format!("workflow_dispatch on branch '{}'", self.branch)
            }
        }
    }
}

#[derive(Debug, Serialize)]
pub struct WebhookTriggerResponse {
    pub success: bool,
    pub message: String,
    pub pipeline_id: Option<String>,
}

#[derive(Debug)]
enum WebhookJobPlanError {
    InvalidStoredDefinition(serde_json::Error),
    MissingEntryJob,
    InvalidTimeout { job: String, error: String },
}

#[derive(Debug)]
struct WebhookJobPlan {
    name: String,
    image: String,
    commands: Vec<String>,
    working_dir: Option<String>,
    timeout_secs: u64,
    runs_on: Vec<String>,
}

/// Validate the stored pipeline definition and derive the durable entry-job
/// plan. This function is deliberately pure: persistence, CI delegation, and
/// response mapping remain at the route boundary.
fn derive_webhook_job_plan(
    config: &serde_json::Value,
) -> Result<WebhookJobPlan, WebhookJobPlanError> {
    let definition: gitforge_ci::PipelineDefinition = serde_json::from_value(config.clone())
        .map_err(WebhookJobPlanError::InvalidStoredDefinition)?;
    let job_definition = definition
        .jobs
        .iter()
        .find(|job| job.needs.is_empty())
        .ok_or(WebhookJobPlanError::MissingEntryJob)?;
    let timeout_secs =
        job_definition
            .timeout_secs()
            .map_err(|error| WebhookJobPlanError::InvalidTimeout {
                job: job_definition.name.clone(),
                error: error.to_string(),
            })?;

    Ok(WebhookJobPlan {
        name: job_definition.name.clone(),
        image: job_definition.image.clone(),
        commands: job_definition
            .steps
            .iter()
            .map(|step| step.run.clone())
            .collect(),
        working_dir: job_definition
            .steps
            .iter()
            .find_map(|step| step.working_directory.clone()),
        timeout_secs,
        runs_on: job_definition.runs_on.clone(),
    })
}

/// HTTP client for the separately deployed CI orchestrator. The API gateway
/// must hand webhook execution to CI so CI can create the run-owned checkout,
/// register the pipeline engine, and progress the dependency DAG.
#[derive(Clone)]
pub struct CiTriggerClient {
    token: String,
    client: reqwest::Client,
}

impl CiTriggerClient {
    pub fn new(url: impl Into<String>, token: impl Into<String>) -> Result<Self, String> {
        let url = reqwest::Url::parse(&url.into())
            .map_err(|error| format!("invalid CI trigger URL: {error}"))?;
        if url.as_str().trim_end_matches('/') != CI_TRIGGER_URL {
            return Err(
                "CI trigger URL must be the fixed loopback endpoint http://127.0.0.1:42781/pipelines/trigger"
                    .to_string(),
            );
        }

        Ok(Self {
            token: token.into(),
            client: reqwest::Client::builder()
                // Must outlast the orchestrator's run-creation correlation
                // window: the trigger handler is synchronous end-to-end and
                // answers `queued` (no run id) when that window elapses
                // under write contention. A budget at or below the window
                // made this client die first, manufacturing a 502 for
                // triggers that actually succeeded (observed live
                // 2026-09-29 under a dispatch-storm backlog).
                .timeout(trigger_client_timeout())
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|error| format!("failed to build CI trigger client: {error}"))?,
        })
    }

    /// The total request budget this client grants the orchestrator. Exposed
    /// so tests can pin the derived-timeout contract.
    pub fn request_timeout(&self) -> Duration {
        trigger_client_timeout()
    }

    pub(crate) async fn trigger(
        &self,
        repo_id: RepoId,
        branch: &str,
        old_commit_hash: Option<&str>,
        commit_hash: &str,
        pipeline_id: Option<PipelineId>,
    ) -> Result<Option<String>, String> {
        let old_hash = old_commit_hash
            .filter(|hash| !hash.is_empty() && !gitforge_common::is_zero_hash(hash))
            // git's fixed ref-deletion sentinel: all-zero SHA-1 length.
            .map_or_else(|| "0".repeat(40), str::to_string);
        let response = self
            .client
            // The configured value is validated at startup, but never reaches
            // this request sink; the deployed CI endpoint is fixed.
            .post(CI_TRIGGER_URL)
            .header("x-gitforge-trigger-token", &self.token)
            .json(&serde_json::json!({
                "repo_id": repo_id.to_string(),
                "ref_name": branch,
                "old_hash": old_hash,
                "new_hash": commit_hash,
                "working_dir": null,
                // Without the id the consumer falls back to the repo's
                // cache/persisted/default definition: two pipelines on one
                // commit could not both run, and an API-uploaded config was
                // bypassed when the revision had no committed file
                // (G1/G2, docs/planning/PRODUCTION_VALIDATION_20261102.md).
                "pipeline_id": pipeline_id.map(|id| id.to_string()),
            }))
            .send()
            .await
            .map_err(|error| format!("CI trigger request failed: {error}"))?;
        let status = response.status();
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|error| format!("CI trigger returned invalid JSON: {error}"))?;
        if !status.is_success() {
            return Err(format!("CI trigger returned HTTP {status}: {body}"));
        }
        Ok(body
            .get("pipeline_run_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string))
    }
}

/// Webhook routes
pub fn webhook_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new().route("/webhook/trigger/{pipeline_id}", post(trigger_pipeline))
}

/// Trigger a pipeline via webhook
async fn trigger_pipeline(
    Extension(pool): Extension<Arc<Pool>>,
    ci_trigger: Option<Extension<Arc<CiTriggerClient>>>,
    user: AuthenticatedUser,
    Path(pipeline_id): Path<String>,
    Json(payload): Json<WebhookTriggerPayload>,
) -> impl IntoResponse {
    // Validate webhook payload before processing
    if let Err(e) = payload.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(WebhookTriggerResponse {
                success: false,
                message: format!("Invalid payload: {e}"),
                pipeline_id: None,
            }),
        )
            .into_response();
    }
    // Resolve the event kind and the git ref the run is attributed to.
    // Tag deliveries run against `refs/tags/<tag>`; push and manual
    // dispatch run against the branch. This is the minimal correct
    // change: the downstream CI trigger treats a ref push the same way
    // branch pushes do, so the webhook becomes a tag ref in the sense
    // that the ref becomes a tag ref.
    let event_kind = match payload.event_kind() {
        Ok(kind) => kind,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(WebhookTriggerResponse {
                    success: false,
                    message: format!("Invalid event: {e}"),
                    pipeline_id: None,
                }),
            )
                .into_response();
        }
    };
    let event_ref = payload.event_ref(event_kind);
    tracing::info!(
        "Webhook trigger for pipeline {} from repo {}",
        pipeline_id,
        payload.repo_id
    );

    // Parse pipeline ID
    let pipeline_uuid = match uuid::Uuid::parse_str(&pipeline_id) {
        Ok(uuid) => PipelineId::from(uuid),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(WebhookTriggerResponse {
                    success: false,
                    message: "Invalid pipeline ID format".to_string(),
                    pipeline_id: None,
                }),
            )
                .into_response();
        }
    };

    // Verify pipeline exists
    match PipelineQueries::get(&pool, pipeline_uuid).await {
        Ok(Some(pipeline)) => {
            let repo_id = match uuid::Uuid::parse_str(&payload.repo_id) {
                Ok(uuid) if RepoId::from(uuid) == pipeline.repo_id => RepoId::from(uuid),
                _ => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(WebhookTriggerResponse {
                            success: false,
                            message: "Webhook repository does not match pipeline".to_string(),
                            pipeline_id: None,
                        }),
                    )
                        .into_response();
                }
            };

            // The caller must own the pipeline's repository. Without this,
            // any authenticated instance user could enumerate pipeline UUIDs
            // and trigger CI runs (arbitrary command execution on the runner)
            // against repositories they do not own.
            if let Err(status) = authorize_repo(&pool, &user.claims, pipeline.repo_id).await {
                // Collapse "forbidden" into "not found" so a non-owner cannot
                // probe for the existence of another tenant's pipeline.
                let status = if status == StatusCode::FORBIDDEN {
                    StatusCode::NOT_FOUND
                } else {
                    status
                };
                return (
                    status,
                    Json(WebhookTriggerResponse {
                        success: false,
                        message: "Pipeline not found".to_string(),
                        pipeline_id: None,
                    }),
                )
                    .into_response();
            }

            if let Some(Extension(client)) = ci_trigger {
                match client
                    .trigger(
                        repo_id,
                        &event_ref,
                        payload.old_commit_hash.as_deref(),
                        &payload.commit_hash,
                        None,
                    )
                    .await
                {
                    Ok(run_id) => {
                        return (
                            StatusCode::ACCEPTED,
                            Json(WebhookTriggerResponse {
                                success: true,
                                message: format!(
                                    "Pipeline delegated to CI for ref '{}'{}",
                                    event_ref,
                                    run_id
                                        .as_deref()
                                        .map_or_default(|id| format!(" (run {id})"))
                                ),
                                pipeline_id: Some(pipeline_id),
                            }),
                        )
                            .into_response();
                    }
                    Err(error) => {
                        tracing::error!(%error, %pipeline_id, "failed to delegate webhook to CI");
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(WebhookTriggerResponse {
                                success: false,
                                message: "CI trigger unavailable".to_string(),
                                pipeline_id: None,
                            }),
                        )
                            .into_response();
                    }
                }
            }

            let job_plan = match derive_webhook_job_plan(&pipeline.config) {
                Ok(plan) => plan,
                Err(WebhookJobPlanError::InvalidStoredDefinition(error)) => {
                    tracing::error!(%error, %pipeline_id, "stored pipeline definition is invalid");
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(WebhookTriggerResponse {
                            success: false,
                            message: "Stored pipeline definition is invalid".to_string(),
                            pipeline_id: None,
                        }),
                    )
                        .into_response();
                }
                Err(WebhookJobPlanError::MissingEntryJob) => {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(WebhookTriggerResponse {
                            success: false,
                            message: "Pipeline has no runnable entry job".to_string(),
                            pipeline_id: None,
                        }),
                    )
                        .into_response();
                }
                Err(WebhookJobPlanError::InvalidTimeout { job, error }) => {
                    tracing::error!(%error, %job, "pipeline job timeout is invalid");
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(WebhookTriggerResponse {
                            success: false,
                            message: format!("Invalid timeout for job '{job}': {error}"),
                            pipeline_id: None,
                        }),
                    )
                        .into_response();
                }
            };
            let commands = job_plan.commands.clone();
            let working_dir = job_plan.working_dir.clone();

            // Persist the run before queueing so scheduler job foreign keys
            // and recovery have a durable parent record.
            let mut run = gitforge_db::models::PipelineRun::new(
                pipeline.id,
                repo_id,
                "webhook".to_string(),
                payload.commit_hash.clone(),
            );
            let run_id = run.id;
            run.ref_name = Some(event_ref.clone());
            if let Err(error) = PipelineRunQueries::create(&pool, &run).await {
                tracing::error!(%error, %pipeline_id, "failed to persist webhook pipeline run");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(WebhookTriggerResponse {
                        success: false,
                        message: "Failed to persist pipeline run".to_string(),
                        pipeline_id: None,
                    }),
                )
                    .into_response();
            }

            // Pipeline exists - persist its first runnable job using the
            // durable queue contract. The API and CI scheduler are separate
            // processes in production, so relying on an optional in-memory
            // Scheduler extension loses work (the run remains pending forever).
            // The scheduler reloads queued jobs from the shared database on
            // its next bounded tick.
            tracing::info!(
                "Triggering pipeline {} for repo {} at commit {}",
                pipeline_id,
                payload.repo_id,
                payload.commit_hash
            );

            let job_id = JobId::new();
            let idempotency_key = format!("webhook:{pipeline_id}:{}", payload.commit_hash);
            let fingerprint = serde_json::json!({
                "name": job_plan.name,
                "commands": commands,
                "working_dir": working_dir,
                "image": job_plan.image,
                "timeout_secs": job_plan.timeout_secs,
            })
            .to_string();
            let scope = format!("webhook:{pipeline_id}");

            match JobQueries::get_idempotency(&pool, &scope, &idempotency_key).await {
                Ok(Some((existing_job_id, stored_fingerprint))) => {
                    if stored_fingerprint != fingerprint {
                        let _ = PipelineRunQueries::update_status_with_error(
                            &pool,
                            run_id,
                            "failed",
                            Some("webhook idempotency key reused with a different job"),
                        )
                        .await;
                        return (
                            StatusCode::CONFLICT,
                            Json(WebhookTriggerResponse {
                                success: false,
                                message: "Webhook idempotency key was reused with a different job"
                                    .to_string(),
                                pipeline_id: None,
                            }),
                        )
                            .into_response();
                    }
                    let _ = PipelineRunQueries::update_status(&pool, run_id, "cancelled").await;
                    tracing::info!(%existing_job_id, %pipeline_id, "Webhook delivery already queued");
                }
                Ok(None) => {
                    match JobQueries::reserve_idempotency(
                        &pool,
                        &scope,
                        &idempotency_key,
                        &fingerprint,
                        job_id,
                    )
                    .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            // Another concurrent webhook delivery won the
                            // INSERT OR IGNORE reservation between our first
                            // lookup and this reservation attempt. Never
                            // enqueue the newly-created job: one idempotency
                            // key must map to one executable job.
                            match JobQueries::get_idempotency(&pool, &scope, &idempotency_key).await
                            {
                                Ok(Some((existing_job_id, stored_fingerprint)))
                                    if stored_fingerprint == fingerprint =>
                                {
                                    let _ = PipelineRunQueries::update_status(
                                        &pool,
                                        run_id,
                                        "cancelled",
                                    )
                                    .await;
                                    tracing::info!(
                                        %existing_job_id,
                                        %pipeline_id,
                                        "Webhook delivery won an idempotency race"
                                    );
                                    return (
                                        StatusCode::OK,
                                        Json(WebhookTriggerResponse {
                                            success: true,
                                            message: format!(
                                                "Pipeline already queued for ref '{}'",
                                                event_ref
                                            ),
                                            pipeline_id: Some(pipeline_id),
                                        }),
                                    )
                                        .into_response();
                                }
                                Ok(Some(_)) => {
                                    let _ = PipelineRunQueries::update_status(
                                        &pool,
                                        run_id,
                                        "cancelled",
                                    )
                                    .await;
                                    return (
                                        StatusCode::CONFLICT,
                                        Json(WebhookTriggerResponse {
                                            success: false,
                                            message: "Webhook idempotency key was reused with a different job"
                                                .to_string(),
                                            pipeline_id: None,
                                        }),
                                    )
                                        .into_response();
                                }
                                Ok(None) | Err(_) => {
                                    let _ = PipelineRunQueries::update_status_with_error(
                                        &pool,
                                        run_id,
                                        "failed",
                                        Some("webhook idempotency reservation race could not be reconciled"),
                                    )
                                    .await;
                                    return (
                                        StatusCode::CONFLICT,
                                        Json(WebhookTriggerResponse {
                                            success: false,
                                            message: "Webhook idempotency reservation race could not be reconciled"
                                                .to_string(),
                                            pipeline_id: None,
                                        }),
                                    )
                                        .into_response();
                                }
                            }
                        }
                        Err(error) => {
                            let _ = PipelineRunQueries::update_status_with_error(
                                &pool,
                                run_id,
                                "failed",
                                Some("failed to reserve webhook job idempotency key"),
                            )
                            .await;
                            tracing::error!(%error, %pipeline_id, "failed to reserve webhook job idempotency key");
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(WebhookTriggerResponse {
                                    success: false,
                                    message: "Failed to queue pipeline job".to_string(),
                                    pipeline_id: None,
                                }),
                            )
                                .into_response();
                        }
                    }
                    let mut job = gitforge_db::models::Job::new(run_id, job_plan.name.clone());
                    job.id = job_id;
                    job.commands = commands.clone();
                    job.image = job_plan.image.clone();
                    job.working_dir = working_dir.clone();
                    job.timeout_secs = job_plan.timeout_secs;
                    job.runs_on = job_plan.runs_on.clone();
                    job.status = JobStatus::Queued.as_str().to_string();
                    if let Err(error) = JobQueries::create(&pool, &job).await {
                        let _ =
                            JobQueries::delete_idempotency(&pool, &scope, &idempotency_key).await;
                        let _ = PipelineRunQueries::update_status_with_error(
                            &pool,
                            run_id,
                            "failed",
                            Some("failed to persist webhook job"),
                        )
                        .await;
                        tracing::error!(%error, %pipeline_id, "failed to persist webhook job");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(WebhookTriggerResponse {
                                success: false,
                                message: "Failed to queue pipeline job".to_string(),
                                pipeline_id: None,
                            }),
                        )
                            .into_response();
                    }
                    tracing::info!(%job_id, %pipeline_id, "Persisted webhook job in durable queue");
                }
                Err(error) => {
                    let _ = PipelineRunQueries::update_status_with_error(
                        &pool,
                        run_id,
                        "failed",
                        Some("failed to inspect webhook idempotency key"),
                    )
                    .await;
                    tracing::error!(%error, %pipeline_id, "failed to inspect webhook idempotency key");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(WebhookTriggerResponse {
                            success: false,
                            message: "Failed to queue pipeline job".to_string(),
                            pipeline_id: None,
                        }),
                    )
                        .into_response();
                }
            }

            (
                StatusCode::OK,
                Json(WebhookTriggerResponse {
                    success: true,
                    message: format!("Pipeline triggered for ref '{}'", event_ref),
                    pipeline_id: Some(pipeline_id),
                }),
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(WebhookTriggerResponse {
                success: false,
                message: "Pipeline not found".to_string(),
                pipeline_id: None,
            }),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("Failed to get pipeline: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(WebhookTriggerResponse {
                    success: false,
                    message: "Database error".to_string(),
                    pipeline_id: None,
                }),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod ci_trigger_client_tests {
    use super::CiTriggerClient;

    #[test]
    fn accepts_http_ci_trigger_url_without_credentials() {
        assert!(CiTriggerClient::new("http://127.0.0.1:42781/pipelines/trigger", "token").is_ok());
    }

    #[test]
    fn rejects_invalid_ci_trigger_url() {
        assert!(CiTriggerClient::new("not a URL", "token").is_err());
    }

    #[test]
    fn rejects_unsupported_ci_trigger_scheme() {
        assert!(CiTriggerClient::new("ftp://127.0.0.1/trigger", "token").is_err());
    }

    #[test]
    fn rejects_non_loopback_ci_trigger_host() {
        assert!(
            CiTriggerClient::new("http://ci.internal:42781/pipelines/trigger", "token").is_err()
        );
    }

    #[test]
    fn rejects_wrong_ci_trigger_port_or_path() {
        assert!(CiTriggerClient::new("http://127.0.0.1:42780/pipelines/trigger", "token").is_err());
        assert!(CiTriggerClient::new("http://127.0.0.1:42781/other", "token").is_err());
    }

    #[test]
    fn rejects_ci_trigger_credentials() {
        assert!(CiTriggerClient::new("http://user:password@127.0.0.1/trigger", "token").is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_webhook_trigger_payload_deserialization() {
        let json = r#"{
            "repo_id": "550e8400-e29b-41d4-a716-446655440000",
            "commit_hash": "abc123def456",
            "branch": "main"
        }"#;
        let payload: WebhookTriggerPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.commit_hash, "abc123def456");
        assert_eq!(payload.branch, "main");
    }

    #[test]
    fn test_webhook_trigger_payload_with_pipeline_name() {
        let json = r#"{
            "repo_id": "550e8400-e29b-41d4-a716-446655440000",
            "commit_hash": "abc123",
            "branch": "develop",
            "pipeline_name": "ci-pipeline"
        }"#;
        let payload: WebhookTriggerPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.pipeline_name, Some("ci-pipeline".to_string()));
    }

    #[test]
    fn test_webhook_trigger_response_serialization() {
        let response = WebhookTriggerResponse {
            success: true,
            message: "Pipeline triggered".to_string(),
            pipeline_id: Some("pipeline-123".to_string()),
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("success"));
        assert!(json.contains("pipeline-123"));
    }

    #[test]
    fn test_webhook_trigger_response_failure() {
        let response = WebhookTriggerResponse {
            success: false,
            message: "Pipeline not found".to_string(),
            pipeline_id: None,
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("false"));
        assert!(json.contains("pipeline_id")); // field is present but null
    }

    #[test]
    fn test_webhook_trigger_payload_empty_branch() {
        let json = r#"{
            "repo_id": "550e8400-e29b-41d4-a716-446655440000",
            "commit_hash": "abc123",
            "branch": ""
        }"#;
        let payload: WebhookTriggerPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.branch, "");
    }
}

#[cfg(test)]
mod webhook_job_plan_tests {
    use super::*;

    /// A minimal valid definition document with `jobs` substituted in.
    fn definition_json(jobs: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "name": "ci",
            "version": "1.0",
            "trigger_on": ["push"],
            "environment": {},
            "jobs": jobs
        })
    }

    #[test]
    fn derives_the_entry_job_from_a_valid_definition() {
        let plan = derive_webhook_job_plan(&definition_json(serde_json::json!([
            {
                "name": "build",
                "image": "dsc-ci-rust:7",
                "steps": [
                    {"name": "compile", "run": "cargo build", "working_directory": "crates/api"}
                ]
            },
            {
                "name": "test",
                "image": "dsc-ci-rust:7",
                "needs": ["build"],
                "steps": [{"name": "t", "run": "cargo test"}]
            }
        ])))
        .unwrap();
        assert_eq!(plan.name, "build");
        assert_eq!(plan.image, "dsc-ci-rust:7");
        assert_eq!(plan.commands, vec!["cargo build".to_string()]);
        assert_eq!(plan.working_dir.as_deref(), Some("crates/api"));
    }

    #[test]
    fn entry_job_selection_ignores_dependent_jobs() {
        let plan = derive_webhook_job_plan(&definition_json(serde_json::json!([
            {
                "name": "deploy",
                "image": "img",
                "needs": ["build"],
                "steps": [{"name": "s", "run": "deploy.sh"}]
            },
            {
                "name": "build",
                "image": "img",
                "steps": [{"name": "s", "run": "make"}]
            }
        ])))
        .unwrap();
        assert_eq!(plan.name, "build");
        assert_eq!(plan.commands, vec!["make".to_string()]);
    }

    #[test]
    fn collects_commands_across_all_entry_job_steps() {
        let plan = derive_webhook_job_plan(&definition_json(serde_json::json!([
            {
                "name": "build",
                "image": "img",
                "steps": [
                    {"name": "one", "run": "first"},
                    {"name": "two", "run": "second", "working_directory": "sub/dir"}
                ]
            }
        ])))
        .unwrap();
        assert_eq!(
            plan.commands,
            vec!["first".to_string(), "second".to_string()]
        );
        // The first declared working directory wins.
        assert_eq!(plan.working_dir.as_deref(), Some("sub/dir"));
    }

    #[test]
    fn rejects_definitions_without_an_entry_job() {
        let error = derive_webhook_job_plan(&definition_json(serde_json::json!([
            {
                "name": "deploy",
                "image": "img",
                "needs": ["build"],
                "steps": [{"name": "s", "run": "deploy.sh"}]
            }
        ])))
        .unwrap_err();
        assert!(matches!(error, WebhookJobPlanError::MissingEntryJob));
    }

    #[test]
    fn rejects_unparseable_stored_definitions() {
        let error =
            derive_webhook_job_plan(&serde_json::json!({"jobs": "not-a-list"})).unwrap_err();
        assert!(matches!(
            error,
            WebhookJobPlanError::InvalidStoredDefinition(_)
        ));
    }

    #[test]
    fn rejects_entry_jobs_with_invalid_timeouts() {
        let error = derive_webhook_job_plan(&definition_json(serde_json::json!([
            {
                "name": "build",
                "image": "img",
                "timeout": "12 parsecs",
                "steps": [{"name": "s", "run": "make"}]
            }
        ])))
        .unwrap_err();
        match error {
            WebhookJobPlanError::InvalidTimeout { job, .. } => assert_eq!(job, "build"),
            other => panic!("expected InvalidTimeout, got {other:?}"),
        }
    }

    #[test]
    fn defaults_timeout_when_the_entry_job_declares_none() {
        let plan = derive_webhook_job_plan(&definition_json(serde_json::json!([
            {
                "name": "build",
                "image": "img",
                "steps": [{"name": "s", "run": "make"}]
            }
        ])))
        .unwrap();
        assert_eq!(
            plan.timeout_secs,
            gitforge_ci::pipeline::DEFAULT_TIMEOUT_SECS
        );
    }

    #[test]
    fn parses_declared_timeouts() {
        let plan = derive_webhook_job_plan(&definition_json(serde_json::json!([
            {
                "name": "build",
                "image": "img",
                "timeout": "45m",
                "steps": [{"name": "s", "run": "make"}]
            }
        ])))
        .unwrap();
        assert_eq!(plan.timeout_secs, 2700);
    }
}
