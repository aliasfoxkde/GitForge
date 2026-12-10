//! Integration tests for GitForce database
//!
//! These tests use in-memory SQLite databases for testing.

// Test-harness exemption, same discipline as the sibling suites:
// `allow-unwrap-in-tests` covers `#[test]` bodies, but boot/seed/fixture
// helper functions in a test target are neither `#[test]` fns nor
// `#[cfg(test)]`, a class the clippy.toml config cannot address. Setup
// failing IS the assertion -- a panic aborts the run loudly. Production
// code keeps the denies.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gitforge_common::{PipelineId, RunnerId};
use gitforge_db::models::{
    Event, Job, Pipeline, PipelineRun, Repository, Runner, RunnerType, User,
};
use gitforge_db::publication_outbox::PublicationOutboxQueries;
use gitforge_db::queries::{
    EventQueries, JobQueries, PipelineQueries, PipelineRunQueries, RepoQueries, RunnerQueries,
    UserQueries,
};
use gitforge_db::Pool;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn test_database_in_memory_pool() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Create user
    let user = User::new(
        "testuser".to_string(),
        "test@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();

    // Verify user can be retrieved
    let found = UserQueries::get(&pool, user.id).await.unwrap();
    assert!(found.is_some());
    assert_eq!(found.unwrap().username, "testuser");
}

#[tokio::test]
async fn test_database_repository_crud() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Create user first
    let user = User::new(
        "owner".to_string(),
        "owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();

    // Create repository
    let repo = Repository::new(
        "test-repo".to_string(),
        user.id,
        "/git/test-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();

    // List repositories
    let repos = RepoQueries::list(&pool).await.unwrap();
    assert_eq!(repos.len(), 1);

    // Delete repository
    RepoQueries::delete(&pool, repo.id).await.unwrap();
    let repos = RepoQueries::list(&pool).await.unwrap();
    assert!(repos.is_empty());
}

#[tokio::test]
async fn test_database_runner_operations() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Create runner
    let runner = Runner::new("test-runner".to_string(), RunnerType::Docker, 4);
    RunnerQueries::create(&pool, &runner).await.unwrap();

    // Verify runner
    let found = RunnerQueries::get(&pool, runner.id).await.unwrap();
    assert!(found.is_some());
    assert_eq!(found.unwrap().name, "test-runner");

    // Update status
    RunnerQueries::update_status(&pool, runner.id, "offline")
        .await
        .unwrap();
    let found = RunnerQueries::get(&pool, runner.id).await.unwrap();
    assert_eq!(found.unwrap().status, "offline");
}

#[tokio::test]
async fn test_runner_heartbeat_restores_an_offline_runner_to_online() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let runner = Runner::new("heartbeat-runner".to_string(), RunnerType::Docker, 1);
    RunnerQueries::create(&pool, &runner).await.unwrap();

    // The stale sweep marks a runner whose heartbeat went quiet as offline.
    RunnerQueries::update_status(&pool, runner.id, "offline")
        .await
        .unwrap();

    // A heartbeat is proof of life. The durable status has to come back
    // with it: placement reads the stored status, so a runner left offline
    // is never offered work again, however loudly it keeps heartbeating.
    RunnerQueries::heartbeat(&pool, runner.id).await.unwrap();

    let found = RunnerQueries::get(&pool, runner.id).await.unwrap().unwrap();
    assert_eq!(found.status, "online");
}

#[tokio::test]
async fn test_runner_heartbeat_leaves_a_retired_runner_retired() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let runner = Runner::new("retired-runner".to_string(), RunnerType::Docker, 1);
    RunnerQueries::create(&pool, &runner).await.unwrap();

    RunnerQueries::update_status(&pool, runner.id, "retired")
        .await
        .unwrap();
    RunnerQueries::heartbeat(&pool, runner.id).await.unwrap();

    // Only the stale sweep's `offline` is restored; a retired runner stays
    // retired.
    let found = RunnerQueries::get(&pool, runner.id).await.unwrap().unwrap();
    assert_eq!(found.status, "retired");
}

#[tokio::test]
async fn test_database_pipeline_with_dependencies() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Create user and repo
    let user = User::new(
        "owner".to_string(),
        "owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();

    let repo = Repository::new(
        "test-repo".to_string(),
        user.id,
        "/git/test-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();

    // Create pipeline
    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "CI Pipeline".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();

    // Create pipeline run
    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "alice".to_string(),
        "abc123".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();

    // Create job
    let job = Job::new(run.id, "build".to_string());
    JobQueries::create(&pool, &job).await.unwrap();

    // Verify job
    let found = JobQueries::get(&pool, job.id).await.unwrap();
    assert!(found.is_some());
    assert_eq!(found.unwrap().name, "build");

    // List jobs by run
    let jobs = JobQueries::list_by_run(&pool, run.id).await.unwrap();
    assert_eq!(jobs.len(), 1);
}

#[tokio::test]
async fn test_pipeline_versioning_active_uniqueness() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = User::new(
        "versioner".to_string(),
        "versioner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();

    let repo = Repository::new(
        "versioned-repo".to_string(),
        user.id,
        "/git/versioned-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();

    let pipeline = |id: PipelineId| Pipeline {
        id,
        repo_id: repo.id,
        name: "gates".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };

    // The partial UNIQUE index admits only one active version per
    // (repo, name): a second insert without retiring the predecessor must
    // be rejected...
    PipelineQueries::create(&pool, &pipeline(PipelineId::new()))
        .await
        .unwrap();
    assert_eq!(
        PipelineQueries::count_active(&pool, repo.id, "gates")
            .await
            .unwrap(),
        1
    );
    assert!(PipelineQueries::create(&pool, &pipeline(PipelineId::new()))
        .await
        .is_err());

    // ...and the push path retires the predecessor before recording the
    // new version, leaving exactly one active row again.
    PipelineQueries::deactivate_active(&pool, repo.id, "gates")
        .await
        .unwrap();
    let successor = PipelineId::new();
    PipelineQueries::create(&pool, &pipeline(successor))
        .await
        .unwrap();
    assert_eq!(
        PipelineQueries::count_active(&pool, repo.id, "gates")
            .await
            .unwrap(),
        1
    );

    // The catalog-style list surfaces the active definition only: the
    // retired predecessor stays addressable by id but must not re-enter
    // `GET /api/pipelines` responses.
    let listed = PipelineQueries::list(&pool).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, successor);
    let retired = PipelineQueries::list_by_repo(&pool, repo.id).await.unwrap();
    assert_eq!(retired.len(), 2);
}

#[tokio::test]
async fn test_database_event_storage() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Create event
    let event = Event::new(
        "push.received".to_string(),
        serde_json::json!({"repo": "test", "branch": "main"}),
    );
    EventQueries::create(&pool, &event).await.unwrap();

    // List events by type
    let events = EventQueries::list_by_type(&pool, "push.received", 10)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);

    // List recent events
    let recent = EventQueries::list_recent(&pool, 10).await.unwrap();
    assert_eq!(recent.len(), 1);
}

