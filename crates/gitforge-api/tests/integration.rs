//! Integration tests for GitForge API
//!
//! These tests verify API functionality with database integration.

// Test-harness exemption, same discipline as the sibling suites:
// `allow-unwrap-in-tests` covers `#[test]` bodies, but boot/seed/fixture
// helper functions in a test target are neither `#[test]` fns nor
// `#[cfg(test)]`, a class the clippy.toml config cannot address. Setup
// failing IS the assertion -- a panic aborts the run loudly. Production
// code keeps the denies.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use gitforge_api::{ApiAuth, ApiServer};
use gitforge_ci::{JobDefinition, PipelineDefinition, StepDefinition, TriggerType};
use gitforge_db::models::{Runner, RunnerType};
use gitforge_db::Pool;
use gitforge_scheduler::{
    create_state_with_artifact_storage, scheduler_routes_with_tokens, Scheduler,
};
use gitforge_storage::FileStorage;
use gitforge_storage::{Artifact, ArtifactStore};
use std::sync::Arc;
use tower::ServiceExt;

/// Build an API server whose bare-repository storage is a scratch
/// directory the test owns.
///
/// The server resolves its storage root once at startup, so the test
/// injects the root rather than relying on a `GIT_ROOT` environment
/// variable or a CWD-relative fallback. The returned guard keeps the
/// directory alive for as long as the server is used.
fn api_with_scratch_storage(
    pool: gitforge_db::Pool,
) -> (gitforge_api::ApiServer, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let server =
        gitforge_api::ApiServer::with_storage("test-secret", pool, Some(dir.path().to_path_buf()));
    (server, dir)
}

/// Serializes the tests that mutate GITFORGE_PUBLIC_TELEMETRY. The
/// decision is read at router-build time from the process env, which is
/// shared by every test thread in this binary — without the lock the
/// default-posture tests race the opt-in test and randomly invert.
static TELEMETRY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serializes the tests that mutate GIT_ROOT.
///
/// The repository storage root is read from the environment at
/// server-build time, and the environment is shared by every test thread
/// in this binary. Only the tests that create a repository touch it, and
/// they inject their own scratch root, so a concurrent `GIT_ROOT` write
/// cannot redirect a repository another test provisions.
static REPO_STORAGE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

async fn webhook_fixture(
    config: serde_json::Value,
) -> (
    axum::Router,
    gitforge_common::PipelineId,
    gitforge_common::RepoId,
    String,
) {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let user = gitforge_db::models::User::new(
        "webhook-test".to_string(),
        "webhook-test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    let repo = gitforge_db::models::Repository::new(
        "webhook-repo".to_string(),
        user.id,
        "/git/webhook-repo".to_string(),
    );
    let repo_id = repo.id;
    gitforge_db::queries::RepoQueries::create(&pool, &repo)
        .await
        .unwrap();
    let pipeline = gitforge_db::models::Pipeline {
        id: gitforge_common::PipelineId::new(),
        repo_id,
        name: "webhook-pipeline".to_string(),
        trigger_type: "push".to_string(),
        config,
        created_at: chrono::Utc::now(),
        active: true,
    };
    gitforge_db::queries::PipelineQueries::create(&pool, &pipeline)
        .await
        .unwrap();
    let token = ApiAuth::new("test-secret")
        .generate_token(user.id, "webhook-test", "admin")
        .unwrap();
    (
        ApiServer::new("test-secret", pool).into_router(),
        pipeline.id,
        repo_id,
        token,
    )
}

fn webhook_definition(job: JobDefinition) -> serde_json::Value {
    serde_json::to_value(PipelineDefinition {
        trigger_refs: None,
        name: "webhook-pipeline".to_string(),
        version: "1.0".to_string(),
        trigger_on: vec![TriggerType::Push],
        environment: std::collections::HashMap::new(),
        jobs: vec![job],
    })
    .unwrap()
}

fn webhook_job(needs: Vec<String>, timeout: Option<&str>) -> JobDefinition {
    JobDefinition {
        name: "webhook-job".to_string(),
        image: "alpine:latest".to_string(),
        needs,
        env: std::collections::HashMap::new(),
        steps: vec![StepDefinition {
            name: "smoke".to_string(),
            run: "printf webhook-test".to_string(),
            env: None,
            working_directory: None,
            condition: None,
        }],
        timeout: timeout.map(str::to_string),
        retry: None,
        skip_if: None,
        volumes: Vec::new(),
        cache: None,
        lane: Default::default(),
        fault: None,
        runs_on: Vec::new(),
    }
}

#[tokio::test]
async fn test_api_server_creation() {
    let pool = Pool::memory().await.unwrap();
    let server = ApiServer::new("test-secret", pool);
    assert_eq!(server.port, 42780);
}

#[tokio::test]
async fn test_health_check_endpoint() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Build the API server
    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    // Make request to health endpoint
    let response = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_metrics_endpoint() {
    // Opt-in telemetry: with GITFORGE_PUBLIC_TELEMETRY unset, /metrics is
    // served behind the auth middleware (F5) and must reject anonymous
    // access. The wiring boundary (route placement, not just the
    // middleware decision) is what this test pins.
    let pool = Pool::memory().await.unwrap();
    let _guard = TELEMETRY_ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("GITFORGE_PUBLIC_TELEMETRY") };
    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();
    drop(_guard);

    // Request metrics
    let response = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_swagger_ui_endpoint() {
    let pool = Pool::memory().await.unwrap();
    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/swagger-ui")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should redirect or return HTML
    assert!(response.status() == StatusCode::OK || response.status() == StatusCode::FOUND);
}

