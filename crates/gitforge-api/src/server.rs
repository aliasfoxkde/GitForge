//! API server

use crate::auth::ApiAuth;
use crate::routes::{
    artifact_routes, ci_routes, cron_schedule_routes, public_runner_routes, repo_routes,
    review_routes, runner_routes, ssh_key_routes, user_routes, webhook_routes, RepoStorageRoot,
};
use axum::{
    extract::{DefaultBodyLimit, Extension},
    http::StatusCode,
    middleware,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use gitforge_db::Pool;
use gitforge_metrics::{Metrics, MetricsLayer};
use gitforge_scheduler::Scheduler;
use gitforge_storage::FileStorage;
use serde::Serialize;
use std::net::SocketAddr;
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};

use crate::rate_limit::{RateLimitConfig, RateLimitLayer, RateLimiter};

/// Resolve the bare-repository storage root from an explicit path or the
/// environment.
///
/// The environment is read exactly once, at the startup edge. The result
/// is a value that is threaded into the request path, so a request never
/// observes a root another thread changed mid-flight.
fn resolve_repo_storage_root(storage_path: Option<std::path::PathBuf>) -> RepoStorageRoot {
    if let Some(path) = storage_path {
        return RepoStorageRoot::new(path.to_string_lossy().into_owned());
    }
    let from_env = std::env::var("GIT_ROOT")
        .ok()
        .filter(|root| !root.trim().is_empty());
    RepoStorageRoot::new(from_env.unwrap_or_else(|| "target/gitforge-repos".to_string()))
}

/// API server
pub struct ApiServer {
    pub router: Router,
    pub port: u16,
    /// Handles to every mounted rate-limit bucket so `start` can run the
    /// entry eviction loop; without it the client map grows unbounded.
    rate_limiters: Vec<crate::rate_limit::RateLimiter>,
}

impl ApiServer {
    /// Create a new API server
    pub fn new(jwt_secret: &str, pool: Pool) -> Self {
        Self::with_storage(jwt_secret, pool, None)
    }

    /// Create a new API server with an explicit runner registration token.
    ///
    /// Production reads the token from `GITFORGE_RUNNER_REGISTRATION_TOKEN`
    /// (see `new`); tests inject a known value so the registration contract
    /// is exercised without touching the process environment.
    pub fn with_registration_token(
        jwt_secret: &str,
        pool: Pool,
        registration_token: Option<Arc<String>>,
    ) -> Self {
        Self::build(jwt_secret, pool, None, registration_token)
    }

    /// Create a new API server with an explicit bare-repository storage root.
    ///
    /// The root is where bare repositories are provisioned and where the
    /// git server reads them from, so it must be the same path the git
    /// server is configured with. When it is `None` the root is taken
    /// from `GIT_ROOT` in the environment, read once here.
    pub fn with_storage(
        jwt_secret: &str,
        pool: Pool,
        storage_path: Option<std::path::PathBuf>,
    ) -> Self {
        Self::build(
            jwt_secret,
            pool,
            storage_path,
            crate::routes::runners::registration_token_from_env(),
        )
    }

    fn build(
        jwt_secret: &str,
        pool: Pool,
        storage_path: Option<std::path::PathBuf>,
        registration_token: Option<Arc<String>>,
    ) -> Self {
        // The repository storage root is resolved once, here at the
        // startup edge, and handed to the routes as data. Reading
        // `GIT_ROOT` inside a request handler made every request depend
        // on process-global state that another thread could change
        // underneath it, and left the API with no way to be pointed at a
        // scratch root.
        let repo_storage_root = resolve_repo_storage_root(storage_path);
        let auth = ApiAuth::new(jwt_secret);
        let metrics = Metrics::new();
        gitforge_db::set_metrics(metrics.clone());
        let metrics_arc = Arc::new(metrics);

        // Configure CORS - restrictive by default
        // Use CORS_ALLOWED_ORIGINS env var to specify comma-separated allowed origins
        // e.g., CORS_ALLOWED_ORIGINS=https://app.example.com,https://dashboard.example.com
        // If not set, defaults to allowing only localhost for development
        let allowed_origins = std::env::var("CORS_ALLOWED_ORIGINS")
            .unwrap_or_else(|_| "http://localhost:3000,http://localhost:42780".to_string());

        let origins: Vec<&str> = allowed_origins.split(',').map(str::trim).collect();

        let cors = if origins.contains(&"*") {
            // Wildcard only allowed in development (not production)
            tracing::warn!("CORS wildcard '*' is insecure for production!");
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any)
        } else {
            let allow_list: Vec<axum::http::HeaderValue> =
                origins.iter().filter_map(|s| s.parse().ok()).collect();

            CorsLayer::new()
                .allow_origin(allow_list)
                .allow_methods(Any)
                .allow_headers(Any)
        };