#[tokio::test]
async fn test_database_multiple_users() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Create multiple users
    for i in 0..5 {
        let user = User::new(
            format!("user{i}"),
            format!("user{i}@example.com"),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
    }

    // List all users
    let users = UserQueries::list(&pool).await.unwrap();
    assert_eq!(users.len(), 5);
}

#[tokio::test]
async fn test_database_job_state_transitions() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Setup: user, repo, pipeline, run, job
    let user = User::new(
        "owner".to_string(),
        "owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();

    let repo = Repository::new(
        "test-repo".to_string(),
        user.id,
        "/git/test-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();

    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "Test".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();

    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "alice".to_string(),
        "abc123".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();

    let job = Job::new(run.id, "build".to_string());
    JobQueries::create(&pool, &job).await.unwrap();

    // Create runner for assignment
    let runner = Runner::new("runner".to_string(), RunnerType::Docker, 2);
    RunnerQueries::create(&pool, &runner).await.unwrap();

    // Update job status to running
    JobQueries::update_status(&pool, job.id, "running")
        .await
        .unwrap();
    let found = JobQueries::get(&pool, job.id).await.unwrap();
    assert_eq!(found.unwrap().status, "running");

    // Assign runner
    JobQueries::assign(&pool, job.id, runner.id).await.unwrap();
    let found = JobQueries::get(&pool, job.id).await.unwrap();
    assert!(found.unwrap().runner_id.is_some());
}

#[tokio::test]
async fn test_database_durable_job_lease_fences_replay() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let user = User::new(
        "lease-owner".to_string(),
        "lease-owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();
    let repo = Repository::new(
        "lease-repo".to_string(),
        user.id,
        "/git/lease-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();
    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "lease-ci".to_string(),
        trigger_type: "manual".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();
    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "lease-owner".to_string(),
        "lease-commit".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();
    let job = Job::new(run.id, "lease-job".to_string());
    JobQueries::create(&pool, &job).await.unwrap();
    let runner = Runner::new("lease-runner".to_string(), RunnerType::Docker, 1);
    RunnerQueries::create(&pool, &runner).await.unwrap();

    assert!(
        JobQueries::assign_with_lease(&pool, job.id, runner.id, "lease-a")
            .await
            .unwrap()
    );
    assert!(
        !JobQueries::assign_with_lease(&pool, job.id, runner.id, "lease-b")
            .await
            .unwrap()
    );
    assert!(
        !JobQueries::start_with_lease(&pool, job.id, runner.id, "lease-b")
            .await
            .unwrap()
    );
    assert!(
        JobQueries::start_with_lease(&pool, job.id, runner.id, "lease-a")
            .await
            .unwrap()
    );
    assert_eq!(
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-b", "stale")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "hello\n")
            .await
            .unwrap(),
        Some(0)
    );
    assert_eq!(
        JobQueries::list_logs(&pool, job.id).await.unwrap()[0].chunk,
        "hello\n"
    );

    // stdout and stderr delivery can call the append endpoint concurrently.
    // Every accepted chunk must receive a unique sequence number rather than
    // surfacing a transient SQLite primary-key collision to the runner.
    let (a, b, c, d, e, f, g, h) = tokio::join!(
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "a"),
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "b"),
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "c"),
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "d"),
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "e"),
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "f"),
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "g"),
        JobQueries::append_log_with_lease(&pool, job.id, runner.id, "lease-a", "h"),
    );
    for result in [a, b, c, d, e, f, g, h] {
        assert!(result.unwrap().is_some());
    }
    let logs = JobQueries::list_logs(&pool, job.id).await.unwrap();
    assert_eq!(logs.len(), 9);
    assert_eq!(
        logs.iter().map(|entry| entry.sequence).collect::<Vec<_>>(),
        (0..9).collect::<Vec<_>>()
    );
    assert!(!JobQueries::complete_with_lease(
        &pool,
        job.id,
        runner.id,
        "lease-b",
        "succeeded",
        "{\"ok\":true}",
    )
    .await
    .unwrap());
    assert!(JobQueries::complete_with_lease_and_publication(
        &pool,
        job.id,
        runner.id,
        "lease-a",
        "succeeded",
        "{\"ok\":true}",
        "github",
        "check_run",
        "{\"status\":\"success\"}",
    )
    .await
    .unwrap());
    let publication = PublicationOutboxQueries::get(&pool, job.id, "github", "check_run")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(publication.payload, "{\"status\":\"success\"}");
}