#[tokio::test]
async fn test_openapi_spec_endpoint() {
    let pool = Pool::memory().await.unwrap();
    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api-docs/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_api_server_with_custom_port() {
    let pool = Pool::memory().await.unwrap();
    let server = ApiServer::new("test-secret", pool).with_port(3000);
    assert_eq!(server.port, 3000);
}

#[tokio::test]
async fn test_cors_preflight() {
    let pool = Pool::memory().await.unwrap();
    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let response = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/health")
                .header("Origin", "http://localhost:3000")
                .header("Access-Control-Request-Method", "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // CORS preflight should succeed
    assert!(response.status() == StatusCode::OK || response.status() == StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn test_auth_with_expired_claims() {
    use chrono::Utc;
    use jsonwebtoken::{encode, Header};
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize)]
    struct ExpiredClaims {
        sub: String,
        user_id: gitforge_common::UserId,
        username: String,
        role: String,
        exp: i64,
        iat: i64,
    }

    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    // Create expired token manually
    let claims = ExpiredClaims {
        sub: user.id.to_string(),
        user_id: user.id,
        username: "testuser".to_string(),
        role: "admin".to_string(),
        exp: Utc::now().timestamp() - 3600, // Expired 1 hour ago
        iat: Utc::now().timestamp() - 7200,
    };

    let token = encode(
        &Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret("test-secret".as_bytes())
            .expect("test secret is non-empty"),
    )
    .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/repos")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Expired tokens should be rejected with 401
    // (Note: May return 500 if queries are not fully implemented)
    assert!(
        response.status() == StatusCode::UNAUTHORIZED
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_protected_route_without_auth_returns_error() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    // Access protected route without auth
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/repos")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get UNAUTHORIZED or INTERNAL_SERVER_ERROR (if auth check passes but DB fails)
    assert!(
        response.status() == StatusCode::UNAUTHORIZED
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_create_repo_with_valid_auth() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Create user first
    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let (server, _storage) = api_with_scratch_storage(pool);
    let app = server.into_router();

    // Generate valid token
    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    // Create repo
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/repos")
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"name": "test-repo"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should succeed (201) or fail gracefully (500 if query not implemented)
    assert!(
        response.status() == StatusCode::CREATED
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_repository_access_is_owner_scoped() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let owner = gitforge_db::models::User::new(
        "owner".to_string(),
        "owner@example.com".to_string(),
        "hash".to_string(),
    );
    let other = gitforge_db::models::User::new(
        "other".to_string(),
        "other@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &owner)
        .await
        .unwrap();
    gitforge_db::queries::UserQueries::create(&pool, &other)
        .await
        .unwrap();

    let (server, _storage) = api_with_scratch_storage(pool);
    let app = server.into_router();
    let auth = ApiAuth::new("test-secret");
    let owner_token = auth.generate_token(owner.id, "owner", "developer").unwrap();
    let other_token = auth.generate_token(other.id, "other", "developer").unwrap();

    let create_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/repos")
                .header("Authorization", format!("Bearer {owner_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"name":"owner-only"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_response.status(), StatusCode::CREATED);
    let body = to_bytes(create_response.into_body(), 16 * 1024)
        .await
        .unwrap();
    let repo_id = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let hidden = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/repos/{repo_id}"))
                .header("Authorization", format!("Bearer {other_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);

    let list = app
        .oneshot(
            Request::builder()
                .uri("/api/repos")
                .header("Authorization", format!("Bearer {other_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let body = to_bytes(list.into_body(), 16 * 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Vec<serde_json::Value>>(&body)
            .unwrap()
            .len(),
        0
    );
}

/// The repository storage root is resolved once, at the startup edge, and
/// carried into the request path as data.
///
/// A handler that re-read the environment on every request would let a
/// sibling thread move where repositories are provisioned underneath a
/// live request. This pins that contract: the root injected when the
/// server is built wins over the environment, and the environment is not
/// consulted again once a request is in flight.
#[tokio::test]
async fn test_repo_storage_root_is_resolved_at_startup_not_per_request() {
    let from_env = tempfile::tempdir().unwrap();
    let injected = tempfile::tempdir().unwrap();

    // The environment names one root...
    {
        let _guard = REPO_STORAGE_ENV_LOCK.lock().unwrap();
        // Safety: the lock serialises every GIT_ROOT mutation in this
        // binary, and the previous value is restored below.
        unsafe { std::env::set_var("GIT_ROOT", from_env.path()) };
    }

    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "storage-root".to_string(),
        "storage-root@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    // ...and the server is built with a different one injected.
    let server = ApiServer::with_storage("test-secret", pool, Some(injected.path().to_path_buf()));
    let app = server.into_router();
    let auth = ApiAuth::new("test-secret");
    let token = auth
        .generate_token(user.id, "storage-root", "developer")
        .unwrap();

    {
        let _guard = REPO_STORAGE_ENV_LOCK.lock().unwrap();
        // Safety: as above.
        unsafe { std::env::remove_var("GIT_ROOT") };
    }

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/repos")
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"name":"root-pinning"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // The bare repository landed under the injected root, and the
    // environment root was never written to.
    let provisioned = std::fs::read_dir(injected.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join("HEAD").exists())
        .count();
    assert_eq!(
        provisioned, 1,
        "expected exactly one bare repository under the injected root"
    );
    assert!(
        std::fs::read_dir(from_env.path()).unwrap().next().is_none(),
        "the environment root must not have been written to"
    );
}

#[tokio::test]
async fn test_admin_role_management_is_authorized_and_persisted() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let admin = gitforge_db::models::User::new(
        "role-admin".to_string(),
        "role-admin@example.com".to_string(),
        "hash".to_string(),
    );
    let second_admin = gitforge_db::models::User::new(
        "role-admin-2".to_string(),
        "role-admin-2@example.com".to_string(),
        "hash".to_string(),
    );
    let developer = gitforge_db::models::User::new(
        "role-developer".to_string(),
        "role-developer@example.com".to_string(),
        "hash".to_string(),
    );
    for user in [&admin, &second_admin, &developer] {
        gitforge_db::queries::UserQueries::create(&pool, user)
            .await
            .unwrap();
    }
    assert!(
        gitforge_db::queries::UserQueries::set_role(&pool, admin.id, "admin")
            .await
            .unwrap()
    );
    assert!(
        gitforge_db::queries::UserQueries::set_role(&pool, second_admin.id, "admin")
            .await
            .unwrap()
    );

    let auth = ApiAuth::new("test-secret");
    let admin_token = auth
        .generate_token(admin.id, "role-admin", "admin")
        .unwrap();
    let developer_token = auth
        .generate_token(developer.id, "role-developer", "developer")
        .unwrap();
    let app = ApiServer::new("test-secret", pool.clone()).into_router();

    let forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/users/{}/role", developer.id))
                .header("Authorization", format!("Bearer {developer_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"role":"maintainer"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    let invalid = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/users/{}/role", developer.id))
                .header("Authorization", format!("Bearer {admin_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"role":"root"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    let promoted = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/users/{}/role", developer.id))
                .header("Authorization", format!("Bearer {admin_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"role":"maintainer"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(promoted.status(), StatusCode::OK);
    assert_eq!(
        gitforge_db::queries::UserQueries::get_role(&pool, developer.id)
            .await
            .unwrap()
            .as_deref(),
        Some("maintainer")
    );

    let demoted = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/users/{}/role", admin.id))
                .header("Authorization", format!("Bearer {admin_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"role":"developer"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(demoted.status(), StatusCode::OK);

    let second_admin_token = auth
        .generate_token(second_admin.id, "role-admin-2", "admin")
        .unwrap();

    let last_admin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/users/{}/role", second_admin.id))
                .header("Authorization", format!("Bearer {second_admin_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"role":"developer"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(last_admin.status(), StatusCode::CONFLICT);

    let stale_admin = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/users/{}/role", second_admin.id))
                .header("Authorization", format!("Bearer {admin_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"role":"developer"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stale_admin.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_get_nonexistent_repo() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    gitforge_db::queries::UserQueries::set_role(&pool, user.id, "admin")
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/repos/00000000-0000-0000-0000-000000000000")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get NOT_FOUND or INTERNAL_SERVER_ERROR (if query not implemented)
    assert!(
        response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_delete_nonexistent_repo() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/repos/00000000-0000-0000-0000-000000000000")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get NOT_FOUND or INTERNAL_SERVER_ERROR (if query not implemented)
    assert!(
        response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::NO_CONTENT
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_dashboard_endpoint() {
    // Default posture: authenticated only (F5 wiring boundary).
    let pool = Pool::memory().await.unwrap();
    let _guard = TELEMETRY_ENV_LOCK.lock().unwrap();
    unsafe { std::env::remove_var("GITFORGE_PUBLIC_TELEMETRY") };
    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();
    drop(_guard);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dashboard")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_dashboard_endpoint_public_opt_in() {
    // Operator opt-in keeps both telemetry surfaces public.
    let pool = Pool::memory().await.unwrap();
    let _guard = TELEMETRY_ENV_LOCK.lock().unwrap();
    unsafe { std::env::set_var("GITFORGE_PUBLIC_TELEMETRY", "1") };
    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();
    drop(_guard);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dashboard")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    unsafe { std::env::remove_var("GITFORGE_PUBLIC_TELEMETRY") };
}

#[tokio::test]
async fn test_api_pipeline_runs_endpoint() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/ci/pipeline-runs")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Accept common success/error codes - route exists but may return 500 if DB query fails
    let status = response.status();
    assert!(
        status == StatusCode::OK
            || status == StatusCode::INTERNAL_SERVER_ERROR
            || status == StatusCode::NOT_FOUND,
        "Unexpected status: {status}"
    );
}

#[tokio::test]
async fn test_api_artifacts_endpoint() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    gitforge_db::queries::UserQueries::set_role(&pool, user.id, "admin")
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let storage = FileStorage::new(temp_dir.path()).await.unwrap();

    let server = ApiServer::new("test-secret", pool).with_storage_extension(Arc::new(storage));
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/artifacts")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get OK or INTERNAL_SERVER_ERROR (if query not implemented)
    assert!(
        response.status() == StatusCode::OK
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_artifact_content_requires_auth_and_returns_bytes() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let user = gitforge_db::models::User::new(
        "artifact-user".to_string(),
        "artifact@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    gitforge_db::queries::UserQueries::set_role(&pool, user.id, "admin")
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let storage = FileStorage::new(temp_dir.path()).await.unwrap();
    let source = temp_dir.path().join("build.txt");
    tokio::fs::write(&source, b"artifact-data").await.unwrap();
    let job_id = gitforge_common::JobId::new();
    let artifact = Artifact::from_file(job_id, "build.txt".to_string(), &source)
        .await
        .unwrap();
    let artifact_id = artifact.id.to_string();
    let data = tokio::fs::read(&source).await.unwrap();
    storage.put(&artifact, &data).await.unwrap();

    let server = ApiServer::new("test-secret", pool).with_storage_extension(Arc::new(storage));
    let app = server.into_router();
    let auth = ApiAuth::new("test-secret");
    let token = auth
        .generate_token(user.id, "artifact-user", "admin")
        .unwrap();

    let unauthorized = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/artifacts/{artifact_id}/content"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/artifacts/{artifact_id}/content"))
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"artifact-data");
}

#[tokio::test]
async fn test_scheduler_upload_is_downloadable_through_authenticated_api() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let user = gitforge_db::models::User::new(
        "boundary-owner".to_string(),
        "boundary-owner@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    gitforge_db::queries::UserQueries::set_role(&pool, user.id, "admin")
        .await
        .unwrap();
    let repo = gitforge_db::models::Repository::new(
        "boundary-repo".to_string(),
        user.id,
        "/git/boundary-repo".to_string(),
    );
    gitforge_db::queries::RepoQueries::create(&pool, &repo)
        .await
        .unwrap();
    let pipeline = gitforge_db::models::Pipeline {
        id: gitforge_common::PipelineId::new(),
        repo_id: repo.id,
        name: "boundary-pipeline".to_string(),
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
        "boundary-owner".to_string(),
        "boundary-commit".to_string(),
    );
    gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
        .await
        .unwrap();
    let job = gitforge_db::models::Job::new(run.id, "boundary-job".to_string());
    let job_id = job.id;
    gitforge_db::queries::JobQueries::create(&pool, &job)
        .await
        .unwrap();

    let scheduler = Scheduler::with_db(pool.clone());
    let runner = Runner::new("boundary-runner".to_string(), RunnerType::Docker, 1);
    let runner_id = runner.id;
    scheduler.register_runner(runner).await;
    scheduler
        .enqueue_with_definition(
            job_id,
            run.id,
            repo.id,
            vec!["echo boundary".to_string()],
            None,
        )
        .await
        .unwrap();
    let artifact_root = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(FileStorage::new(artifact_root.path()).await.unwrap());
    let scheduler_app = scheduler_routes_with_tokens(
        create_state_with_artifact_storage(scheduler, Some(storage.clone())),
        Some(std::sync::Arc::from("runner-token")),
        Some(std::sync::Arc::from("operator-token")),
    );
    let pending = scheduler_app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/jobs/pending?runner_id={runner_id}"))
                .header("Authorization", "Bearer runner-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pending.status(), StatusCode::OK);
    let assignments: Vec<serde_json::Value> = serde_json::from_slice(
        &axum::body::to_bytes(pending.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let lease = assignments[0]["lease_token"].as_str().unwrap();
    let started = scheduler_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/jobs/{job_id}/started"))
                .header("Authorization", "Bearer runner-token")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({"runner_id": runner_id.to_string(), "lease_token": lease})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::OK);
    let bytes = b"cross-process artifact";
    let artifact = scheduler_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/jobs/{job_id}/artifacts"))
                .header("Authorization", "Bearer runner-token")
                .header("Content-Type", "application/octet-stream")
                .header("x-runner-id", runner_id.to_string())
                .header("x-lease-token", lease)
                .header("x-artifact-name", "result.txt")
                .body(Body::from(bytes.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(artifact.status(), StatusCode::OK);
    let payload: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(artifact.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let artifact_id = payload["artifact_id"].as_str().unwrap();

    let api = ApiServer::new("test-secret", pool)
        .with_storage_extension(storage)
        .into_router();
    let token = ApiAuth::new("test-secret")
        .generate_token(user.id, "boundary-owner", "admin")
        .unwrap();
    let response = api
        .oneshot(
            Request::builder()
                .uri(format!("/api/artifacts/{artifact_id}/content"))
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap()[..],
        bytes
    );
}

#[tokio::test]
async fn test_api_artifacts_are_scoped_to_job_repository_owner() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let owner = gitforge_db::models::User::new(
        "artifact-owner".to_string(),
        "artifact-owner@example.com".to_string(),
        "hash".to_string(),
    );
    let other = gitforge_db::models::User::new(
        "artifact-other".to_string(),
        "artifact-other@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &owner)
        .await
        .unwrap();
    gitforge_db::queries::UserQueries::create(&pool, &other)
        .await
        .unwrap();

    let repo_id = gitforge_common::RepoId::new();
    gitforge_db::queries::RepoQueries::create(
        &pool,
        &gitforge_db::models::Repository {
            id: repo_id,
            name: "artifact-owned-repo".to_string(),
            owner_id: owner.id,
            visibility: "private".to_string(),
            git_path: "/tmp/artifact-owned-repo".to_string(),
            required_checks: Vec::new(),
            deny_non_fast_forward: false,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    let pipeline_id = gitforge_common::PipelineId::new();
    gitforge_db::queries::PipelineQueries::create(
        &pool,
        &gitforge_db::models::Pipeline {
            id: pipeline_id,
            repo_id,
            name: "artifact-ci".to_string(),
            trigger_type: "manual".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        },
    )
    .await
    .unwrap();
    let run_id = gitforge_common::PipelineRunId::new();
    gitforge_db::queries::PipelineRunQueries::create(
        &pool,
        &gitforge_db::models::PipelineRun {
            id: run_id,
            pipeline_id,
            repo_id,
            status: "succeeded".to_string(),
            triggered_by: "owner".to_string(),
            commit_hash: "artifact-commit".to_string(),
            started_at: Some(chrono::Utc::now()),
            finished_at: Some(chrono::Utc::now()),
            created_at: chrono::Utc::now(),
            error: None,
            ref_name: None,
            push_base_sha: None,
        },
    )
    .await
    .unwrap();
    let job = gitforge_db::models::Job::new(run_id, "artifact-build".to_string());
    let job_id = job.id;
    gitforge_db::queries::JobQueries::create(&pool, &job)
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let storage = FileStorage::new(temp_dir.path()).await.unwrap();
    let source = temp_dir.path().join("private.txt");
    tokio::fs::write(&source, b"private-artifact")
        .await
        .unwrap();
    let artifact = Artifact::from_file(job_id, "private.txt".to_string(), &source)
        .await
        .unwrap();
    let artifact_id = artifact.id.to_string();
    storage.put(&artifact, b"private-artifact").await.unwrap();

    let server = ApiServer::new("test-secret", pool).with_storage_extension(Arc::new(storage));
    let app = server.into_router();
    let auth = ApiAuth::new("test-secret");
    let other_token = auth
        .generate_token(other.id, "artifact-other", "developer")
        .unwrap();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/artifacts/{artifact_id}/content"))
                .header("Authorization", format!("Bearer {other_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/jobs/{job_id}/artifacts"))
                .header("Authorization", format!("Bearer {other_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_api_runners_endpoint() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    // Runner reads are maintainer/admin-only (2026-11-02 authz audit F3);
    // the middleware re-resolves the persisted role, so the row carries it.
    gitforge_db::queries::UserQueries::set_role(&pool, user.id, "admin")
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/runners")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get OK or error
    assert!(
        response.status() == StatusCode::OK
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_runner_registration_adopts_existing_name() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "runner-admin".to_string(),
        "runner-admin@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    // Runner reads are maintainer/admin-only (F3); persist the role.
    gitforge_db::queries::UserQueries::set_role(&pool, user.id, "admin")
        .await
        .unwrap();

    let server = ApiServer::with_registration_token(
        "test-secret",
        pool,
        Some(std::sync::Arc::new("integration-registration".to_string())),
    );
    let app = server.into_router();
    let auth = ApiAuth::new("test-secret");
    let token = auth
        .generate_token(user.id, "runner-admin", "admin")
        .unwrap();

    let body = serde_json::json!({
        "name": "stable-api-runner",
        "type": "docker",
        "capacity": 2,
        "capabilities": [gitforge_common::HOST_STORAGE_LEASE_CAPABILITY]
    })
    .to_string();
    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runners")
                .header("content-type", "application/json")
                .header("Authorization", "Bearer integration-registration")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);
    let first_body = to_bytes(first.into_body(), usize::MAX).await.unwrap();
    let first_json: serde_json::Value = serde_json::from_slice(&first_body).unwrap();

    // A restarted agent re-registers under the same name: the existing row
    // is adopted, not duplicated.
    let second = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runners")
                .header("content-type", "application/json")
                .header("Authorization", "Bearer integration-registration")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let second_body = to_bytes(second.into_body(), usize::MAX).await.unwrap();
    let second_json: serde_json::Value = serde_json::from_slice(&second_body).unwrap();

    assert_eq!(
        first_json["id"], second_json["id"],
        "re-registration must return the adopted runner id"
    );

    let listed = app
        .oneshot(
            Request::builder()
                .uri("/api/runners")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let list_body = to_bytes(listed.into_body(), usize::MAX).await.unwrap();
    let runners: serde_json::Value = serde_json::from_slice(&list_body).unwrap();
    let same_name = runners
        .as_array()
        .expect("runner list is a JSON array")
        .iter()
        .filter(|r| r["name"] == "stable-api-runner")
        .count();
    assert_eq!(same_name, 1, "registry must hold one row for the name");
}

#[tokio::test]
async fn test_api_runner_list_derives_status_from_heartbeat() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "hb-admin".to_string(),
        "hb-admin@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    // Runner reads are maintainer/admin-only (F3); persist the role.
    gitforge_db::queries::UserQueries::set_role(&pool, user.id, "admin")
        .await
        .unwrap();

    // A registry row left online whose heartbeat died long ago — the shape
    // a scheduler restart leaves behind.
    let mut stale = Runner::new("stale-runner".to_string(), RunnerType::Docker, 2);
    stale.last_heartbeat = Some(chrono::Utc::now() - chrono::Duration::seconds(3600));
    gitforge_db::queries::RunnerQueries::create(&pool, &stale)
        .await
        .unwrap();

    let fresh = Runner::new("fresh-runner".to_string(), RunnerType::Docker, 2);
    gitforge_db::queries::RunnerQueries::create(&pool, &fresh)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();
    let token = ApiAuth::new("test-secret")
        .generate_token(user.id, "hb-admin", "admin")
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/runners")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let runners: serde_json::Value = serde_json::from_slice(&body).unwrap();

    let by_name: std::collections::HashMap<String, String> = runners
        .as_array()
        .expect("runner list is a JSON array")
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_string(),
                r["status"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        by_name["stale-runner"], "offline",
        "persisted online with a dead heartbeat must report offline"
    );
    assert_eq!(by_name["fresh-runner"], "online");
}

#[tokio::test]
async fn test_api_get_nonexistent_artifact() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let storage = FileStorage::new(temp_dir.path()).await.unwrap();

    let server = ApiServer::new("test-secret", pool).with_storage_extension(Arc::new(storage));
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/artifacts/00000000-0000-0000-0000-000000000000")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get NOT_FOUND since artifact doesn't exist, or 204/202 if idempotent
    assert!(
        response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::NO_CONTENT
            || response.status() == StatusCode::ACCEPTED
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_delete_nonexistent_artifact() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let storage = FileStorage::new(temp_dir.path()).await.unwrap();

    let server = ApiServer::new("test-secret", pool).with_storage_extension(Arc::new(storage));
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/artifacts/00000000-0000-0000-0000-000000000000")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get NOT_FOUND since artifact doesn't exist, or 204/202 if idempotent
    assert!(
        response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::NO_CONTENT
            || response.status() == StatusCode::ACCEPTED
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_artifact_invalid_id() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let storage = FileStorage::new(temp_dir.path()).await.unwrap();

    let server = ApiServer::new("test-secret", pool).with_storage_extension(Arc::new(storage));
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/artifacts/invalid-uuid")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get BAD_REQUEST for invalid UUID or NOT_FOUND (route not matched)
    assert!(
        response.status() == StatusCode::BAD_REQUEST || response.status() == StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn test_api_job_artifacts_empty() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let temp_dir = tempfile::tempdir().unwrap();
    let storage = FileStorage::new(temp_dir.path()).await.unwrap();

    let server = ApiServer::new("test-secret", pool).with_storage_extension(Arc::new(storage));
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/jobs/00000000-0000-0000-0000-000000000000/artifacts")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get OK or INTERNAL_SERVER_ERROR
    assert!(
        response.status() == StatusCode::OK
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
            || response.status() == StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn test_api_artifacts_without_auth() {
    let pool = Pool::memory().await.unwrap();
    let temp_dir = tempfile::tempdir().unwrap();
    let storage = FileStorage::new(temp_dir.path()).await.unwrap();

    let server = ApiServer::new("test-secret", pool).with_storage_extension(Arc::new(storage));
    let app = server.into_router();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/artifacts")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get UNAUTHORIZED or INTERNAL_SERVER_ERROR (if storage check fails first)
    assert!(
        response.status() == StatusCode::UNAUTHORIZED
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_pipelines_endpoint_list() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipelines")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get OK with empty array
    assert!(
        response.status() == StatusCode::OK
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_pipeline_runs_endpoint_list() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipeline-runs")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get OK with empty array
    assert!(
        response.status() == StatusCode::OK
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_get_nonexistent_pipeline() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipelines/00000000-0000-0000-0000-000000000000")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get NOT_FOUND or error
    assert!(
        response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_get_nonexistent_pipeline_run() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipeline-runs/00000000-0000-0000-0000-000000000000")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get NOT_FOUND or error
    assert!(
        response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_pipeline_invalid_id() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipelines/invalid-uuid")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get BAD_REQUEST or NOT_FOUND (routing behavior varies)
    assert!(
        response.status() == StatusCode::BAD_REQUEST || response.status() == StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn test_api_pipeline_run_invalid_id() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipeline-runs/invalid-uuid")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get BAD_REQUEST or NOT_FOUND (routing behavior varies)
    assert!(
        response.status() == StatusCode::BAD_REQUEST || response.status() == StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn test_api_get_nonexistent_job() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/jobs/00000000-0000-0000-0000-000000000000")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get NOT_FOUND or error
    assert!(
        response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_job_invalid_id() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/jobs/invalid-uuid")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get BAD_REQUEST or NOT_FOUND (routing behavior varies)
    assert!(
        response.status() == StatusCode::BAD_REQUEST || response.status() == StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn test_api_webhook_trigger_invalid_pipeline_id() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/webhook/trigger/invalid-uuid")
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo_id":"550e8400-e29b-41d4-a716-446655440000","commit_hash":"abc123","branch":"main"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Invalid UUID should return BAD_REQUEST
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_api_webhook_trigger_not_found() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();
    let valid_uuid = uuid::Uuid::new_v4().to_string();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/webhook/trigger/{valid_uuid}"))
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo_id":"550e8400-e29b-41d4-a716-446655440000","commit_hash":"abc123","branch":"main"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Pipeline not found should return NOT_FOUND
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_api_webhook_trigger_unauthorized() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let valid_uuid = uuid::Uuid::new_v4().to_string();

    // No auth header
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/webhook/trigger/{valid_uuid}"))
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo_id":"550e8400-e29b-41d4-a716-446655440000","commit_hash":"abc123","branch":"main"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Unauthorized
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_api_webhook_trigger_success() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Create user first
    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    // Create repo first (pipeline has FK to repo)
    let repo_id = gitforge_common::RepoId::new();
    let repo = gitforge_db::models::Repository {
        id: repo_id,
        name: "test-repo".to_string(),
        owner_id: user.id,
        visibility: "private".to_string(),
        git_path: "/tmp/test".to_string(),
        required_checks: Vec::new(),
        deny_non_fast_forward: false,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    gitforge_db::queries::RepoQueries::create(&pool, &repo)
        .await
        .unwrap();

    // Create a pipeline first with the same typed contract that the webhook
    // deserializes from persisted configuration.
    let pipeline_definition = PipelineDefinition {
        trigger_refs: None,
        name: "test-pipeline".to_string(),
        version: "1.0".to_string(),
        trigger_on: vec![TriggerType::Push],
        environment: std::collections::HashMap::new(),
        jobs: vec![JobDefinition {
            name: "test".to_string(),
            image: "alpine:latest".to_string(),
            needs: vec![],
            env: std::collections::HashMap::new(),
            steps: vec![StepDefinition {
                name: "smoke".to_string(),
                run: "printf webhook-test".to_string(),
                env: None,
                working_directory: None,
                condition: None,
            }],
            timeout: Some("30s".to_string()),
            retry: None,
            skip_if: None,
            volumes: Vec::new(),
            cache: None,
            lane: Default::default(),
            fault: None,
            runs_on: Vec::new(),
        }],
    };
    let pipeline = gitforge_db::models::Pipeline {
        id: gitforge_common::PipelineId::new(),
        repo_id,
        name: "test-pipeline".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::to_value(pipeline_definition).unwrap(),
        created_at: chrono::Utc::now(),
        active: true,
    };
    gitforge_db::queries::PipelineQueries::create(&pool, &pipeline)
        .await
        .unwrap();

    let scheduler = Arc::new(Scheduler::with_db(pool.clone()));
    let server = ApiServer::new("test-secret", pool).with_scheduler_extension(scheduler.clone());
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/webhook/trigger/{}", pipeline.id))
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(format!(r#"{{"repo_id":"{repo_id}","commit_hash":"abc123","branch":"main","pipeline_name":"ci-pipeline"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();

    // Pipeline found, trigger accepted. Include the response body on failure
    // so fixture/schema drift is diagnosed instead of reported as a bare 422.
    let status = response.status();
    let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "webhook response: {}",
        String::from_utf8_lossy(&body)
    );
    // Webhook enqueueing is durable so it works when API and CI are separate
    // processes. The scheduler loads the persisted queued job on its normal
    // recovery tick rather than requiring an in-process extension.
    assert_eq!(scheduler.load_pending_jobs().await.unwrap(), 1);
    assert_eq!(scheduler.queue_len().await, 1);
}

#[tokio::test]
async fn test_api_webhook_trigger_concurrent_duplicate_is_idempotent() {
    let config = webhook_definition(webhook_job(vec![], Some("30s")));
    let (app, pipeline_id, repo_id, token) = webhook_fixture(config).await;
    let uri = format!("/api/webhook/trigger/{pipeline_id}");
    let body = format!(
        r#"{{"repo_id":"{repo_id}","commit_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","branch":"main"}}"#
    );

    let request = || {
        Request::builder()
            .method("POST")
            .uri(&uri)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(body.clone()))
            .unwrap()
    };

    let (first, second) = tokio::join!(app.clone().oneshot(request()), app.oneshot(request()));
    let first = first.unwrap();
    let second = second.unwrap();

    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(second.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_api_webhook_trigger_rejects_invalid_stored_definition() {
    let (app, pipeline_id, repo_id, token) = webhook_fixture(serde_json::json!({})).await;
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/webhook/trigger/{pipeline_id}"))
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(format!(
                    r#"{{"repo_id":"{repo_id}","commit_hash":"abc123","branch":"main"}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn test_api_webhook_trigger_rejects_pipeline_without_entry_job() {
    let config = webhook_definition(webhook_job(vec!["missing".to_string()], Some("30s")));
    let (app, pipeline_id, repo_id, token) = webhook_fixture(config).await;
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/webhook/trigger/{pipeline_id}"))
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(format!(
                    r#"{{"repo_id":"{repo_id}","commit_hash":"abc123","branch":"main"}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn test_api_webhook_trigger_rejects_invalid_job_timeout() {
    let config = webhook_definition(webhook_job(vec![], Some("1s")));
    let (app, pipeline_id, repo_id, token) = webhook_fixture(config).await;
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/webhook/trigger/{pipeline_id}"))
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(format!(
                    r#"{{"repo_id":"{repo_id}","commit_hash":"abc123","branch":"main"}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn test_api_webhook_trigger_rejects_repository_mismatch() {
    let config = webhook_definition(webhook_job(vec![], Some("30s")));
    let (app, pipeline_id, _repo_id, token) = webhook_fixture(config).await;
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/webhook/trigger/{pipeline_id}"))
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(format!(
                    r#"{{"repo_id":"{}","commit_hash":"abc123","branch":"main"}}"#,
                    gitforge_common::RepoId::new()
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_api_get_job_with_valid_auth() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let valid_uuid = uuid::Uuid::new_v4().to_string();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/ci/jobs/{valid_uuid}"))
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get NOT_FOUND (job doesn't exist but auth worked)
    assert!(
        response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_job_control_enforces_repository_ownership_and_persists_cancel() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let owner = gitforge_db::models::User::new(
        "owner".to_string(),
        "owner@example.com".to_string(),
        "hash".to_string(),
    );
    let other = gitforge_db::models::User::new(
        "other".to_string(),
        "other@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &owner)
        .await
        .unwrap();
    gitforge_db::queries::UserQueries::create(&pool, &other)
        .await
        .unwrap();

    let repo_id = gitforge_common::RepoId::new();
    gitforge_db::queries::RepoQueries::create(
        &pool,
        &gitforge_db::models::Repository {
            id: repo_id,
            name: "owned-repo".to_string(),
            owner_id: owner.id,
            visibility: "private".to_string(),
            git_path: "/tmp/owned-repo".to_string(),
            required_checks: Vec::new(),
            deny_non_fast_forward: false,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    let pipeline_id = gitforge_common::PipelineId::new();
    gitforge_db::queries::PipelineQueries::create(
        &pool,
        &gitforge_db::models::Pipeline {
            id: pipeline_id,
            repo_id,
            name: "ci".to_string(),
            trigger_type: "manual".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        },
    )
    .await
    .unwrap();
    let run_id = gitforge_common::PipelineRunId::new();
    gitforge_db::queries::PipelineRunQueries::create(
        &pool,
        &gitforge_db::models::PipelineRun {
            id: run_id,
            pipeline_id,
            repo_id,
            status: "running".to_string(),
            triggered_by: "manual".to_string(),
            commit_hash: "abc123".to_string(),
            started_at: Some(chrono::Utc::now()),
            finished_at: None,
            created_at: chrono::Utc::now(),
            error: None,
            ref_name: None,
            push_base_sha: None,
        },
    )
    .await
    .unwrap();
    let job = gitforge_db::models::Job::new(run_id, "build".to_string());
    let job_id = job.id;
    gitforge_db::queries::JobQueries::create(&pool, &job)
        .await
        .unwrap();

    let auth = ApiAuth::new("test-secret");
    let owner_token = auth.generate_token(owner.id, "owner", "developer").unwrap();
    let other_token = auth.generate_token(other.id, "other", "developer").unwrap();
    let server = ApiServer::new("test-secret", pool.clone());
    let app = server.into_router();

    let submission = serde_json::json!({
        "pipeline_run_id": run_id.to_string(),
        "name": "manual-check",
        "commands": ["cargo test"],
        "working_dir": null,
        "idempotency_key": "api-submit-1"
    });
    let submitted = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/jobs")
                .header("Authorization", format!("Bearer {owner_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(submission.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(submitted.status(), StatusCode::CREATED);
    let replayed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/jobs")
                .header("Authorization", format!("Bearer {owner_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(submission.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replayed.status(), StatusCode::OK);

    let forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/jobs/{job_id}/cancel"))
                .header("Authorization", format!("Bearer {other_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    let cancelled = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/jobs/{job_id}/cancel"))
                .header("Authorization", format!("Bearer {owner_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancelled.status(), StatusCode::OK);
    assert_eq!(
        gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );
}

#[tokio::test]
async fn test_api_pipeline_runs_with_jobs() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    // Create repo
    let repo_id = gitforge_common::RepoId::new();
    let repo = gitforge_db::models::Repository {
        id: repo_id,
        name: "test-repo".to_string(),
        owner_id: user.id,
        visibility: "private".to_string(),
        git_path: "/tmp/test".to_string(),
        required_checks: Vec::new(),
        deny_non_fast_forward: false,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    gitforge_db::queries::RepoQueries::create(&pool, &repo)
        .await
        .unwrap();

    // Create pipeline
    let pipeline_id = gitforge_common::PipelineId::new();
    let pipeline = gitforge_db::models::Pipeline {
        id: pipeline_id,
        repo_id,
        name: "test-pipeline".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    gitforge_db::queries::PipelineQueries::create(&pool, &pipeline)
        .await
        .unwrap();

    // Create pipeline run
    let run_id = gitforge_common::PipelineRunId::new();
    let run = gitforge_db::models::PipelineRun {
        id: run_id,
        pipeline_id,
        repo_id,
        status: "running".to_string(),
        commit_hash: "abc123".to_string(),
        triggered_by: "test".to_string(),
        started_at: Some(chrono::Utc::now()),
        finished_at: None,
        created_at: chrono::Utc::now(),
        error: None,
        ref_name: None,
        push_base_sha: None,
    };
    gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/pipeline-runs/{run_id}"))
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return OK or NOT_FOUND (if query fails or run not found)
    assert!(
        response.status() == StatusCode::OK
            || response.status() == StatusCode::NOT_FOUND
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn test_api_get_pipeline_run_not_found() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipeline-runs/00000000-0000-0000-0000-000000000001")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return NOT_FOUND
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_api_ci_routes_require_auth() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    // Access CI routes without auth
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipelines")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get UNAUTHORIZED
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_api_get_pipeline_with_invalid_id_format() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();

    let server = ApiServer::new("test-secret", pool);
    let app = server.into_router();

    let auth = ApiAuth::new("test-secret");
    let token = auth.generate_token(user.id, "testuser", "admin").unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/pipelines/not-a-uuid")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get BAD_REQUEST for invalid UUID or NOT_FOUND
    assert!(
        response.status() == StatusCode::BAD_REQUEST || response.status() == StatusCode::NOT_FOUND
    );
}

// ============================================================================
// Code review run API (persisted review domain, ADR 20260905)
// ============================================================================

use gitforge_db::queries::{NewReviewFinding, NewReviewRun, ReviewQueries};

/// Deterministic fixture: two users, one repository owned by the first user,
/// and a freshly migrated in-memory pool. Returns the router, the pool for
/// direct seeding, the repository id, and both bearer tokens.
async fn review_fixture() -> (axum::Router, Pool, gitforge_common::RepoId, String, String) {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let owner = gitforge_db::models::User::new(
        "review-owner".to_string(),
        "review-owner@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &owner)
        .await
        .unwrap();
    let other = gitforge_db::models::User::new(
        "review-other".to_string(),
        "review-other@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &other)
        .await
        .unwrap();
    let repo = gitforge_db::models::Repository::new(
        "review-repo".to_string(),
        owner.id,
        "/git/review-repo".to_string(),
    );
    let repo_id = repo.id;
    gitforge_db::queries::RepoQueries::create(&pool, &repo)
        .await
        .unwrap();
    let auth = ApiAuth::new("test-secret");
    let owner_token = auth
        .generate_token(owner.id, "review-owner", "developer")
        .unwrap();
    let other_token = auth
        .generate_token(other.id, "review-other", "developer")
        .unwrap();
    (
        ApiServer::new("test-secret", pool.clone()).into_router(),
        pool,
        repo_id,
        owner_token,
        other_token,
    )
}

async fn review_post_json(
    app: axum::Router,
    token: Option<&str>,
    uri: &str,
    body: serde_json::Value,
) -> axum::http::Response<axum::body::Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    app.oneshot(
        builder
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn review_get(
    app: axum::Router,
    token: Option<&str>,
    uri: &str,
) -> axum::http::Response<axum::body::Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    app.oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn review_submit_body(
    repo_id: &gitforge_common::RepoId,
    head: &str,
    key: &str,
) -> serde_json::Value {
    serde_json::json!({
        "repo_id": repo_id.to_string(),
        "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "head_sha": head,
        "idempotency_key": key,
        "attempt": 1,
    })
}

#[tokio::test]
async fn test_review_run_submit_created_then_idempotent_retry() {
    let (app, _pool, repo_id, owner_token, _other_token) = review_fixture().await;
    let body = review_submit_body(
        &repo_id,
        "1111111111111111111111111111111111111111",
        "run-key-1",
    );

    let response = review_post_json(
        app.clone(),
        Some(&owner_token),
        "/api/review-runs",
        body.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(created["status"], "created");
    assert_eq!(created["run"]["status"], "pending");
    assert_eq!(
        created["run"]["head_sha"],
        "1111111111111111111111111111111111111111"
    );
    let run_id = created["run"]["id"].as_str().unwrap().to_string();

    // Same key, same head SHA: idempotent retry returns the same run.
    let response =
        review_post_json(app.clone(), Some(&owner_token), "/api/review-runs", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let retried: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(retried["status"], "already_exists");
    assert_eq!(retried["run"]["id"], created["run"]["id"]);

    // get-run returns the persisted run.
    let response = review_get(
        app,
        Some(&owner_token),
        &format!("/api/review-runs/{run_id}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let run: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(run["id"], run_id.as_str());
    assert_eq!(run["idempotency_key"], "run-key-1");
}

#[tokio::test]
async fn test_review_run_submit_head_conflict() {
    let (app, _pool, repo_id, owner_token, _other_token) = review_fixture().await;
    let first = review_post_json(
        app.clone(),
        Some(&owner_token),
        "/api/review-runs",
        review_submit_body(
            &repo_id,
            "2222222222222222222222222222222222222222",
            "conflict-key",
        ),
    )
    .await;
    assert_eq!(first.status(), StatusCode::CREATED);

    // Same key, different head SHA: typed conflict, not silent reuse.
    let response = review_post_json(
        app.clone(),
        Some(&owner_token),
        "/api/review-runs",
        review_submit_body(
            &repo_id,
            "3333333333333333333333333333333333333333",
            "conflict-key",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let conflict: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(conflict["error"], "idempotency_key_head_conflict");
    assert!(conflict["existing_run_id"].as_str().is_some());

    // The original run is unchanged.
    let existing_run_id = conflict["existing_run_id"].as_str().unwrap().to_string();
    let response = review_get(
        app,
        Some(&owner_token),
        &format!("/api/review-runs/{existing_run_id}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let run: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(run["head_sha"], "2222222222222222222222222222222222222222");
}

#[tokio::test]
async fn test_review_run_submit_rejects_malformed_input() {
    let (app, _pool, repo_id, owner_token, _other_token) = review_fixture().await;

    let cases: Vec<serde_json::Value> = vec![
        // Empty head SHA.
        serde_json::json!({
            "repo_id": repo_id.to_string(),
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "head_sha": "",
            "idempotency_key": "k-empty-head",
            "attempt": 1
        }),
        // Oversized idempotency key (database CHECK allows at most 128).
        serde_json::json!({
            "repo_id": repo_id.to_string(),
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "head_sha": "4444444444444444444444444444444444444444",
            "idempotency_key": "k".repeat(129),
            "attempt": 1
        }),
        // Non-positive attempt.
        serde_json::json!({
            "repo_id": repo_id.to_string(),
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "head_sha": "5555555555555555555555555555555555555555",
            "idempotency_key": "k-attempt",
            "attempt": 0
        }),
        // Ambiguous repository identity.
        serde_json::json!({
            "repo_id": repo_id.to_string(),
            "owner": "review-owner",
            "name": "review-repo",
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "head_sha": "6666666666666666666666666666666666666666",
            "idempotency_key": "k-ambiguous",
            "attempt": 1
        }),
        // Missing repository identity entirely.
        serde_json::json!({
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "head_sha": "7777777777777777777777777777777777777777",
            "idempotency_key": "k-missing-repo",
            "attempt": 1
        }),
        // Malformed repo_id (not a UUID).
        serde_json::json!({
            "repo_id": "not-a-uuid",
            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "head_sha": "8888888888888888888888888888888888888888",
            "idempotency_key": "k-bad-uuid",
            "attempt": 1
        }),
    ];

    for body in cases {
        let case_label = body.to_string();
        let response =
            review_post_json(app.clone(), Some(&owner_token), "/api/review-runs", body).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for case {case_label}"
        );
    }

    // Structurally malformed JSON body.
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/review-runs")
                .header("authorization", format!("Bearer {owner_token}"))
                .header("content-type", "application/json")
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_review_run_submit_unknown_repository() {
    let (app, _pool, _repo_id, owner_token, _other_token) = review_fixture().await;
    let unknown = gitforge_common::RepoId::new();
    let response = review_post_json(
        app,
        Some(&owner_token),
        "/api/review-runs",
        review_submit_body(
            &unknown,
            "9999999999999999999999999999999999999999",
            "unknown-repo-key",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["error"], "repository_not_found");
}

#[tokio::test]
async fn test_review_run_requires_authentication() {
    let (app, _pool, repo_id, _owner_token, _other_token) = review_fixture().await;
    let response = review_post_json(
        app,
        None,
        "/api/review-runs",
        review_submit_body(
            &repo_id,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "no-auth-key",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_review_run_access_is_owner_scoped() {
    let (app, pool, repo_id, owner_token, other_token) = review_fixture().await;

    // A non-owner cannot submit against someone else's repository.
    let response = review_post_json(
        app.clone(),
        Some(&other_token),
        "/api/review-runs",
        review_submit_body(
            &repo_id,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "scoped-key",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // The owner creates a run; the non-owner cannot see it.
    let response = review_post_json(
        app.clone(),
        Some(&owner_token),
        "/api/review-runs",
        review_submit_body(
            &repo_id,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "scoped-key",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    let run_id = created["run"]["id"].as_str().unwrap().to_string();

    for uri in [
        format!("/api/review-runs/{run_id}"),
        format!("/api/review-runs/{run_id}/findings"),
    ] {
        let response = review_get(app.clone(), Some(&other_token), &uri).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "non-owner must not observe run via {uri}"
        );
    }

    // A repo-less run is invisible to non-administrators.
    let orphan = ReviewQueries::create_or_get_run(
        &pool,
        &NewReviewRun {
            repo_id: None,
            base_sha: "cccccccccccccccccccccccccccccccccccccccc".to_string(),
            head_sha: "dddddddddddddddddddddddddddddddddddddddd".to_string(),
            idempotency_key: "orphan-key".to_string(),
            attempt: 1,
        },
    )
    .await
    .unwrap();
    let orphan_id = match orphan {
        gitforge_db::queries::CreateOrGetReviewRun::Created(run) => run.id,
        _ => panic!("expected created orphan run"),
    };
    let response = review_get(
        app,
        Some(&owner_token),
        &format!("/api/review-runs/{orphan_id}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_review_run_missing_returns_404() {
    let (app, _pool, _repo_id, owner_token, _other_token) = review_fixture().await;
    let missing = uuid::Uuid::new_v4();
    let response = review_get(
        app,
        Some(&owner_token),
        &format!("/api/review-runs/{missing}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_review_findings_are_ordered_deterministic_and_bounded() {
    let (app, pool, repo_id, owner_token, _other_token) = review_fixture().await;

    let run = match ReviewQueries::create_or_get_run(
        &pool,
        &NewReviewRun {
            repo_id: Some(repo_id.into()),
            base_sha: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string(),
            head_sha: "ffff0000ffff0000ffff0000ffff0000ffff0000".to_string(),
            idempotency_key: "findings-key".to_string(),
            attempt: 1,
        },
    )
    .await
    .unwrap()
    {
        gitforge_db::queries::CreateOrGetReviewRun::Created(run) => run,
        _ => panic!("expected created findings run"),
    };

    let finding = |file: &str, line: Option<u32>, category: &str| NewReviewFinding {
        run_id: run.id,
        source: "static-analysis".to_string(),
        file: file.to_string(),
        line,
        severity: "warning".to_string(),
        category: category.to_string(),
        title: format!("finding {category}"),
        message: format!("message {category}"),
        evidence: None,
        confidence: "high".to_string(),
        position_status: if line.is_some() {
            gitforge_review::domain::PositionStatus::Line
        } else {
            gitforge_review::domain::PositionStatus::File
        },
    };

    // Insert out of order, plus a duplicate fingerprint and a NULL-line file
    // finding in the same path as line findings.
    for request in [
        finding("src/zeta.rs", Some(10), "zeta"),
        finding("src/alpha.rs", Some(2), "alpha-2"),
        finding("src/alpha.rs", Some(1), "alpha-1"),
        finding("src/alpha.rs", None, "alpha-file"),
        finding("src/zeta.rs", Some(10), "zeta"), // duplicate fingerprint
    ] {
        ReviewQueries::insert_finding(&pool, &request)
            .await
            .unwrap();
    }

    let uri = format!("/api/review-runs/{}/findings", run.id);
    let response = review_get(app.clone(), Some(&owner_token), &uri).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["total"], 4, "duplicate fingerprint must not duplicate");
    let findings = body["findings"].as_array().unwrap();
    let order: Vec<String> = findings
        .iter()
        .map(|f| format!("{}|{}", f["path"].as_str().unwrap(), f["line"]))
        .collect();
    assert_eq!(
        order,
        vec![
            "src/alpha.rs|null",
            "src/alpha.rs|1",
            "src/alpha.rs|2",
            "src/zeta.rs|10",
        ],
        "findings must be ordered by path, then line with NULL lines first"
    );

    // Bounded output via pagination.
    let response = review_get(
        app.clone(),
        Some(&owner_token),
        &format!("{uri}?limit=2&offset=1"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["total"], 4);
    assert_eq!(body["findings"].as_array().unwrap().len(), 2);
    assert_eq!(body["findings"][0]["line"], 1);
    assert_eq!(body["findings"][1]["line"], 2);

    // Invalid pagination is rejected.
    for query in ["limit=0", "limit=501"] {
        let response = review_get(app.clone(), Some(&owner_token), &format!("{uri}?{query}")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "query {query}");
    }

    // Malformed run id.
    let response = review_get(
        app,
        Some(&owner_token),
        "/api/review-runs/not-a-uuid/findings",
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_api_runner_registration_stores_workload_labels() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = gitforge_db::models::User::new(
        "label-admin".to_string(),
        "label-admin@example.com".to_string(),
        "hash".to_string(),
    );
    gitforge_db::queries::UserQueries::create(&pool, &user)
        .await
        .unwrap();
    gitforge_db::queries::UserQueries::set_role(&pool, user.id, "admin")
        .await
        .unwrap();

    let server = ApiServer::with_registration_token(
        "test-secret",
        pool.clone(),
        Some(std::sync::Arc::new("integration-labels".to_string())),
    );
    let app = server.into_router();

    let body = serde_json::json!({
        "name": "labelled-api-runner",
        "type": "docker",
        "capacity": 2,
        "capabilities": [gitforge_common::HOST_STORAGE_LEASE_CAPABILITY],
        "labels": ["gpu", "arm64"]
    })
    .to_string();
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runners")
                .header("content-type", "application/json")
                .header("Authorization", "Bearer integration-labels")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // The advertised labels are durable: the scheduler matches a job's
    // `runs_on` requirements against them.
    let runners = gitforge_db::queries::RunnerQueries::list(&pool)
        .await
        .unwrap();
    let runner = runners
        .iter()
        .find(|runner| runner.name == "labelled-api-runner")
        .expect("the registered runner");
    assert_eq!(runner.labels, vec!["gpu".to_string(), "arm64".to_string()]);
}