        // Public routes (no auth required). Telemetry surfaces are added
        // only when the operator opted in; otherwise they ride behind the
        // auth middleware via the protected router (F5).
        let telemetry_public = crate::middleware::telemetry_is_public(
            std::env::var("GITFORGE_PUBLIC_TELEMETRY").ok().as_deref(),
        );
        let metrics_router = Router::new().route("/metrics", get(metrics_handler));
        let health = Router::new().route("/health", get(health_check));
        let swagger = Router::new()
            .route("/swagger-ui", get(crate::openapi::swagger_ui))
            .route("/api-docs/openapi.json", get(crate::openapi::openapi_spec));

        let mut public_routes = Router::new();
        public_routes = public_routes.merge(health);
        public_routes = public_routes.merge(swagger);
        if telemetry_public {
            let dashboard = crate::dashboard::dashboard_routes();
            public_routes = public_routes.merge(metrics_router.clone()).merge(dashboard);
        }
        // Runner registration is unauthenticated by design (the runner
        // proves itself with its registration token inside the handler), so
        // it is the other public write surface and gets its own rate-limit
        // bucket (F9). Probes and metrics stay unlimited — scraping them
        // must not fight a login flood for tokens.
        let runner_registration_limiter = RateLimiter::new(RateLimitConfig {
            requests_per_minute: 60,
            burst_size: 20,
        });
        let runner_registration = public_runner_routes(registration_token)
            .layer(RateLimitLayer::new(runner_registration_limiter.clone()))
            .layer(Extension(Arc::new(pool.clone())));
        public_routes = public_routes
            .nest("/api", runner_registration)
            .layer(Extension(Arc::new(pool.clone())));

        // Auth routes (public - no auth required for login). The login
        // endpoint is the brute-force surface, so it gets the tightest
        // bucket (F9); /auth/status rides along — it is a cheap pre-login
        // probe and one bucket keeps the middleware simple.
        let auth_rate_limiter = RateLimiter::new(RateLimitConfig {
            requests_per_minute: 30,
            burst_size: 10,
        });
        let auth_routes = Router::new()
            .route("/auth/login", post(crate::routes::login))
            .route("/auth/refresh", post(crate::routes::refresh))
            .route("/auth/logout", post(crate::routes::logout))
            .route("/auth/status", get(crate::routes::auth_status))
            .layer(RateLimitLayer::new(auth_rate_limiter.clone()))
            .layer(Extension(Arc::new(auth.clone())))
            .layer(Extension(Arc::new(pool.clone())));

        // Protected routes (auth required)
        let pool_arc = Arc::new(pool);
        let protected_routes = Router::new()
            .merge(repo_routes(repo_storage_root))
            .merge(ci_routes())
            .merge(runner_routes())
            .merge(user_routes())
            .merge(ssh_key_routes())
            .merge(artifact_routes())
            .merge(webhook_routes())
            .merge(review_routes())
            .merge(cron_schedule_routes());
        let protected_routes = protected_routes
            // Authenticate once at the protected-route boundary. Individual
            // handlers may still apply resource authorization, but token
            // parsing and validation must not depend on every handler
            // remembering to duplicate it.
            .layer(middleware::from_fn(crate::middleware::auth_middleware))
            .layer(Extension(Arc::new(auth.clone())))
            .layer(Extension(pool_arc.clone()));

        // Telemetry surfaces stay at top level either way; when the
        // operator has not opted into public access they are merged in
        // behind their own auth-middleware layer (F5). They cannot ride
        // the /api-nested protected router — nesting would move them to
        // /api/metrics and leave the canonical paths unrouted.
        let metrics_layer = MetricsLayer::new(metrics_arc.clone());
        let app = public_routes
            .layer(cors)
            .layer(metrics_layer)
            .layer(Extension(pool_arc.clone()))
            .layer(Extension(metrics_arc))
            .merge(auth_routes)
            .nest("/api", protected_routes);
        // Reject oversized request bodies at the router boundary. Every
        // route accepts small JSON (or form-ish payloads); nothing takes
        // binary uploads, so 1 MiB is a generous ceiling and keeps a
        // single client from exhausting memory.
        let app = app.layer(DefaultBodyLimit::max(1024 * 1024));

        let app = if telemetry_public {
            app
        } else {
            let dashboard = crate::dashboard::dashboard_routes();
            let telemetry = metrics_router
                .merge(dashboard)
                .layer(middleware::from_fn(crate::middleware::auth_middleware))
                .layer(Extension(Arc::new(auth.clone())))
                .layer(Extension(pool_arc));
            app.merge(telemetry)
        };