#[tokio::test]
async fn test_database_batch_log_append_is_atomic_and_fenced() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = User::new(
        "owner".to_string(),
        "owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();
    let repo = Repository::new(
        "batch-log-repo".to_string(),
        user.id,
        "/git/batch-log-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();
    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "batch-ci".to_string(),
        trigger_type: "manual".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();
    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "owner".to_string(),
        "batch-commit".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();
    let job = Job::new(run.id, "batch-job".to_string());
    JobQueries::create(&pool, &job).await.unwrap();
    let runner = Runner::new("batch-runner".to_string(), RunnerType::Docker, 1);
    RunnerQueries::create(&pool, &runner).await.unwrap();
    assert!(
        JobQueries::assign_with_lease(&pool, job.id, runner.id, "lease-a")
            .await
            .unwrap()
    );
    assert!(
        JobQueries::start_with_lease(&pool, job.id, runner.id, "lease-a")
            .await
            .unwrap()
    );

    // A fenced batch append is a no-op: nothing lands.
    assert_eq!(
        JobQueries::append_log_chunks_with_lease(
            &pool,
            job.id,
            runner.id,
            "lease-b",
            &["stale-1", "stale-2"],
        )
        .await
        .unwrap(),
        None
    );
    assert!(JobQueries::list_logs(&pool, job.id)
        .await
        .unwrap()
        .is_empty());

    // The full batch commits atomically, in sequence order.
    let base = JobQueries::append_log_chunks_with_lease(
        &pool,
        job.id,
        runner.id,
        "lease-a",
        &["chunk-1", "chunk-2", "chunk-3"],
    )
    .await
    .unwrap()
    .expect("batch append accepted");
    assert_eq!(base, 0);
    let logs = JobQueries::list_logs(&pool, job.id).await.unwrap();
    assert_eq!(
        logs.iter()
            .map(|entry| entry.chunk.as_str())
            .collect::<Vec<_>>(),
        vec!["chunk-1", "chunk-2", "chunk-3"]
    );
    assert_eq!(
        logs.iter().map(|entry| entry.sequence).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );

    // An empty batch is a cheap no-op.
    assert_eq!(
        JobQueries::append_log_chunks_with_lease(&pool, job.id, runner.id, "lease-a", &[])
            .await
            .unwrap(),
        None
    );

    // An oversized batch is rejected as a whole — nothing of it lands.
    let huge = "x".repeat(64 * 1024 + 1);
    assert!(JobQueries::append_log_chunks_with_lease(
        &pool,
        job.id,
        runner.id,
        "lease-a",
        &["fine", huge.as_str()],
    )
    .await
    .is_err());
    let logs = JobQueries::list_logs(&pool, job.id).await.unwrap();
    assert_eq!(logs.len(), 3, "rejected batch must not land");

    // A batch whose cumulative size exceeds the durable cap is rejected
    // atomically. Per-chunk limits stay under 64KB; the cumulative volume
    // overruns MAX_JOB_LOG_BYTES (16MB) by ~1MB.
    let chunks: Vec<String> = (0..260).map(|_| "y".repeat(64 * 1024)).collect();
    let chunks_ref: Vec<&str> = chunks.iter().map(String::as_str).collect();
    assert!(JobQueries::append_log_chunks_with_lease(
        &pool,
        job.id,
        runner.id,
        "lease-a",
        &chunks_ref,
    )
    .await
    .is_err());
    let logs = JobQueries::list_logs(&pool, job.id).await.unwrap();
    assert_eq!(logs.len(), 3);
}

#[tokio::test]
async fn test_database_pipeline_run_status_updates() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    // Setup
    let user = User::new(
        "owner".to_string(),
        "owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();

    let repo = Repository::new(
        "test-repo".to_string(),
        user.id,
        "/git/test-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();

    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "Test".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();

    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "alice".to_string(),
        "abc123".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();

    // Update status through various states
    for status in &["pending", "running", "succeeded"] {
        PipelineRunQueries::update_status(&pool, run.id, status)
            .await
            .unwrap();
        let found = PipelineRunQueries::get(&pool, run.id).await.unwrap();
        assert_eq!(found.unwrap().status, *status);
    }
}

// ============================================================================
// Review persistence (ADR 20260905 code review contract)
// ============================================================================

use gitforge_db::queries::{
    CreateOrGetReviewRun, FindingInsertOutcome, NewReviewFinding, NewReviewRun, ReviewQueries,
    ReviewRun,
};
use gitforge_review::domain::{PositionStatus, ReviewRunState};

/// Deterministic fixtures: fixed repo/user ids and immutable SHA strings so
/// failures are reproducible.
fn review_fixture() -> (uuid::Uuid, uuid::Uuid, NewReviewRun) {
    let user_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-00000000a001").unwrap();
    let repo_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-00000000b001").unwrap();
    let new_run = NewReviewRun {
        repo_id: Some(repo_id),
        base_sha: "1111111111111111111111111111111111111111".to_string(),
        head_sha: "2222222222222222222222222222222222222222".to_string(),
        idempotency_key: "review-key-001".to_string(),
        attempt: 1,
    };
    (user_id, repo_id, new_run)
}

async fn seeded_pool() -> (Pool, uuid::Uuid) {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let (user_id, repo_id, _) = review_fixture();
    let user = User::new(
        "review-owner".to_string(),
        "review-owner@example.com".to_string(),
        "hash".to_string(),
    );
    let mut user = user;
    user.id = gitforge_common::UserId::from(user_id);
    UserQueries::create(&pool, &user).await.unwrap();
    let repo = Repository::new(
        "review-repo".to_string(),
        user_id.into(),
        "/git/review-repo".to_string(),
    );
    let mut repo = repo;
    repo.id = gitforge_common::RepoId::from(repo_id);
    RepoQueries::create(&pool, &repo).await.unwrap();
    (pool, repo_id)
}

fn line_finding(run_id: uuid::Uuid) -> NewReviewFinding {
    NewReviewFinding {
        run_id,
        source: "static-analysis".to_string(),
        file: "src/main.rs".to_string(),
        line: Some(42),
        severity: "high".to_string(),
        category: "no-hardcoded-secret".to_string(),
        title: "hardcoded secret".to_string(),
        message: "hardcoded password detected".to_string(),
        evidence: Some("let password = \"hunter2\";".to_string()),
        confidence: "high".to_string(),
        position_status: PositionStatus::Line,
    }
}

#[tokio::test]
async fn review_run_create_or_get_is_idempotent_per_key_and_head() {
    let (pool, _) = seeded_pool().await;
    let (_, _, new_run) = review_fixture();

    let first = ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap();
    let created_id = match &first {
        CreateOrGetReviewRun::Created(run) => run.id,
        other => panic!("expected Created, got {other:?}"),
    };

    // Retry with the same key and head SHA returns the same run unchanged.
    let second = ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap();
    match second {
        CreateOrGetReviewRun::Existing(run) => {
            assert_eq!(run.id, created_id);
            assert_eq!(run.head_sha, new_run.head_sha);
            assert_eq!(run.status, ReviewRunState::Pending);
        }
        other => panic!("expected Existing, got {other:?}"),
    }
}

#[tokio::test]
async fn review_run_same_key_different_head_is_typed_conflict() {
    let (pool, _) = seeded_pool().await;
    let (_, _, new_run) = review_fixture();
    let created = match ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::Created(run) => run,
        other => panic!("expected Created, got {other:?}"),
    };

    let mut replay = new_run.clone();
    replay.head_sha = "3333333333333333333333333333333333333333".to_string();
    match ReviewQueries::create_or_get_run(&pool, &replay)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::HeadConflict {
            existing,
            requested_head_sha,
        } => {
            assert_eq!(existing.id, created.id);
            assert_eq!(existing.head_sha, new_run.head_sha);
            assert_eq!(requested_head_sha, replay.head_sha);
        }
        other => panic!("expected HeadConflict, got {other:?}"),
    }
}

#[tokio::test]
async fn review_run_read_by_id_and_missing_id() {
    let (pool, _) = seeded_pool().await;
    let (_, _, new_run) = review_fixture();
    let created = match ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::Created(run) => run,
        other => panic!("expected Created, got {other:?}"),
    };

    let found: ReviewRun = ReviewQueries::get_run(&pool, created.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found, created);
    assert!(ReviewQueries::get_run(&pool, uuid::Uuid::nil())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn review_run_conditional_transitions_follow_monotonic_lifecycle() {
    let (pool, _) = seeded_pool().await;
    let (_, _, new_run) = review_fixture();
    let created = match ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::Created(run) => run,
        other => panic!("expected Created, got {other:?}"),
    };

    // pending → running → succeeded (happy path).
    let running = ReviewQueries::transition_run(&pool, created.id, ReviewRunState::Running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(running.status, ReviewRunState::Running);

    let succeeded = ReviewQueries::transition_run(&pool, created.id, ReviewRunState::Succeeded)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(succeeded.status, ReviewRunState::Succeeded);

    // Terminal states are final: succeeded → running must fail, and the
    // stored state must remain succeeded.
    let error = ReviewQueries::transition_run(&pool, created.id, ReviewRunState::Running)
        .await
        .unwrap_err();
    assert_eq!(error.kind, gitforge_common::ErrorKind::InvalidInput);
    let unchanged = ReviewQueries::get_run(&pool, created.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.status, ReviewRunState::Succeeded);
}

#[tokio::test]
async fn review_run_transition_unknown_id_returns_none() {
    let (pool, _) = seeded_pool().await;
    let missing = ReviewQueries::transition_run(
        &pool,
        uuid::Uuid::parse_str("00000000-0000-0000-0000-00000000d001").unwrap(),
        ReviewRunState::Running,
    )
    .await
    .unwrap();
    assert!(missing.is_none());
}

#[tokio::test]
async fn review_finding_insert_is_idempotent_by_fingerprint() {
    let (pool, _) = seeded_pool().await;
    let (_, _, new_run) = review_fixture();
    let created = match ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::Created(run) => run,
        other => panic!("expected Created, got {other:?}"),
    };

    let finding = line_finding(created.id);
    let first = ReviewQueries::insert_finding(&pool, &finding)
        .await
        .unwrap();
    let inserted = match &first {
        FindingInsertOutcome::Inserted(f) => f.clone(),
        other => panic!("expected Inserted, got {other:?}"),
    };
    let expected_fingerprint = gitforge_review::domain::finding_fingerprint(
        "src/main.rs",
        Some(42),
        "no-hardcoded-secret",
        "hardcoded password detected",
    );
    assert_eq!(inserted.fingerprint, expected_fingerprint);
    assert_eq!(inserted.line, Some(42));

    // Retried insertion of identical content returns the stored row.
    let second = ReviewQueries::insert_finding(&pool, &finding)
        .await
        .unwrap();
    match second {
        FindingInsertOutcome::Duplicate(duplicate) => {
            assert_eq!(duplicate, inserted);
        }
        other => panic!("expected Duplicate, got {other:?}"),
    }
    assert_eq!(
        ReviewQueries::list_findings(&pool, created.id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn review_finding_line_position_invariant_is_enforced() {
    let (pool, _) = seeded_pool().await;
    let (_, _, new_run) = review_fixture();
    let created = match ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::Created(run) => run,
        other => panic!("expected Created, got {other:?}"),
    };

    // A `line` position without a line number must be rejected.
    let mut bad = line_finding(created.id);
    bad.line = None;
    assert!(ReviewQueries::insert_finding(&pool, &bad).await.is_err());

    // A file-level finding must not carry a line number.
    let mut file_level = line_finding(created.id);
    file_level.position_status = PositionStatus::File;
    file_level.line = Some(7);
    assert!(ReviewQueries::insert_finding(&pool, &file_level)
        .await
        .is_err());

    // A well-formed file-level finding with line = None is accepted.
    file_level.line = None;
    let inserted = ReviewQueries::insert_finding(&pool, &file_level)
        .await
        .unwrap();
    match inserted {
        FindingInsertOutcome::Inserted(f) => {
            assert_eq!(f.position_status, PositionStatus::File);
            assert_eq!(f.line, None);
        }
        other => panic!("expected Inserted, got {other:?}"),
    }
}

#[tokio::test]
async fn review_findings_cascade_delete_with_run() {
    let (pool, _) = seeded_pool().await;
    let (_, repo_id, new_run) = review_fixture();
    let created = match ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::Created(run) => run,
        other => panic!("expected Created, got {other:?}"),
    };
    ReviewQueries::insert_finding(&pool, &line_finding(created.id))
        .await
        .unwrap();

    RepoQueries::delete(&pool, gitforge_common::RepoId::from(repo_id))
        .await
        .unwrap();
    // The run's repo_id was SET NULL; the run itself survives.
    let run = ReviewQueries::get_run(&pool, created.id)
        .await
        .unwrap()
        .unwrap();
    assert!(run.repo_id.is_none());
    assert_eq!(
        ReviewQueries::list_findings(&pool, created.id)
            .await
            .unwrap()
            .len(),
        1
    );
}

// ============================================================================
// Review run claim (worker hand-off)
// ============================================================================

/// Insert a row directly with a chosen status and deterministic timestamps
/// so FIFO ordering tests can build known-good queues without depending on
/// wall-clock interleaving.
async fn insert_review_run_with_state(
    pool: &Pool,
    repo_id: uuid::Uuid,
    status: ReviewRunState,
    created_at: &str,
    idempotency_key: &str,
) -> ReviewRun {
    let new_run = NewReviewRun {
        repo_id: Some(repo_id),
        base_sha: format!("base-{idempotency_key}"),
        head_sha: format!("head-{idempotency_key}"),
        idempotency_key: idempotency_key.to_string(),
        attempt: 1,
    };
    let run = match ReviewQueries::create_or_get_run(pool, &new_run)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::Created(run) => run,
        other => panic!("expected Created, got {other:?}"),
    };
    sqlx::query("UPDATE review_runs SET status = ?, created_at = ?, updated_at = ? WHERE id = ?")
        .bind(status.to_string())
        .bind(created_at)
        .bind(created_at)
        .bind(run.id.to_string())
        .execute(pool.pool())
        .await
        .unwrap();
    ReviewQueries::get_run(pool, run.id)
        .await
        .unwrap()
        .expect("review run should be readable after direct status update")
}