        Self {
            router: app,
            port: 42780,
            rate_limiters: vec![auth_rate_limiter, runner_registration_limiter],
        }
    }

    /// Add storage extension to the router
    pub fn with_storage_extension(self, storage: Arc<FileStorage>) -> Self {
        let app = self.router.layer(Extension(storage));
        Self {
            router: app,
            ..self
        }
    }

    /// Add scheduler extension for job queuing
    pub fn with_scheduler_extension(self, scheduler: Arc<Scheduler>) -> Self {
        let app = self.router.layer(Extension(scheduler));
        Self {
            router: app,
            ..self
        }
    }

    /// Add the cross-process CI trigger client used by authenticated webhooks.
    pub fn with_ci_trigger_client(self, client: Arc<crate::routes::CiTriggerClient>) -> Self {
        let app = self.router.layer(Extension(client));
        Self {
            router: app,
            ..self
        }
    }

    /// Set the port
    #[must_use]
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Get the router (for testing)
    pub fn into_router(self) -> Router {
        self.router
    }

    /// Start the server
    pub async fn start(self) -> anyhow::Result<()> {
        let addr = SocketAddr::from(([0, 0, 0, 0], self.port));
        tracing::info!("API server listening on {}", addr);
        tracing::info!("Swagger UI available at /swagger-ui");
        tracing::info!("OpenAPI spec at /api-docs/openapi.json");
        tracing::info!("Metrics available at /metrics");

        // The rate limiter buckets by real peer address (F9): serving with
        // connect info is what puts the peer into every request's
        // extensions. Without it, header-less clients would all share one
        // "unknown" bucket.
        let cleanup_limiters = self.rate_limiters.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                ticker.tick().await;
                for limiter in &cleanup_limiters {
                    limiter.cleanup().await;
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(
            listener,
            self.router
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await?;

        Ok(())
    }
}

/// Health check endpoint
async fn health_check(Extension(pool): Extension<Arc<Pool>>) -> impl IntoResponse {
    // A liveness probe reports whether the process is up; internal
    // connectivity details stay out of the response body so an anonymous
    // caller learns nothing about the instance beyond up/down.
    let healthy = pool.health_check().await.is_ok();
    if !healthy {
        tracing::warn!("database health check failed");
    }

    Json(HealthResponse {
        status: if healthy { "healthy" } else { "unhealthy" }.to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
    })
}

/// Health response
#[derive(serde::Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub timestamp: String,
}

/// Metrics endpoint handler
async fn metrics_handler(Extension(metrics): Extension<Arc<Metrics>>) -> impl IntoResponse {
    use prometheus::Encoder;
    let encoder = prometheus::TextEncoder::new();
    let metric_families = metrics.registry.gather();
    let mut buffer = Vec::new();
    if let Err(e) = encoder.encode(&metric_families, &mut buffer) {
        tracing::error!("Failed to encode metrics: {}", e);
    }
    String::from_utf8(buffer).unwrap_or_default()
}

/// Error response
#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
    pub message: String,
}

/// Helper to create an error response
pub fn error_response(status: StatusCode, error: &str, message: &str) -> impl IntoResponse {
    (
        status,
        Json(ErrorResponse {
            error: error.to_string(),
            message: message.to_string(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_server_creation() {
        let pool = Pool::memory().await.unwrap();
        let server = ApiServer::new("test-secret", pool);
        assert_eq!(server.port, 42780);
    }

    #[tokio::test]
    async fn test_health_check() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let response = health_check(Extension(Arc::new(pool)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_health_check_no_migration() {
        let pool = Pool::memory().await.unwrap();
        // Don't migrate - health check should still work
        let response = health_check(Extension(Arc::new(pool)))
            .await
            .into_response();
        // May return unhealthy but shouldn't panic
        assert!(
            response.status() == StatusCode::OK
                || response.status() == StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn test_error_response_returns_correct_status() {
        let response = error_response(StatusCode::NOT_FOUND, "not_found", "Resource not found");
        let resp = response.into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn test_error_response_serialization() {
        let response = ErrorResponse {
            error: "not_found".to_string(),
            message: "Item not found".to_string(),
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("not_found"));
        assert!(json.contains("Item not found"));
    }

    #[test]
    fn test_health_response_serialization() {
        let response = HealthResponse {
            status: "healthy".to_string(),
            timestamp: "2024-01-01T00:00:00Z".to_string(),
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("healthy"));
        assert!(!json.contains("connected"));
    }

    #[test]
    fn test_error_response_content() {
        let response = ErrorResponse {
            error: "bad_request".to_string(),
            message: "Invalid input".to_string(),
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("bad_request"));
        assert!(json.contains("Invalid input"));
    }

    #[tokio::test]
    async fn test_server_with_port() {
        let pool = Pool::memory().await.unwrap();
        let server = ApiServer::new("test-secret", pool).with_port(3000);
        assert_eq!(server.port, 3000);
    }

    #[tokio::test]
    async fn test_server_with_storage() {
        let pool = Pool::memory().await.unwrap();
        let server = ApiServer::with_storage(
            "test-secret",
            pool,
            Some(std::path::PathBuf::from("/tmp/storage")),
        );
        assert_eq!(server.port, 42780);
    }

    #[tokio::test]
    async fn test_server_into_router() {
        let pool = Pool::memory().await.unwrap();
        let server = ApiServer::new("test-secret", pool);
        let _router = server.into_router();
        // Router was created successfully
    }
}