#[tokio::test]
async fn claim_pending_returns_none_when_queue_is_empty() {
    let (pool, _) = seeded_pool().await;
    assert!(ReviewQueries::claim_pending(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn claim_pending_advances_oldest_pending_to_running_and_bumps_attempt() {
    let (pool, repo_id) = seeded_pool().await;

    // Build a queue where the second run is the oldest by `created_at`,
    // so we can prove FIFO ordering selects it.
    let newer = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Pending,
        "2026-09-05T10:00:00Z",
        "claim-key-newer",
    )
    .await;
    let oldest = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Pending,
        "2026-09-05T09:00:00Z",
        "claim-key-oldest",
    )
    .await;

    let claimed = ReviewQueries::claim_pending(&pool)
        .await
        .unwrap()
        .expect("a pending run should be claimable");
    assert_eq!(claimed.id, oldest.id);
    assert_eq!(claimed.status, ReviewRunState::Running);
    // Attempt semantics: the existing `attempt` counter (the only retry
    // counter on the schema) is incremented by the claim itself.
    assert_eq!(claimed.attempt, 2);

    // The remaining pending run is still claimable; a second claim must
    // advance it to running and bump its own attempt counter.
    let next = ReviewQueries::claim_pending(&pool)
        .await
        .unwrap()
        .expect("second oldest pending run should also be claimable");
    assert_eq!(next.id, newer.id);
    assert_eq!(next.status, ReviewRunState::Running);
    assert_eq!(next.attempt, 2);

    // The queue is now drained from the worker's perspective.
    assert!(ReviewQueries::claim_pending(&pool).await.unwrap().is_none());

    let stored = ReviewQueries::get_run(&pool, oldest.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, ReviewRunState::Running);
    assert_eq!(stored.attempt, 2);
}

#[tokio::test]
async fn claim_pending_ignores_running_terminal_and_missing_runs() {
    let (pool, repo_id) = seeded_pool().await;

    let _running = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Running,
        "2026-09-05T08:00:00Z",
        "claim-key-running",
    )
    .await;
    let _succeeded = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Succeeded,
        "2026-09-05T07:00:00Z",
        "claim-key-succeeded",
    )
    .await;
    let _failed = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Failed,
        "2026-09-05T06:00:00Z",
        "claim-key-failed",
    )
    .await;
    let _cancelled = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Cancelled,
        "2026-09-05T05:00:00Z",
        "claim-key-cancelled",
    )
    .await;

    // None of the rows above are eligible; FIFO on pending finds nothing.
    assert!(ReviewQueries::claim_pending(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn claim_pending_uses_id_as_deterministic_tiebreaker() {
    let (pool, repo_id) = seeded_pool().await;

    // Two pending runs with identical created_at: the lexicographically
    // smaller id wins, mirroring the schema's FIFO tiebreak.
    let a = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Pending,
        "2026-09-05T11:00:00Z",
        "claim-tie-a",
    )
    .await;
    let b = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Pending,
        "2026-09-05T11:00:00Z",
        "claim-tie-b",
    )
    .await;
    let (first_id, second_id) = if a.id < b.id {
        (a.id, b.id)
    } else {
        (b.id, a.id)
    };

    let first = ReviewQueries::claim_pending(&pool).await.unwrap().unwrap();
    assert_eq!(first.id, first_id);

    let second = ReviewQueries::claim_pending(&pool).await.unwrap().unwrap();
    assert_eq!(second.id, second_id);
    assert_eq!(second.status, ReviewRunState::Running);

    // The queue is now drained for pending rows.
    assert!(ReviewQueries::claim_pending(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn claim_pending_after_terminal_transition_is_a_no_op() {
    let (pool, _) = seeded_pool().await;
    let (_, _, new_run) = review_fixture();
    let created = match ReviewQueries::create_or_get_run(&pool, &new_run)
        .await
        .unwrap()
    {
        CreateOrGetReviewRun::Created(run) => run,
        other => panic!("expected Created, got {other:?}"),
    };

    // Move the run through the lifecycle to a terminal state.
    ReviewQueries::transition_run(&pool, created.id, ReviewRunState::Running)
        .await
        .unwrap();
    ReviewQueries::transition_run(&pool, created.id, ReviewRunState::Succeeded)
        .await
        .unwrap();

    // A terminal run must never become claimable again, even though it is
    // strictly "older" than any other pending run by created_at.
    assert!(ReviewQueries::claim_pending(&pool).await.unwrap().is_none());
    let stored = ReviewQueries::get_run(&pool, created.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, ReviewRunState::Succeeded);
}

#[tokio::test]
async fn claim_pending_under_concurrent_callers_partitions_unique_rows() {
    use std::sync::Arc;

    // Concurrent claim tests need a file-backed pool: the in-memory pool uses
    // private cache mode, so distinct connections observe separate
    // databases. The claim code is identical either way; the file pool is
    // what exercises real cross-connection durability.
    let db_path =
        std::env::temp_dir().join(format!("gitforge-claim-conc-{}.db", uuid::Uuid::new_v4()));
    let pool = Pool::new(&db_path.to_string_lossy()).await.unwrap();
    pool.migrate().await.unwrap();

    let (user_id, repo_id, _) = review_fixture();
    let user = User::new(
        "claim-conc-owner".to_string(),
        "claim-conc-owner@example.com".to_string(),
        "hash".to_string(),
    );
    let mut user = user;
    user.id = gitforge_common::UserId::from(user_id);
    UserQueries::create(&pool, &user).await.unwrap();
    let repo = Repository::new(
        "claim-conc-repo".to_string(),
        user_id.into(),
        "/git/claim-conc-repo".to_string(),
    );
    let mut repo = repo;
    repo.id = gitforge_common::RepoId::from(repo_id);
    RepoQueries::create(&pool, &repo).await.unwrap();

    let pool = Arc::new(pool);

    // Insert N pending runs; each concurrent caller must walk away with a
    // distinct id (no double-claim).
    let total = 8usize;
    for i in 0..total {
        let created_at = format!("2026-09-05T12:00:{i:02}Z");
        let key = format!("claim-conc-{i:02}");
        insert_review_run_with_state(&pool, repo_id, ReviewRunState::Pending, &created_at, &key)
            .await;
    }

    let mut handles = Vec::with_capacity(total);
    for _ in 0..total {
        let pool = Arc::clone(&pool);
        handles.push(tokio::spawn(async move {
            ReviewQueries::claim_pending(&pool).await
        }));
    }

    let mut claimed_ids = Vec::with_capacity(total);
    let mut races = 0usize;
    for handle in handles {
        match handle.await.unwrap().unwrap() {
            Some(run) => claimed_ids.push(run.id),
            None => races += 1,
        }
    }

    let unique = {
        let mut sorted = claimed_ids.clone();
        sorted.sort();
        sorted.dedup();
        sorted.len()
    };
    assert_eq!(
        unique,
        claimed_ids.len(),
        "every concurrent claim must yield a distinct review run id"
    );
    assert_eq!(
        claimed_ids.len() + races,
        total,
        "claim counts plus races must cover the full pending queue"
    );

    // After draining, the queue is empty from the worker perspective.
    assert!(ReviewQueries::claim_pending(&pool).await.unwrap().is_none());

    drop(pool);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
}

#[tokio::test]
async fn claim_pending_repeated_call_after_success_does_not_double_claim() {
    let (pool, repo_id) = seeded_pool().await;
    let _ = insert_review_run_with_state(
        &pool,
        repo_id,
        ReviewRunState::Pending,
        "2026-09-05T13:00:00Z",
        "claim-repeat-1",
    )
    .await;

    let first = ReviewQueries::claim_pending(&pool)
        .await
        .unwrap()
        .expect("first claim must succeed");
    let second = ReviewQueries::claim_pending(&pool).await.unwrap();
    assert!(
        second.is_none(),
        "a second claim must not re-claim the same row"
    );

    // attempt must have been incremented exactly once across both calls.
    let stored = ReviewQueries::get_run(&pool, first.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, ReviewRunState::Running);
    assert_eq!(stored.attempt, 2);
}
#[tokio::test]
async fn test_database_ssh_key_registry() {
    use gitforge_common::SshKeyId;
    use gitforge_db::models::SshKey;
    use gitforge_db::queries::SshKeyQueries;

    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let owner = User::new(
        "keyowner".to_string(),
        "keys@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &owner).await.unwrap();
    let other = User::new(
        "otheruser".to_string(),
        "other@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &other).await.unwrap();

    let laptop = SshKey::new(
        owner.id,
        "laptop".to_string(),
        "SHA256:aaaa".to_string(),
        "ssh-ed25519 AAAA1 laptop".to_string(),
    );
    SshKeyQueries::create(&pool, &laptop).await.unwrap();
    let server_key = SshKey::new(
        owner.id,
        "server".to_string(),
        "SHA256:bbbb".to_string(),
        "ssh-ed25519 AAAA2 server".to_string(),
    );
    SshKeyQueries::create(&pool, &server_key).await.unwrap();

    // Fingerprints resolve to their owning account.
    let found = SshKeyQueries::find_by_fingerprint(&pool, "SHA256:aaaa")
        .await
        .unwrap()
        .expect("registered fingerprint resolves");
    assert_eq!(found.user_id, owner.id);
    assert_eq!(found.name, "laptop");
    assert!(SshKeyQueries::find_by_fingerprint(&pool, "SHA256:missing")
        .await
        .unwrap()
        .is_none());

    // Listing is scoped to one account.
    let listed = SshKeyQueries::list_by_user(&pool, owner.id).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(SshKeyQueries::list_by_user(&pool, other.id)
        .await
        .unwrap()
        .is_empty());

    // The same public key can never belong to a second account.
    let duplicate = SshKey::new(
        other.id,
        "stolen".to_string(),
        "SHA256:aaaa".to_string(),
        "ssh-ed25519 AAAA1 laptop".to_string(),
    );
    let error = SshKeyQueries::create(&pool, &duplicate)
        .await
        .expect_err("duplicate fingerprint must be rejected");
    assert_eq!(error.kind, gitforge_common::ErrorKind::InvalidInput);

    // Deletion is fenced by ownership.
    assert!(
        !SshKeyQueries::delete_owned(&pool, laptop.id, other.id)
            .await
            .unwrap(),
        "another account must not delete someone else's key"
    );
    assert!(SshKeyQueries::delete_owned(&pool, laptop.id, owner.id)
        .await
        .unwrap());
    assert!(
        SshKeyQueries::get(&pool, SshKeyId::from(uuid::Uuid::new_v4()))
            .await
            .unwrap()
            .is_none()
    );
}

// ============================================================================
// Terminal-verdict guard (F24) — a finished run's verdict is final
// ============================================================================

#[tokio::test]
async fn test_pipeline_run_terminal_verdict_guard() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = User::new(
        "verdict-owner".to_string(),
        "verdict-owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();
    let repo = Repository::new(
        "verdict-repo".to_string(),
        user.id,
        "/git/verdict-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();
    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "verdict".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();
    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "alice".to_string(),
        "abc123".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();

    // A normal progression reaches a terminal verdict and stamps finished_at.
    PipelineRunQueries::update_status(&pool, run.id, "running")
        .await
        .unwrap();
    PipelineRunQueries::update_status(&pool, run.id, "succeeded")
        .await
        .unwrap();
    let finalized = PipelineRunQueries::get(&pool, run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finalized.status, "succeeded");
    let finished_at = finalized.finished_at.expect("terminal run has finished_at");

    // A late grader must not resurrect a cancelled run to succeeded (F24:
    // run 50b35e0b was rewritten after the fact) — the write is a no-op.
    for verdict in ["failed", "cancelled", "running", "pending"] {
        PipelineRunQueries::update_status(&pool, run.id, verdict)
            .await
            .unwrap();
        let unchanged = PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.status, "succeeded", "{verdict} must be refused");
        assert_eq!(unchanged.finished_at, Some(finished_at));
    }

    // Re-writing the same terminal verdict stays allowed: graders may
    // re-finalize after a restart without wedging.
    PipelineRunQueries::update_status(&pool, run.id, "succeeded")
        .await
        .unwrap();
    assert_eq!(
        PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "succeeded"
    );

    // A non-terminal run is still free to move anywhere.
    let fresh = PipelineRun::new(
        pipeline.id,
        repo.id,
        "bob".to_string(),
        "def456".to_string(),
    );
    PipelineRunQueries::create(&pool, &fresh).await.unwrap();
    PipelineRunQueries::update_status(&pool, fresh.id, "running")
        .await
        .unwrap();
    PipelineRunQueries::update_status(&pool, fresh.id, "failed")
        .await
        .unwrap();
    assert_eq!(
        PipelineRunQueries::get(&pool, fresh.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
}

// ============================================================================
// Durable stale-runner sweep (F26) — online must not outlive its process
// ============================================================================

#[tokio::test]
async fn test_runner_mark_stale_offline() {
    use chrono::{Duration, Utc};

    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let fresh = Runner::new("fresh".to_string(), RunnerType::Docker, 2);
    RunnerQueries::create(&pool, &fresh).await.unwrap();

    // Heartbeat present but older than the janitor threshold.
    let stale_heartbeat = Runner::new("stale-heartbeat".to_string(), RunnerType::Docker, 2);
    RunnerQueries::create(&pool, &stale_heartbeat)
        .await
        .unwrap();

    // No heartbeat ever arrived; registration itself is the last activity.
    let stale_registration = Runner::new("stale-registration".to_string(), RunnerType::Docker, 2);
    RunnerQueries::create(&pool, &stale_registration)
        .await
        .unwrap();

    // Already offline — must be left untouched.
    let retired = Runner::new("retired".to_string(), RunnerType::Docker, 2);
    RunnerQueries::create(&pool, &retired).await.unwrap();
    RunnerQueries::update_status(&pool, retired.id, "offline")
        .await
        .unwrap();

    // Backdate directly: the query layer owns the sweep threshold, the
    // fixture owns the clock.
    let old = (Utc::now() - Duration::minutes(10)).to_rfc3339();
    sqlx::query("UPDATE runners SET last_heartbeat = ? WHERE id = ?")
        .bind(&old)
        .bind(stale_heartbeat.id.to_string())
        .execute(pool.pool())
        .await
        .unwrap();
    // Runner::new seeds a fresh heartbeat, so simulate the never-beat case
    // explicitly: no heartbeat ever arrived, registration is the last
    // activity and it predates the threshold.
    sqlx::query(
        "UPDATE runners SET last_heartbeat = NULL, created_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&old)
    .bind(&old)
    .bind(stale_registration.id.to_string())
    .execute(pool.pool())
    .await
    .unwrap();

    let flipped = RunnerQueries::mark_stale_offline(&pool, 90).await.unwrap();
    assert_eq!(flipped, 2, "exactly the two stale online rows flip");

    let status = |id: RunnerId| {
        let pool = pool.clone();
        async move { RunnerQueries::get(&pool, id).await.unwrap().unwrap().status }
    };
    assert_eq!(status(fresh.id).await, "online");
    assert_eq!(status(stale_heartbeat.id).await, "offline");
    assert_eq!(status(stale_registration.id).await, "offline");
    assert_eq!(status(retired.id).await, "offline");

    // Idempotent: a second sweep finds nothing left to flip.
    assert_eq!(
        RunnerQueries::mark_stale_offline(&pool, 90).await.unwrap(),
        0
    );
}

static FAULT_ARMED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Fault-injection at the durability boundary (roadmap 2026-10-23 F-09 /
/// G-4): a commit that the storage engine rejects mid-COMMIT must surface as
/// an error to the caller AND leave nothing durably appended. The reference
/// benchmark corpus' invariant — "uncertain commits are never retried" —
/// is only safe to adopt if the failure mode is a loud error, never a
/// success ack on a rolled-back row. The commit hook returning `true`
/// aborts the COMMIT exactly as `sqlite3_commit_hook` fault injection did
/// in the reference harness.
#[tokio::test]
async fn test_commit_fault_injection_never_acks_an_uncommitted_append() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();
    let user = User::new(
        "fault-owner".to_string(),
        "fault-owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();
    let repo = Repository::new(
        "fault-repo".to_string(),
        user.id,
        "/git/fault-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();
    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "fault-ci".to_string(),
        trigger_type: "manual".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();
    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "fault-owner".to_string(),
        "fault-commit".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();
    let job = Job::new(run.id, "fault-job".to_string());
    JobQueries::create(&pool, &job).await.unwrap();
    let runner = Runner::new("fault-runner".to_string(), RunnerType::Docker, 1);
    RunnerQueries::create(&pool, &runner).await.unwrap();
    JobQueries::assign_with_lease(&pool, job.id, runner.id, "fault-lease")
        .await
        .unwrap();

    // Inject the fault on the pool's writer connection: every COMMIT aborts.
    // The append path pulls its connection from the pool, so the hook has to
    // be armed on the handle that handle actually uses.
    //
    // Arming one connection at a time is not enough: an acquire that is
    // released immediately returns the SAME idle handle on the next
    // acquire, so a sequential arming loop re-arms one handle and reports
    // success while the pool's other handles stay unarmed. The append can
    // then land on an unarmed handle, the COMMIT succeeds, and the test
    // fails as vacuous (observed 2026-12-10 in CI).
    //
    // The fix is to hold every connection the pool owns at once: the pool
    // opens additional handles on demand up to its configured maximum, so
    // holding them forces the pool to grow to that maximum and every handle
    // is armed before the append runs.
    let max_pooled_connections = pool.pool().options().get_max_connections();
    let mut armed_connections = Vec::new();
    for _ in 0..max_pooled_connections {
        match pool.pool().acquire().await {
            Ok(raw) => armed_connections.push(raw),
            Err(_) => break,
        }
    }
    assert!(
        !armed_connections.is_empty(),
        "no pooled connection could be armed"
    );
    let mut armed = 0usize;
    for raw in &mut armed_connections {
        if let Ok(mut locked) = raw.lock_handle().await {
            locked.set_commit_hook(move || {
                FAULT_ARMED.fetch_add(1, Ordering::SeqCst);
                // sqlx's contract: `false` turns the COMMIT into a ROLLBACK.
                false
            });
            armed += 1;
        }
    }
    assert!(armed > 0, "no pooled connection could be armed");
    // Release the armed handles back into the pool with their hooks intact,
    // so the append below draws a poisoned connection.
    drop(armed_connections);

    // The append must surface the aborted COMMIT as an error. The retry
    // wrapper treats "failed to commit" as non-retryable by design: an
    // uncertain commit is never silently retried (reference corpus law).
    let outcome = JobQueries::append_log_with_lease(
        &pool,
        job.id,
        runner.id,
        "fault-lease",
        "chunk that must not durably land",
    )
    .await;
    let fired = FAULT_ARMED.load(Ordering::SeqCst);
    assert!(fired > 0, "fault hook never fired — test would be vacuous");
    assert!(
        outcome.is_err(),
        "aborted COMMIT must surface as an error, never Ok(Some(sequence))"
    );

    // And the durable read side must show zero chunks: no ack was possible,
    // so no row may exist.
    let logs = JobQueries::list_logs(&pool, job.id).await.unwrap();
    assert!(
        logs.is_empty(),
        "a commit-aborted append must leave no durable rows, found {logs:?}"
    );
}

#[tokio::test]
async fn test_requeue_after_infrastructure_failure_returns_the_row_to_the_queue() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = User::new(
        "infra-owner".to_string(),
        "infra-owner@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();

    let repo = Repository::new(
        "infra-repo".to_string(),
        user.id,
        "/git/infra-repo".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();

    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "Infra".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();

    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "alice".to_string(),
        "abc123".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();

    let job = Job::new(run.id, "build".to_string());
    JobQueries::create(&pool, &job).await.unwrap();

    let runner = Runner::new("infra-runner".to_string(), RunnerType::Docker, 1);
    RunnerQueries::create(&pool, &runner).await.unwrap();

    JobQueries::update_status(&pool, job.id, "running")
        .await
        .unwrap();
    JobQueries::assign(&pool, job.id, runner.id).await.unwrap();

    // The attempt ended in an infrastructure failure under this runner: the
    // row goes back to the queue so the scheduler can place the retry on a
    // different runner.
    let requeued = JobQueries::requeue_after_infrastructure_failure(&pool, job.id, runner.id)
        .await
        .unwrap();
    assert!(requeued, "the owning runner's row is requeued");

    let found = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
    assert_eq!(found.status, "queued");
    assert!(found.runner_id.is_none(), "the failed runner is released");
}

#[tokio::test]
async fn test_requeue_after_infrastructure_failure_ignores_a_row_owned_by_another_runner() {
    let pool = Pool::memory().await.unwrap();
    pool.migrate().await.unwrap();

    let user = User::new(
        "infra-owner-2".to_string(),
        "infra-owner-2@example.com".to_string(),
        "hash".to_string(),
    );
    UserQueries::create(&pool, &user).await.unwrap();

    let repo = Repository::new(
        "infra-repo-2".to_string(),
        user.id,
        "/git/infra-repo-2".to_string(),
    );
    RepoQueries::create(&pool, &repo).await.unwrap();

    let pipeline = Pipeline {
        id: PipelineId::new(),
        repo_id: repo.id,
        name: "Infra".to_string(),
        trigger_type: "push".to_string(),
        config: serde_json::json!({}),
        created_at: chrono::Utc::now(),
        active: true,
    };
    PipelineQueries::create(&pool, &pipeline).await.unwrap();

    let run = PipelineRun::new(
        pipeline.id,
        repo.id,
        "alice".to_string(),
        "abc123".to_string(),
    );
    PipelineRunQueries::create(&pool, &run).await.unwrap();

    let job = Job::new(run.id, "build".to_string());
    JobQueries::create(&pool, &job).await.unwrap();

    let owner = Runner::new("owner-runner".to_string(), RunnerType::Docker, 1);
    RunnerQueries::create(&pool, &owner).await.unwrap();
    let other = Runner::new("other-runner".to_string(), RunnerType::Docker, 1);
    RunnerQueries::create(&pool, &other).await.unwrap();

    JobQueries::update_status(&pool, job.id, "running")
        .await
        .unwrap();
    JobQueries::assign(&pool, job.id, owner.id).await.unwrap();

    let before = JobQueries::get(&pool, job.id).await.unwrap().unwrap();

    // A runner that does not own the attempt must not be able to release
    // the row: the lease proves who held it.
    let requeued = JobQueries::requeue_after_infrastructure_failure(&pool, job.id, other.id)
        .await
        .unwrap();
    assert!(!requeued, "a foreign runner cannot requeue the row");

    let found = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
    assert_eq!(found.status, before.status, "the row is left untouched");
    assert_eq!(found.runner_id, Some(owner.id));
}

/// The acquire bound is the caller's to choose.
///
/// The default 10 s bound is a deliberate fail-fast guard for the
/// scheduler's hot loops, and a caller that must not wait that long needs
/// a stricter one; a caller that legitimately waits longer needs a looser
/// one. This pins both directions so the bound cannot silently become a
/// fixed constant again.
#[tokio::test]
async fn test_pool_acquire_timeout_is_configurable() {
    let url = std::env::temp_dir()
        .join(format!(
            "gitforge-db-acquire-timeout-{}.db",
            uuid::Uuid::new_v4()
        ))
        .display()
        .to_string();

    let generous = Pool::new_with_acquire_timeout(&url, std::time::Duration::from_secs(30))
        .await
        .expect("a generous acquire bound must open the pool");
    let one: i64 = sqlx::query_scalar("SELECT 1")
        .fetch_one(generous.pool())
        .await
        .expect("the pool must serve a query");

    assert_eq!(one, 1);

    let strict = Pool::new_with_acquire_timeout(&url, std::time::Duration::from_nanos(1)).await;
    assert!(
        strict.is_err(),
        "a one-nanosecond acquire bound must fail fast instead of handing out a connection"
    );

    let _ = std::fs::remove_file(&url);
}
