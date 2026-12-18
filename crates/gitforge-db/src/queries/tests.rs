use crate::connection::begin_immediate;
use crate::Pool;
use chrono::{DateTime, Utc};
use gitforge_common::{Error, JobId, PipelineId, PipelineRunId, RepoId, Result, RunnerId, UserId};
use uuid::Uuid;

#[cfg(test)]
// The queries/tests.rs module is itself `tests`; the inner `mod tests` is
// the test suite container, not a nested module - allow the name-collision lint.
#[allow(clippy::module_inception)]
mod tests {
    use super::*;
    use crate::queries::pipeline_run::{CommitRunStatus, RequiredCheckStatus};
    use crate::queries::runner::{RunnerRegistration, RunnerRetirement};
    use crate::queries::stats::DashboardStats;
    use crate::queries::*;

    /// Seed the FK chain (owner → repo → pipeline → run) so tests can
    /// insert job rows under a valid parent.
    async fn seed_run(pool: &Pool, run_id: PipelineRunId) {
        let owner = crate::models::User::new(
            "fk-owner".to_string(),
            "fk-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "fk-repo".to_string(),
            owner.id,
            "/git/fk-repo".to_string(),
        );
        RepoQueries::create(pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({"jobs": []}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(pool, &pipeline).await.unwrap();
        let mut run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "0".repeat(40),
        );
        run.id = run_id;
        PipelineRunQueries::create(pool, &run).await.unwrap();
    }

    #[tokio::test]
    async fn defer_assigned_job_requires_matching_unstarted_lease() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let run_id = PipelineRunId::new();
        seed_run(&pool, run_id).await;
        let job = crate::models::Job::new(run_id, "defer-contract".to_string());
        JobQueries::create(&pool, &job).await.unwrap();
        JobQueries::update_status(&pool, job.id, "queued")
            .await
            .unwrap();
        let runner = crate::models::Runner::new(
            "defer-contract-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        RunnerQueries::create(&pool, &runner).await.unwrap();

        assert!(
            JobQueries::assign_with_lease(&pool, job.id, runner.id, "lease-a")
                .await
                .unwrap()
        );
        assert!(!JobQueries::defer_assigned_with_lease(
            &pool,
            job.id,
            runner.id,
            "stale-lease",
            "host_storage_lease_busy",
        )
        .await
        .unwrap());
        assert!(JobQueries::defer_assigned_with_lease(
            &pool,
            job.id,
            runner.id,
            "lease-a",
            "host_storage_lease_busy",
        )
        .await
        .unwrap());

        let deferred = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
        assert_eq!(deferred.status, "queued");
        assert!(deferred.runner_id.is_none());
        assert!(deferred.lease_token.is_none());
        assert_eq!(
            deferred.deferred_reason.as_deref(),
            Some("host_storage_lease_busy")
        );
        assert!(!JobQueries::defer_assigned_with_lease(
            &pool,
            job.id,
            runner.id,
            "lease-a",
            "host_storage_lease_busy",
        )
        .await
        .unwrap());

        assert!(
            JobQueries::assign_with_lease(&pool, job.id, runner.id, "lease-b")
                .await
                .unwrap()
        );
        assert!(
            JobQueries::start_with_lease(&pool, job.id, runner.id, "lease-b")
                .await
                .unwrap()
        );
        assert!(!JobQueries::defer_assigned_with_lease(
            &pool,
            job.id,
            runner.id,
            "lease-b",
            "host_storage_lease_busy",
        )
        .await
        .unwrap());
        assert_eq!(
            JobQueries::get(&pool, job.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "running"
        );
    }

    #[tokio::test]
    async fn test_job_get_many_returns_only_requested_ids() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let run_id = PipelineRunId::new();
        seed_run(&pool, run_id).await;

        let id_a = JobId::new();
        let id_b = JobId::new();
        for (job_id, name) in [(id_a, "fmt"), (id_b, "test")] {
            let mut job = crate::models::Job::new(run_id, name.to_string());
            job.id = job_id;
            JobQueries::create(&pool, &job).await.unwrap();
        }
        let missing = JobId::new();

        let loaded = JobQueries::get_many(&pool, &[id_a, missing, id_b])
            .await
            .unwrap();

        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get(&id_a).unwrap().id, id_a);
        assert_eq!(loaded.get(&id_b).unwrap().id, id_b);
        assert!(!loaded.contains_key(&missing));

        assert!(JobQueries::get_many(&pool, &[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_pipeline_run_get_many_returns_only_requested_ids() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let seeded = PipelineRunId::new();
        seed_run(&pool, seeded).await;
        let missing = PipelineRunId::new();

        let loaded = PipelineRunQueries::get_many(&pool, &[seeded, missing])
            .await
            .unwrap();

        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(&seeded).unwrap().id, seeded);
        assert!(!loaded.contains_key(&missing));
    }

    #[tokio::test]
    async fn test_dashboard_stats_count_seeded_rows() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let now = Utc::now().to_rfc3339();
        let old = (Utc::now() - chrono::Duration::hours(48)).to_rfc3339();
        let insert = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query(sql).execute(pool.pool()).await.unwrap();
            }
        };
        // Two repositories, one pipeline, one artifact, two runners with
        // only one online, and four runs: two succeeded plus one failed
        // inside the 24h window, one succeeded outside it. Seeds respect
        // foreign keys (pools enforce them): the user before the
        // repositories that point at it, runs before jobs, jobs before the
        // artifact that points at one.
        let owner = crate::models::User::new(
            "dash-owner".to_string(),
            "dash-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO repositories (id, name, owner_id, git_path, created_at, updated_at)
             VALUES ('r1', 'a', ?1, '/tmp/a.git', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00'),
                    ('r2', 'b', ?1, '/tmp/b.git', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
        )
        .bind(owner.id.to_string())
        .execute(pool.pool())
        .await
        .unwrap();
        for sql in [
            "INSERT INTO pipelines (id, repo_id, name, trigger_type, created_at)
             VALUES ('p1', 'r1', 'ci', 'push', '2026-01-01T00:00:00+00:00')",
            "INSERT INTO runners (id, name, runner_type, status, created_at, updated_at)
             VALUES ('n1', 'runner-1', 'docker', 'online', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00'),
                    ('n2', 'runner-2', 'docker', 'offline', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
        ] {
            insert(sql).await;
        }
        sqlx::query(
            "INSERT INTO pipeline_runs
                 (id, pipeline_id, repo_id, status, triggered_by, commit_hash, created_at)
             VALUES ('run1', 'p1', 'r1', 'succeeded', 'push', 'c1', ?1),
                    ('run2', 'p1', 'r1', 'succeeded', 'push', 'c2', ?1),
                    ('run3', 'p1', 'r1', 'failed', 'push', 'c3', ?1),
                    ('run4', 'p1', 'r1', 'succeeded', 'push', 'c4', ?2)",
        )
        .bind(now)
        .bind(old)
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO jobs (id, pipeline_run_id, name, created_at)
             VALUES ('j1', 'run1', 'fmt', '2026-01-01T00:00:00+00:00')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        // The artifact row carries a real foreign key into jobs.
        sqlx::query(
            "INSERT INTO artifacts (id, job_id, name, path, checksum, size_bytes, created_at)
             VALUES ('a1', 'j1', 'out.zip', '/tmp/out.zip', 'ck', 1, '2026-01-01T00:00:00+00:00')",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        let stats = StatsQueries::dashboard(&pool).await.unwrap();
        assert_eq!(stats.repositories, 2);
        assert_eq!(stats.pipelines, 1);
        assert_eq!(stats.artifacts, 1);
        assert_eq!(stats.runners_online, 1);
        // The 48h-old succeeded run is outside the window and must not
        // count in either the total or the success rate.
        assert_eq!(stats.runs_last_24h, 3);
        assert_eq!(stats.runs_succeeded_24h, 2);
    }

    #[tokio::test]
    async fn test_dashboard_stats_empty_database_is_all_zero() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let stats = StatsQueries::dashboard(&pool).await.unwrap();
        assert_eq!(
            stats,
            DashboardStats {
                repositories: 0,
                pipelines: 0,
                artifacts: 0,
                runners_online: 0,
                runs_last_24h: 0,
                runs_succeeded_24h: 0,
            }
        );
    }

    #[tokio::test]
    async fn test_persist_with_retry_succeeds_after_transient_failures() {
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let result: Result<&'static str> = persist_with_retry(|| {
            let count = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if count < 2 {
                    Err(Error::database("database is busy"))
                } else {
                    Ok("committed")
                }
            }
        })
        .await;
        assert_eq!(result.unwrap(), "committed");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_persist_with_retry_propagates_non_database_errors() {
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let result: Result<()> = persist_with_retry(|| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Err(Error::not_found("job", uuid::Uuid::new_v4())) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a non-database error must not be retried"
        );
    }

    /// Regression for the 2026-10-08 completion failures: a pooled
    /// connection whose SQLite handle is inside a transaction that sqlx's
    /// depth counter does not know about poisons every subsequent
    /// `begin_with` with `(code: 1) cannot start a transaction within a
    /// transaction`, and the pool hands the same connection back to each
    /// retry. `begin_immediate` must clear the desync with a bare ROLLBACK
    /// and yield a usable transaction.
    ///
    /// The pool is capped at one connection so every borrower deterministically
    /// gets the poisoned one; the poison itself is injected with a raw BEGIN,
    /// which bypasses sqlx's depth counter exactly like the live desync did.
    #[tokio::test]
    async fn test_begin_immediate_recovers_desynced_connection() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();

        // Poison the pool's only connection.
        let mut conn = pool.acquire().await.unwrap();
        sqlx::raw_sql("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .unwrap();
        drop(conn);

        // Sanity: the plain begin now fails with the live error signature.
        let poisoned = pool.begin_with("BEGIN IMMEDIATE").await;
        let message = format!("{}", poisoned.unwrap_err());
        assert!(
            message.contains("within a transaction"),
            "expected the desynced begin to fail with the nested-transaction \
             error, got: {message}"
        );

        // Recovery: the begin must succeed and the transaction must work.
        let mut tx = begin_immediate(&pool, "completion").await.unwrap();
        sqlx::query("CREATE TABLE poison_probe (id INTEGER)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // And the pool keeps serving healthy transactions afterwards.
        let mut tx = begin_immediate(&pool, "completion").await.unwrap();
        sqlx::query("INSERT INTO poison_probe (id) VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        pool.close().await;
    }

    /// Regression for the 2026-11-02 pipeline-activation failures (commit
    /// `c844a4b` on OpenCodifier sat un-run for hours): a pooled connection
    /// whose sqlx depth counter is stuck ABOVE zero with no live
    /// `Transaction` owner rejects every `begin_with` carrying a custom
    /// statement with `attempted to call begin_with at non-zero transaction
    /// depth` — before any statement reaches SQLite, so the raw-ROLLBACK
    /// recovery for direction 1 is useless here. `begin_immediate` must
    /// unwind the counter with managed SAVEPOINT rollbacks and yield a
    /// usable transaction.
    ///
    /// The pool is capped at one connection so every borrower
    /// deterministically gets the stuck one; the poison is injected with
    /// `pool.begin()` followed by leaking the transaction (simulating the
    /// lost-ack path that leaves the counter raised without an owner).
    #[tokio::test]
    async fn test_begin_immediate_unwinds_stuck_depth_counter() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();

        // Raise the counter without a live owner: begin managed (depth 1),
        // then drop the connection without commit/rollback (Transaction's
        // Drop tries an async rollback, but detaching the connection
        // prevents it — instead we simulate the stuck state by leaking the
        // Transaction's handle via std::mem::forget, so no rollback fires).
        let mut conn = pool.acquire().await.unwrap();
        let tx = sqlx::Transaction::<sqlx::Sqlite>::begin(&mut *conn, None)
            .await
            .unwrap();
        std::mem::forget(tx);
        drop(conn);

        // Sanity: the custom-statement begin now fails with the live error
        // signature.
        let stuck = pool.begin_with("BEGIN IMMEDIATE").await;
        let message = format!("{}", stuck.unwrap_err());
        assert!(
            message.contains("non-zero transaction depth"),
            "expected the stuck-counter begin to fail with the depth error, \
             got: {message}"
        );

        // Recovery: the begin must succeed and the transaction must work.
        let mut tx = begin_immediate(&pool, "pipeline activation").await.unwrap();
        sqlx::query("CREATE TABLE depth_probe (id INTEGER)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // And the pool keeps serving healthy transactions afterwards.
        let mut tx = begin_immediate(&pool, "pipeline activation").await.unwrap();
        sqlx::query("INSERT INTO depth_probe (id) VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        pool.close().await;
    }

    /// Regression for the swallowed-write flavor of connection poisoning
    /// (run `99c463db`, 2026-10-08): a single-statement write routed in
    /// autocommit to a connection with an orphaned SQLite transaction
    /// joins that transaction and vanishes when it rolls back — the write
    /// reports success and the row is gone. The pool's `before_acquire`
    /// hook must heal the connection before the statement runs.
    ///
    /// Cross-connection truth is what makes this observable: the poisoned
    /// transaction's uncommitted DDL is visible on its own connection, so
    /// the probe closes the pool and reopens the file to check whether the
    /// write actually committed. The no-hook variant documents the failure
    /// mode this guards against.
    #[tokio::test]
    async fn test_before_acquire_heals_swallowed_writes() {
        let db_path = std::env::temp_dir().join(format!("gitforge-swallow-{}.db", Uuid::new_v4()));
        // mode=rwc to create the file — a bare sqlite: URL opens an
        // existing database only (the same reason Pool::new appends it for
        // file paths).
        let url = format!("sqlite:{}?mode=rwc", db_path.display());

        // Poisoned pool WITHOUT the hook: the write is swallowed.
        let bare = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let mut conn = bare.acquire().await.unwrap();
        sqlx::raw_sql("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        sqlx::query("CREATE TABLE swallow_probe (id INTEGER)")
            .execute(&bare)
            .await
            .unwrap();
        bare.close().await;

        let reopened = sqlx::sqlite::SqlitePoolOptions::new()
            .connect(&url)
            .await
            .unwrap();
        let leaked: Option<i64> =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'swallow_probe'")
                .fetch_one(&reopened)
                .await
                .unwrap();
        reopened.close().await;
        assert_eq!(
            leaked,
            Some(0),
            "the unhooked pool must demonstrate the swallowed write"
        );

        // Same shape WITH the hook (what Pool::new installs): healed at
        // acquire, so the write commits and survives the reopen.
        let hooked = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .before_acquire(|conn, _meta| crate::connection::heal_poisoned_connection(conn))
            .connect(&url)
            .await
            .unwrap();
        let mut conn = hooked.acquire().await.unwrap();
        sqlx::raw_sql("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        sqlx::query("CREATE TABLE swallow_probe (id INTEGER)")
            .execute(&hooked)
            .await
            .unwrap();
        hooked.close().await;

        let reopened = sqlx::sqlite::SqlitePoolOptions::new()
            .connect(&url)
            .await
            .unwrap();
        let committed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'swallow_probe'")
                .fetch_one(&reopened)
                .await
                .unwrap();
        reopened.close().await;
        assert_eq!(
            committed, 1,
            "the hooked pool must heal the poison so the write commits"
        );

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    }

    #[tokio::test]
    async fn test_cancel_is_idempotent_and_never_clobbers_a_terminal_job() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "cancel-owner".to_string(),
            "cancel-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "cancel-repo".to_string(),
            owner.id,
            "/git/cancel-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "cancel-pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({"jobs": []}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "0".repeat(40),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        let job = crate::models::Job::new(run.id, "cancel-target".to_string());
        JobQueries::create(&pool, &job).await.unwrap();
        JobQueries::cancel(&pool, job.id, r#"{"reason":"first"}"#)
            .await
            .unwrap();
        // Second cancel of the already-terminal row is a success and must
        // not rewrite the receipt.
        JobQueries::cancel(&pool, job.id, r#"{"reason":"second"}"#)
            .await
            .unwrap();
        let stored = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
        assert_eq!(stored.status, "cancelled");
        assert!(stored.result_json.unwrap().contains("first"));

        // A completed job is likewise never dragged back to cancelled.
        let completed = crate::models::Job::new(run.id, "completed-target".to_string());
        JobQueries::create(&pool, &completed).await.unwrap();
        JobQueries::update_status(&pool, completed.id, "succeeded")
            .await
            .unwrap();
        JobQueries::cancel(&pool, completed.id, r#"{"reason":"late"}"#)
            .await
            .unwrap();
        let stored = JobQueries::get(&pool, completed.id).await.unwrap().unwrap();
        assert_eq!(stored.status, "succeeded");

        // Cancelling a job that does not exist is a not-found, not a lie.
        let missing = JobQueries::cancel(&pool, JobId::new(), "{}").await;
        assert!(missing.is_err());
    }

    #[tokio::test]
    async fn test_activate_pipeline_and_create_run_is_atomic() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "atomic-owner".to_string(),
            "atomic-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "atomic-repo".to_string(),
            owner.id,
            "/git/atomic-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let first = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({"version": 1}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &first).await.unwrap();

        // Push 2 retires push 1's version and lands its own in one step.
        let second = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({"version": 2}),
            created_at: Utc::now(),
            active: true,
        };
        let run =
            crate::models::PipelineRun::new(second.id, repo.id, "push".to_string(), "1".repeat(40));
        let mut started = run.clone();
        started.start();
        PipelineQueries::activate_pipeline_and_create_run(&pool, &second, &started)
            .await
            .unwrap();

        assert_eq!(
            PipelineQueries::count_active(&pool, repo.id, "ci")
                .await
                .unwrap(),
            1,
            "exactly one active version survives the swap"
        );
        let stored_run = PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .expect("run persisted in the same transaction");
        assert_eq!(stored_run.status, "running");
        assert!(stored_run.started_at.is_some());
    }

    #[tokio::test]
    async fn test_pipeline_version_retention_prunes_runless_keeps_run_bearing() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "retention-owner".to_string(),
            "retention-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "retention-repo".to_string(),
            owner.id,
            "/git/retention-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let mk = |name: &str, created_at: DateTime<Utc>| crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: name.to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({"v": created_at.timestamp()}),
            created_at,
            active: true,
        };

        // PIPELINE_VERSION_RETENTION run-less versions, oldest first, then
        // one run-bearing version old enough to be pruned if retention
        // ignored run references. Each seed retires its predecessor (the
        // partial UNIQUE index admits one active version per (repo, name);
        // a plain create inserts active = 1).
        let mut runless_ids = Vec::new();
        for i in 0..(PIPELINE_VERSION_RETENTION as i64) {
            let pipeline = mk("ci", Utc::now() - chrono::Duration::hours(i + 2));
            runless_ids.push(pipeline.id);
            if i > 0 {
                sqlx::query(
                    "UPDATE pipelines SET active = 0 WHERE repo_id = ? AND name = ? AND active = 1",
                )
                .bind(repo.id.to_string())
                .bind("ci")
                .execute(pool.pool())
                .await
                .unwrap();
            }
            PipelineQueries::create(&pool, &pipeline).await.unwrap();
        }
        sqlx::query(
            "UPDATE pipelines SET active = 0 WHERE repo_id = ? AND name = ? AND active = 1",
        )
        .bind(repo.id.to_string())
        .bind("ci")
        .execute(pool.pool())
        .await
        .unwrap();
        let run_bearing = mk("ci", Utc::now() - chrono::Duration::hours(1));
        PipelineQueries::create(&pool, &run_bearing).await.unwrap();
        let historic_run = crate::models::PipelineRun::new(
            run_bearing.id,
            repo.id,
            "push".to_string(),
            "2".repeat(40),
        );
        PipelineRunQueries::create(&pool, &historic_run)
            .await
            .unwrap();

        // New push: retires the active version, inserts the new one, and
        // prunes run-less versions beyond retention — but never the
        // run-bearing one, though it is older than half the survivors.
        let latest = mk("ci", Utc::now());
        let run =
            crate::models::PipelineRun::new(latest.id, repo.id, "push".to_string(), "3".repeat(40));
        PipelineQueries::activate_pipeline_and_create_run(&pool, &latest, &run)
            .await
            .unwrap();

        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pipelines WHERE repo_id = ? AND name = 'ci'")
                .bind(repo.id.to_string())
                .fetch_one(pool.pool())
                .await
                .unwrap();
        // 12 rows before the sweep (11 seeds + the new version): retention
        // keeps the 10 newest by created_at — the new version, the
        // run-bearing seed (1h old, newer than every run-less seed) and the
        // 8 newest run-less seeds — and prunes the 2 oldest run-less ones.
        // The run-bearing row survives regardless: even when it ages out of
        // the retention window, its run reference protects it.
        assert_eq!(total, i64::from(PIPELINE_VERSION_RETENTION));
        // runless_ids[i] is (i+2) hours old: index 9 is the oldest.
        for id in &runless_ids[8..] {
            assert!(
                PipelineQueries::get(&pool, *id).await.unwrap().is_none(),
                "oldest run-less versions are pruned"
            );
        }
        assert!(
            PipelineQueries::get(&pool, runless_ids[7])
                .await
                .unwrap()
                .is_some(),
            "newest pruned boundary neighbor survives"
        );
        assert!(
            PipelineQueries::get(&pool, run_bearing.id)
                .await
                .unwrap()
                .is_some(),
            "run-bearing version is never deleted"
        );
        assert!(
            PipelineRunQueries::get(&pool, historic_run.id)
                .await
                .unwrap()
                .is_some(),
            "run history is untouched by the retention sweep"
        );
    }

    #[tokio::test]
    async fn test_trigger_request_dedup_lifecycle() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "trigger-owner".to_string(),
            "trigger-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "trigger-repo".to_string(),
            owner.id,
            "/git/trigger-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let request = crate::models::PipelineTriggerRequest::new(
            repo.id,
            "refs/heads/main".to_string(),
            "0".repeat(40),
            "a".repeat(40),
        );
        let (created, was_new) = TriggerRequestQueries::create_or_existing(&pool, &request)
            .await
            .unwrap();
        assert!(was_new);

        // A racing trigger for the same commit dedups onto the same row.
        let duplicate = crate::models::PipelineTriggerRequest::new(
            repo.id,
            "refs/heads/other".to_string(),
            "0".repeat(40),
            "a".repeat(40),
        );
        let (existing, was_new) = TriggerRequestQueries::create_or_existing(&pool, &duplicate)
            .await
            .unwrap();
        assert!(!was_new);
        assert_eq!(existing.id, created.id);

        // Lifecycle: pickup counts an attempt, completion records the run.
        TriggerRequestQueries::mark_processing(&pool, created.id)
            .await
            .unwrap();
        let run_id = PipelineRunId::new();
        TriggerRequestQueries::mark_completed(&pool, created.id, run_id)
            .await
            .unwrap();
        let finished = TriggerRequestQueries::get(&pool, created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, "completed");
        assert_eq!(
            finished.run_id.map(|id| id.to_string()),
            Some(run_id.to_string())
        );
        assert_eq!(finished.attempts, 1);

        // A completed row no longer dedups: an explicit re-trigger of the
        // same commit mints a fresh request.
        let (_, was_new) = TriggerRequestQueries::create_or_existing(&pool, &duplicate)
            .await
            .unwrap();
        assert!(was_new);
    }

    /// G1: an explicit pipeline trigger is part of the dedup key. Two
    /// pipelines on one commit must both get their own trigger request —
    /// keying on (repo, hash) alone made the second one dedup onto the
    /// first's row, so it never ran.
    #[tokio::test]
    async fn test_trigger_request_dedup_is_scoped_per_pipeline() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "pipeline-owner".to_string(),
            "pipeline-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "pipeline-repo".to_string(),
            owner.id,
            "/git/pipeline-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let first_pipeline = gitforge_common::PipelineId::new();
        let second_pipeline = gitforge_common::PipelineId::new();

        let mut first = crate::models::PipelineTriggerRequest::new(
            repo.id,
            "refs/heads/main".to_string(),
            "0".repeat(40),
            "b".repeat(40),
        );
        first.pipeline_id = Some(first_pipeline);
        let (first_row, was_new) = TriggerRequestQueries::create_or_existing(&pool, &first)
            .await
            .unwrap();
        assert!(was_new);
        assert_eq!(first_row.pipeline_id, Some(first_pipeline));

        // The same pipeline on the same commit dedups onto its own row.
        let mut same_pipeline = crate::models::PipelineTriggerRequest::new(
            repo.id,
            "refs/heads/main".to_string(),
            "0".repeat(40),
            "b".repeat(40),
        );
        same_pipeline.pipeline_id = Some(first_pipeline);
        let (deduped, was_new) = TriggerRequestQueries::create_or_existing(&pool, &same_pipeline)
            .await
            .unwrap();
        assert!(!was_new);
        assert_eq!(deduped.id, first_row.id);

        // A different pipeline on the same commit gets its own row: the
        // second pipeline must be able to run on that commit too.
        let mut second = crate::models::PipelineTriggerRequest::new(
            repo.id,
            "refs/heads/main".to_string(),
            "0".repeat(40),
            "b".repeat(40),
        );
        second.pipeline_id = Some(second_pipeline);
        let (second_row, was_new) = TriggerRequestQueries::create_or_existing(&pool, &second)
            .await
            .unwrap();
        assert!(was_new, "a second pipeline must not dedup onto the first");
        assert_ne!(second_row.id, first_row.id);
        assert_eq!(second_row.pipeline_id, Some(second_pipeline));
    }

    #[tokio::test]
    async fn test_supersede_stale_runs_cancels_older_branch_runs() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "supersede-owner".to_string(),
            "supersede-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "supersede-repo".to_string(),
            owner.id,
            "/git/supersede-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();

        // Older queued run on the same branch, with a pending and a queued
        // job plus one already-running job.
        let mut stale = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "a".repeat(40),
        );
        stale.created_at = Utc::now() - chrono::Duration::hours(1);
        stale.ref_name = Some("refs/heads/main".to_string());
        PipelineRunQueries::create(&pool, &stale).await.unwrap();
        let stale_pending = crate::models::Job::new(stale.id, "stale-pending".to_string());
        JobQueries::create(&pool, &stale_pending).await.unwrap();
        let stale_running = crate::models::Job::new(stale.id, "stale-running".to_string());
        JobQueries::create(&pool, &stale_running).await.unwrap();
        JobQueries::update_status(&pool, stale_running.id, "running")
            .await
            .unwrap();

        // A succeeded run on the same branch must be untouched (history).
        let mut done = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "b".repeat(40),
        );
        done.created_at = Utc::now() - chrono::Duration::hours(2);
        PipelineRunQueries::create(&pool, &done).await.unwrap();
        PipelineRunQueries::update_status(&pool, done.id, "succeeded")
            .await
            .unwrap();

        // A queued run on a DIFFERENT pipeline must be untouched.
        let other_pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "docs".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &other_pipeline)
            .await
            .unwrap();
        let mut other = crate::models::PipelineRun::new(
            other_pipeline.id,
            repo.id,
            "push".to_string(),
            "c".repeat(40),
        );
        other.created_at = Utc::now() - chrono::Duration::hours(1);
        other.ref_name = Some("refs/heads/main".to_string());
        PipelineRunQueries::create(&pool, &other).await.unwrap();

        // The new run (the winner).
        let mut fresh = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "d".repeat(40),
        );
        fresh.created_at = Utc::now();
        fresh.ref_name = Some("refs/heads/main".to_string());
        PipelineRunQueries::create(&pool, &fresh).await.unwrap();

        // A queued run on the SAME pipeline but a DIFFERENT branch must be
        // untouched — supersede is per (repo, ref, pipeline).
        let mut cross_ref = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "e".repeat(40),
        );
        cross_ref.created_at = Utc::now() - chrono::Duration::hours(1);
        cross_ref.ref_name = Some("refs/heads/feature".to_string());
        PipelineRunQueries::create(&pool, &cross_ref).await.unwrap();

        let superseded = PipelineQueries::supersede_stale_runs(
            &pool,
            repo.id,
            "refs/heads/main",
            pipeline.id,
            fresh.id,
        )
        .await
        .unwrap();
        assert_eq!(superseded, 1, "only the stale ci run is superseded");

        let stale_row = PipelineRunQueries::get(&pool, stale.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stale_row.status, "cancelled");
        assert_eq!(
            stale_row.error.as_deref(),
            Some("superseded by a newer push")
        );
        assert!(stale_row.finished_at.is_some());

        // Pending/queued jobs of the stale run are cancelled; the already
        // running job belongs to the runner lifecycle and is left alone.
        let pending_row = JobQueries::get(&pool, stale_pending.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pending_row.status, "cancelled");
        let running_row = JobQueries::get(&pool, stale_running.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running_row.status, "running");

        let cross_ref_row = PipelineRunQueries::get(&pool, cross_ref.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            cross_ref_row.status, "pending",
            "a queued run on another branch is not superseded"
        );

        let done_row = PipelineRunQueries::get(&pool, done.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_row.status, "succeeded", "history is untouched");
        let other_row = PipelineRunQueries::get(&pool, other.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            other_row.status, "pending",
            "a different pipeline's run is untouched"
        );
    }

    // The push base and the ref name must survive the durable write. The
    // `jobs` table has no env column, so the run row is the only durable
    // carrier of the base: without it a restarted control plane cannot
    // re-publish the base to the run's jobs.
    #[tokio::test]
    async fn test_activate_pipeline_and_create_run_persists_ref_name_and_push_base() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "push-base-owner".to_string(),
            "push-base-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "push-base-repo".to_string(),
            owner.id,
            "/git/push-base-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        let mut run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "b".repeat(40),
        );
        run.ref_name = Some("refs/heads/main".to_string());
        let base = "a".repeat(40);
        run.push_base_sha = Some(base.clone());

        PipelineQueries::activate_pipeline_and_create_run(&pool, &pipeline, &run)
            .await
            .unwrap();

        let stored = PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .expect("run row");
        assert_eq!(stored.ref_name.as_deref(), Some("refs/heads/main"));
        assert_eq!(stored.push_base_sha.as_deref(), Some(base.as_str()));
    }

    // Regression: the push path writes its run through
    // `activate_pipeline_and_create_run`, and that INSERT used to drop
    // `ref_name`. The supersede filter is `AND ref_name = ?`, so a NULL
    // ref_name made the documented "newest-SHA-wins" pass a no-op for every
    // push run: an older queued run on the same branch was never cancelled.
    //
    // The shape here is the production one: every push mints a fresh
    // pipeline version row, so the two runs carry different `pipeline_id`s
    // even though they are the same pipeline. Matching on the version row
    // id could never reach the previous push's run.
    #[tokio::test]
    async fn test_supersede_stale_runs_cancels_an_older_run_created_by_the_push_path() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "supersede-push-owner".to_string(),
            "supersede-push-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "supersede-push-repo".to_string(),
            owner.id,
            "/git/supersede-push-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };

        // The older run is created exactly the way a push creates it: its
        // own pipeline version row, carrying the pre-push base.
        let mut older = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "a".repeat(40),
        );
        older.created_at = Utc::now() - chrono::Duration::hours(1);
        older.ref_name = Some("refs/heads/main".to_string());
        older.push_base_sha = Some("c".repeat(40));
        PipelineQueries::activate_pipeline_and_create_run(&pool, &pipeline, &older)
            .await
            .unwrap();

        // The newer push mints its own pipeline version row for the same
        // (repo, name) — the version-row id differs, the pipeline does not.
        let newer_pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        let mut newer = crate::models::PipelineRun::new(
            newer_pipeline.id,
            repo.id,
            "push".to_string(),
            "b".repeat(40),
        );
        newer.created_at = Utc::now();
        newer.ref_name = Some("refs/heads/main".to_string());
        PipelineQueries::activate_pipeline_and_create_run(&pool, &newer_pipeline, &newer)
            .await
            .unwrap();
        assert_ne!(
            newer_pipeline.id, pipeline.id,
            "consecutive pushes must carry different pipeline version row ids"
        );

        let superseded = PipelineQueries::supersede_stale_runs(
            &pool,
            repo.id,
            "refs/heads/main",
            newer_pipeline.id,
            newer.id,
        )
        .await
        .unwrap();
        assert_eq!(
            superseded, 1,
            "an older queued push run on the same ref must be superseded"
        );

        let older_row = PipelineRunQueries::get(&pool, older.id)
            .await
            .unwrap()
            .expect("older run row");
        assert_eq!(older_row.status, "cancelled");
        assert_eq!(
            older_row.error.as_deref(),
            Some("superseded by a newer push")
        );
        assert_eq!(older_row.ref_name.as_deref(), Some("refs/heads/main"));
    }

    // A repo can hold a manual-triggered pipeline and a push-triggered
    // pipeline under the same name (they alternate which version is
    // active). A push must not cancel the manual pipeline's queued runs:
    // the supersede scope is the pipeline's identity — its name AND
    // trigger type — not the name alone.
    #[tokio::test]
    async fn test_supersede_stale_runs_leaves_a_same_named_manual_pipeline_alone() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "supersede-manual-owner".to_string(),
            "supersede-manual-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "supersede-manual-repo".to_string(),
            owner.id,
            "/git/supersede-manual-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let manual_pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "manual".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &manual_pipeline)
            .await
            .unwrap();

        let mut manual = crate::models::PipelineRun::new(
            manual_pipeline.id,
            repo.id,
            "webhook".to_string(),
            "a".repeat(40),
        );
        manual.created_at = Utc::now() - chrono::Duration::hours(1);
        manual.ref_name = Some("refs/heads/main".to_string());
        PipelineRunQueries::create(&pool, &manual).await.unwrap();

        // The push activates its own version row for the same (repo, name)
        // and retires the manual one — exactly what the push path does.
        let push_pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        let mut pushed = crate::models::PipelineRun::new(
            push_pipeline.id,
            repo.id,
            "push".to_string(),
            "b".repeat(40),
        );
        pushed.created_at = Utc::now();
        pushed.ref_name = Some("refs/heads/main".to_string());
        PipelineQueries::activate_pipeline_and_create_run(&pool, &push_pipeline, &pushed)
            .await
            .unwrap();

        let superseded = PipelineQueries::supersede_stale_runs(
            &pool,
            repo.id,
            "refs/heads/main",
            push_pipeline.id,
            pushed.id,
        )
        .await
        .unwrap();
        assert_eq!(
            superseded, 0,
            "a push must not cancel a manual pipeline's run"
        );

        let manual_row = PipelineRunQueries::get(&pool, manual.id)
            .await
            .unwrap()
            .expect("manual run row");
        assert_eq!(
            manual_row.status, "pending",
            "the manual pipeline's run is untouched"
        );
    }

    #[tokio::test]
    async fn test_trigger_request_requeue_stale_and_terminal_failure() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let owner = crate::models::User::new(
            "requeue-owner".to_string(),
            "requeue-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "requeue-repo".to_string(),
            owner.id,
            "/git/requeue-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        // A request whose consumer died mid-processing (row stuck in
        // `processing`, updated_at in the past) is demoted back to pending.
        let stuck = crate::models::PipelineTriggerRequest::new(
            repo.id,
            "refs/heads/main".to_string(),
            "0".repeat(40),
            "b".repeat(40),
        );
        let (stuck, _) = TriggerRequestQueries::create_or_existing(&pool, &stuck)
            .await
            .unwrap();
        TriggerRequestQueries::mark_processing(&pool, stuck.id)
            .await
            .unwrap();
        sqlx::query("UPDATE pipeline_trigger_requests SET updated_at = ? WHERE id = ?")
            .bind((Utc::now() - chrono::Duration::minutes(10)).to_rfc3339())
            .bind(stuck.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();

        let requeued = TriggerRequestQueries::requeue_stale(
            &pool,
            chrono::Duration::minutes(5),
            chrono::Duration::minutes(5),
        )
        .await
        .unwrap();
        assert_eq!(requeued.len(), 1);
        assert_eq!(requeued[0].id, stuck.id);
        assert_eq!(requeued[0].status, "pending");

        // A fresh row inside the cutoffs is not touched.
        let fresh = crate::models::PipelineTriggerRequest::new(
            repo.id,
            "refs/heads/dev".to_string(),
            "0".repeat(40),
            "c".repeat(40),
        );
        let (fresh, _) = TriggerRequestQueries::create_or_existing(&pool, &fresh)
            .await
            .unwrap();
        let requeued = TriggerRequestQueries::requeue_stale(
            &pool,
            chrono::Duration::minutes(5),
            chrono::Duration::minutes(5),
        )
        .await
        .unwrap();
        assert!(requeued.iter().all(|request| request.id != fresh.id));

        // Terminal failure is visible and final.
        TriggerRequestQueries::mark_failed(&pool, fresh.id, "invalid .gitforce.yml", None)
            .await
            .unwrap();
        let failed = TriggerRequestQueries::list_failed(&pool, 10).await.unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].id, fresh.id);
        assert_eq!(failed[0].error.as_deref(), Some("invalid .gitforce.yml"));
    }

    #[tokio::test]
    async fn test_repo_queries() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        // Create user first (repository has FK to owner)
        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "test-repo".to_string(),
            user.id,
            "/git/test-repo".to_string(),
        );

        // Create
        RepoQueries::create(&pool, &repo).await.unwrap();

        // Get
        let found = RepoQueries::get(&pool, repo.id).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "test-repo");

        // List by owner
        let repos = RepoQueries::list_by_owner(&pool, user.id).await.unwrap();
        assert_eq!(repos.len(), 1);

        // List all
        let all_repos = RepoQueries::list(&pool).await.unwrap();
        assert_eq!(all_repos.len(), 1);

        // Delete
        RepoQueries::delete(&pool, repo.id).await.unwrap();
        let found = RepoQueries::get(&pool, repo.id).await.unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn test_repo_policy_roundtrip() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "policy-owner".to_string(),
            "policy-owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "policy-repo".to_string(),
            user.id,
            "/git/policy-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        // Fresh repositories ship with no ref-update policy so existing
        // push flows are unchanged until an operator opts in (#240).
        let found = RepoQueries::get(&pool, repo.id).await.unwrap().unwrap();
        assert!(found.required_checks.is_empty());
        assert!(!found.deny_non_fast_forward);

        RepoQueries::update_policy(
            &pool,
            repo.id,
            &["ci".to_string(), "gates-and-release".to_string()],
            true,
        )
        .await
        .unwrap();

        let found = RepoQueries::get(&pool, repo.id).await.unwrap().unwrap();
        assert_eq!(found.required_checks, vec!["ci", "gates-and-release"]);
        assert!(found.deny_non_fast_forward);
        assert!(found.has_required_checks());

        // Clearing the policy round-trips too.
        RepoQueries::update_policy(&pool, repo.id, &[], false)
            .await
            .unwrap();
        let found = RepoQueries::get(&pool, repo.id).await.unwrap().unwrap();
        assert!(found.required_checks.is_empty());
        assert!(!found.deny_non_fast_forward);

        // Policy updates for an unknown repository are an error, not a no-op.
        assert!(RepoQueries::update_policy(&pool, RepoId::new(), &[], false)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_list_commit_statuses_for_ref_policy() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "status-owner".to_string(),
            "status-owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "status-repo".to_string(),
            user.id,
            "/git/status-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let ci = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &ci).await.unwrap();
        let release = crate::models::Pipeline {
            id: PipelineId::new(),
            name: "gates-and-release".to_string(),
            ..ci.clone()
        };
        PipelineQueries::create(&pool, &release).await.unwrap();

        // Two ci runs on the same commit; the older one is backdated so the
        // "latest run wins" rule is exercised deterministically.
        let old_run = crate::models::PipelineRun::new(
            ci.id,
            repo.id,
            "push".to_string(),
            "ABCDEF1234".to_string(),
        );
        PipelineRunQueries::create(&pool, &old_run).await.unwrap();
        PipelineRunQueries::update_status(&pool, old_run.id, "failed")
            .await
            .unwrap();
        let newer_run = crate::models::PipelineRun::new(
            ci.id,
            repo.id,
            "push".to_string(),
            "abcdef1234".to_string(),
        );
        PipelineRunQueries::create(&pool, &newer_run).await.unwrap();
        PipelineRunQueries::update_status(&pool, newer_run.id, "succeeded")
            .await
            .unwrap();
        sqlx::query("UPDATE pipeline_runs SET created_at = ? WHERE id = ?")
            .bind((chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339())
            .bind(old_run.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();

        let release_run = crate::models::PipelineRun::new(
            release.id,
            repo.id,
            "push".to_string(),
            "abcdef1234".to_string(),
        );
        // PipelineRun::new starts pending — the release gate has not run yet.
        assert_eq!(release_run.status, "pending");
        PipelineRunQueries::create(&pool, &release_run)
            .await
            .unwrap();

        // Hash match is case-insensitive: the push path and historical rows
        // may disagree about hex case.
        let statuses = PipelineRunQueries::list_commit_statuses(&pool, repo.id, "AbCdEf1234")
            .await
            .unwrap();
        assert_eq!(statuses.len(), 3);

        let checks = evaluate_required_checks(
            &[
                "ci".to_string(),
                "gates-and-release".to_string(),
                "docs".to_string(),
            ],
            &statuses,
        );
        assert_eq!(checks.len(), 3);
        let ci_check = checks.iter().find(|c| c.check == "ci").unwrap();
        assert_eq!(ci_check.status.as_deref(), Some("succeeded"));
        assert!(ci_check.is_green());
        let release_check = checks
            .iter()
            .find(|c| c.check == "gates-and-release")
            .unwrap();
        assert_eq!(release_check.status.as_deref(), Some("pending"));
        assert!(!release_check.is_green());
        let missing = checks.iter().find(|c| c.check == "docs").unwrap();
        assert_eq!(missing.status, None);
        assert!(!missing.is_green());
        assert!(!required_checks_satisfied(&checks));

        // A commit with no runs yields no statuses and a failing gate.
        let none = PipelineRunQueries::list_commit_statuses(&pool, repo.id, &"0".repeat(40))
            .await
            .unwrap();
        assert!(none.is_empty());
        assert!(!required_checks_satisfied(&evaluate_required_checks(
            &["ci".to_string()],
            &none
        )));
    }

    #[test]
    fn test_required_checks_satisfied_rules() {
        let green = |check: &str| RequiredCheckStatus {
            check: check.to_string(),
            status: Some("succeeded".to_string()),
        };
        let red = |check: &str, status: &str| RequiredCheckStatus {
            check: check.to_string(),
            status: Some(status.to_string()),
        };

        // No policy configured: nothing blocks.
        assert!(required_checks_satisfied(&[]));
        assert!(required_checks_satisfied(&[green("ci")]));
        for status in ["pending", "running", "failed", "cancelled", "timed_out"] {
            assert!(!required_checks_satisfied(&[red("ci", status)]));
        }

        // Latest run wins: an older red run behind a newer green one must not
        // fail the gate (list_commit_statuses orders latest-first, and the
        // aggregator ignores duplicates after the first).
        let statuses = [
            CommitRunStatus {
                pipeline: "ci".to_string(),
                status: Some("succeeded".to_string()),
            },
            CommitRunStatus {
                pipeline: "ci".to_string(),
                status: Some("failed".to_string()),
            },
        ];
        let checks = evaluate_required_checks(&["ci".to_string()], &statuses);
        assert!(checks[0].is_green());
        assert!(required_checks_satisfied(&checks));
    }

    #[tokio::test]
    async fn test_user_queries() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "testuser".to_string(),
            "test@example.com".to_string(),
            "hash".to_string(),
        );

        // Create
        UserQueries::create(&pool, &user).await.unwrap();

        // Get by ID
        let found = UserQueries::get(&pool, user.id).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().username, "testuser");

        // Get by username
        let found = UserQueries::get_by_username(&pool, "testuser")
            .await
            .unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().email, "test@example.com");

        // Not found
        let found = UserQueries::get_by_username(&pool, "nonexistent")
            .await
            .unwrap();
        assert!(found.is_none());

        // List all
        let all_users = UserQueries::list(&pool).await.unwrap();
        assert_eq!(all_users.len(), 1);

        sqlx::query("UPDATE users SET created_at = ? WHERE id = ?")
            .bind("2026-08-29 03:40:39")
            .bind(user.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(UserQueries::get(&pool, user.id).await.is_err());
        assert!(UserQueries::list(&pool).await.is_err());
    }

    #[tokio::test]
    async fn test_runner_queries() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let runner = crate::models::Runner::new(
            "test-runner".to_string(),
            crate::models::RunnerType::Docker,
            2,
        );

        // Create
        RunnerQueries::create(&pool, &runner).await.unwrap();

        // Get
        let found = RunnerQueries::get(&pool, runner.id).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "test-runner");

        // List
        let runners = RunnerQueries::list(&pool).await.unwrap();
        assert_eq!(runners.len(), 1);

        // Heartbeat
        RunnerQueries::heartbeat(&pool, runner.id).await.unwrap();

        // Update status
        RunnerQueries::update_status(&pool, runner.id, "offline")
            .await
            .unwrap();
        let found = RunnerQueries::get(&pool, runner.id).await.unwrap();
        assert_eq!(found.unwrap().status, "offline");

        let user = crate::models::User::new(
            "runner-owner".to_string(),
            "runner-owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "runner-repo".to_string(),
            user.id,
            "/git/runner-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "runner-pipeline".to_string(),
            trigger_type: "manual".to_string(),
            config: serde_json::json!({}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            user.username.clone(),
            "runner-commit".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();
        let job = crate::models::Job::new(run.id, "runner-job".to_string());
        JobQueries::create(&pool, &job).await.unwrap();
        JobQueries::assign(&pool, job.id, runner.id).await.unwrap();
        assert_eq!(
            RunnerQueries::retire_if_idle(&pool, runner.id)
                .await
                .unwrap(),
            RunnerRetirement::ActiveJobs(1)
        );
        JobQueries::complete(&pool, job.id, "succeeded", "{}")
            .await
            .unwrap();

        assert_eq!(
            RunnerQueries::retire_if_idle(&pool, runner.id)
                .await
                .unwrap(),
            RunnerRetirement::Retired
        );
        assert_eq!(
            RunnerQueries::get(&pool, runner.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "retired"
        );
        assert_eq!(
            RunnerQueries::retire_if_idle(&pool, runner.id)
                .await
                .unwrap(),
            RunnerRetirement::AlreadyRetired
        );
        assert_eq!(
            RunnerQueries::retire_if_idle(&pool, RunnerId::new())
                .await
                .unwrap(),
            RunnerRetirement::NotFound
        );
    }

    #[tokio::test]
    async fn test_runner_registration_refreshes_existing_name() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let mut first = crate::models::Runner::new(
            "stable-runner".to_string(),
            crate::models::RunnerType::Docker,
            2,
        );
        first.storage_domain = "shared-nas".to_string();
        let (registered, outcome) = RunnerQueries::register_or_refresh(&pool, &first)
            .await
            .unwrap();
        assert_eq!(outcome, RunnerRegistration::Created);

        let mut restarted = crate::models::Runner::new(
            "stable-runner".to_string(),
            crate::models::RunnerType::Docker,
            4,
        );
        restarted.storage_domain = "fedora-local-nvme".to_string();
        restarted.set_busy();
        let (refreshed, outcome) = RunnerQueries::register_or_refresh(&pool, &restarted)
            .await
            .unwrap();
        assert_eq!(outcome, RunnerRegistration::Refreshed);

        assert_eq!(refreshed.id, registered.id);
        assert_eq!(refreshed.capacity, 4);
        assert_eq!(refreshed.status, "busy");
        assert_eq!(refreshed.storage_domain, "fedora-local-nvme");
        assert_eq!(RunnerQueries::list(&pool).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn runner_pause_requeues_unstarted_work_and_fences_assignment_and_start() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let run_id = PipelineRunId::new();
        seed_run(&pool, run_id).await;
        let runner = crate::models::Runner::new(
            "pause-contract-runner".to_string(),
            crate::models::RunnerType::Docker,
            2,
        );
        RunnerQueries::create(&pool, &runner).await.unwrap();

        let running = crate::models::Job::new(run_id, "already-running".to_string());
        JobQueries::create(&pool, &running).await.unwrap();
        JobQueries::update_status(&pool, running.id, "queued")
            .await
            .unwrap();
        assert!(
            JobQueries::assign_with_lease(&pool, running.id, runner.id, "running-lease")
                .await
                .unwrap()
        );
        assert!(
            JobQueries::start_with_lease(&pool, running.id, runner.id, "running-lease")
                .await
                .unwrap()
        );

        let assigned = crate::models::Job::new(run_id, "not-started".to_string());
        JobQueries::create(&pool, &assigned).await.unwrap();
        JobQueries::update_status(&pool, assigned.id, "queued")
            .await
            .unwrap();
        assert!(
            JobQueries::assign_with_lease(&pool, assigned.id, runner.id, "assigned-lease")
                .await
                .unwrap()
        );

        assert_eq!(
            RunnerQueries::set_paused(&pool, runner.id, true)
                .await
                .unwrap(),
            Some((1, 1))
        );
        let persisted_runner = RunnerQueries::get(&pool, runner.id).await.unwrap().unwrap();
        assert!(persisted_runner.paused);
        assert_eq!(persisted_runner.pause_generation, 1);
        assert!(RunnerQueries::list_online(&pool).await.unwrap().is_empty());

        assert!(RunnerQueries::record_drain_receipt(
            &pool,
            runner.id,
            1,
            &[],
            &["container-still-running".to_string()],
        )
        .await
        .unwrap());
        let receipt = RunnerQueries::drain_receipt(&pool, runner.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.generation, 1);
        assert_eq!(receipt.active_job_ids, Vec::<String>::new());
        assert_eq!(receipt.owned_container_ids, ["container-still-running"]);
        assert!(
            !RunnerQueries::record_drain_receipt(&pool, runner.id, 2, &[], &[],)
                .await
                .unwrap()
        );

        let requeued = JobQueries::get(&pool, assigned.id).await.unwrap().unwrap();
        assert_eq!(requeued.status, "queued");
        assert_eq!(requeued.runner_id, None);
        assert_eq!(requeued.deferred_reason.as_deref(), Some("runner_paused"));
        let still_running = JobQueries::get(&pool, running.id).await.unwrap().unwrap();
        assert_eq!(still_running.status, "running");
        assert!(
            !JobQueries::start_with_lease(&pool, assigned.id, runner.id, "assigned-lease")
                .await
                .unwrap()
        );

        let mut restarted = crate::models::Runner::new(
            "pause-contract-runner".to_string(),
            crate::models::RunnerType::Docker,
            2,
        );
        restarted.status = "online".to_string();
        let (refreshed, _) = RunnerQueries::register_or_refresh(&pool, &restarted)
            .await
            .unwrap();
        assert!(
            refreshed.paused,
            "registration must not clear operator pause"
        );

        assert_eq!(
            RunnerQueries::set_paused(&pool, runner.id, false)
                .await
                .unwrap(),
            Some((0, 1))
        );
        let resumed = RunnerQueries::get(&pool, runner.id).await.unwrap().unwrap();
        assert!(!resumed.paused);
        assert_eq!(resumed.pause_generation, 1);
        assert!(RunnerQueries::drain_receipt(&pool, runner.id)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            RunnerQueries::set_paused(&pool, runner.id, true)
                .await
                .unwrap(),
            Some((0, 1))
        );
        assert_eq!(
            RunnerQueries::get(&pool, runner.id)
                .await
                .unwrap()
                .unwrap()
                .pause_generation,
            2
        );
    }

    /// Concurrent registrations of one name must converge on a single row.
    /// The SELECT-then-INSERT race window is closed by the unique index on
    /// runners(name); losers of the insert race fall through to the refresh
    /// path, so every caller succeeds and the registry stays honest.
    #[tokio::test]
    async fn test_runner_registration_converges_under_concurrency() {
        let pool = std::sync::Arc::new(Pool::memory().await.unwrap());
        pool.migrate().await.unwrap();

        let mut handles = Vec::new();
        for attempt in 0..8 {
            let pool = pool.clone();
            handles.push(tokio::spawn(async move {
                let runner = crate::models::Runner::new(
                    "shared-runner".to_string(),
                    crate::models::RunnerType::Docker,
                    attempt + 1,
                );
                RunnerQueries::register_or_refresh(&pool, &runner).await
            }));
        }

        let mut ids = std::collections::HashSet::new();
        for handle in handles {
            let (runner, _) = handle.await.unwrap().unwrap();
            ids.insert(runner.id);
        }

        assert_eq!(ids.len(), 1, "all registrations must adopt one row");
        assert_eq!(
            RunnerQueries::list(&pool).await.unwrap().len(),
            1,
            "registry must hold exactly one row for the name"
        );
    }

    /// The unique index is the backstop: even a raw duplicate insert is
    /// rejected, and migration renames pre-existing duplicates instead of
    /// dropping their audit records.
    #[tokio::test]
    async fn test_runner_name_unique_index_rejects_duplicates() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let first = crate::models::Runner::new(
            "indexed-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        RunnerQueries::create(&pool, &first).await.unwrap();

        let duplicate = crate::models::Runner::new(
            "indexed-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        let error = RunnerQueries::create(&pool, &duplicate)
            .await
            .expect_err("duplicate name must be rejected by the unique index");
        assert!(
            error.message.contains("UNIQUE constraint failed"),
            "unexpected error: {error}"
        );
    }

    /// Migration must heal databases that accumulated one row per runner
    /// restart before names were unique: the newest row keeps the name and
    /// older duplicates are renamed (audit preserved), then the index holds.
    #[tokio::test]
    async fn test_migration_renames_duplicate_runner_names() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        // Simulate a pre-index database: drop the index, insert duplicates.
        sqlx::query("DROP INDEX idx_runners_name")
            .execute(pool.pool())
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();
        let older = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        for (id, updated) in [
            ("11111111-1111-1111-1111-111111111111", older),
            ("22222222-2222-2222-2222-222222222222", Utc::now()),
        ] {
            sqlx::query(
                "INSERT INTO runners (id, name, runner_type, status, capacity, labels, last_heartbeat, created_at, updated_at) \
                 VALUES (?, 'dup-runner', 'docker', 'offline', 1, '[]', NULL, ?, ?)",
            )
            .bind(id)
            .bind(now.clone())
            .bind(updated.to_rfc3339())
            .execute(pool.pool())
            .await
            .unwrap();
        }

        // Re-running migration deduplicates and recreates the index.
        pool.migrate().await.unwrap();

        let runners = RunnerQueries::list(&pool).await.unwrap();
        assert_eq!(runners.len(), 2, "audit records must be preserved");
        let kept: Vec<_> = runners.iter().filter(|r| r.name == "dup-runner").collect();
        assert_eq!(kept.len(), 1, "newest row keeps the operator-facing name");
        assert_eq!(
            kept[0].id.to_string(),
            "22222222-2222-2222-2222-222222222222"
        );
        let legacy: Vec<_> = runners
            .iter()
            .filter(|r| r.name.contains("-legacy-"))
            .collect();
        assert_eq!(legacy.len(), 1);
        assert!(legacy[0].name.starts_with("dup-runner-legacy-"));

        // The boot after deduplication must not touch the rows again: the
        // migration skips its write entirely when no duplicates remain, so
        // restarts stay read-only under concurrent writer churn.
        pool.migrate().await.unwrap();
        let runners_after = RunnerQueries::list(&pool).await.unwrap();
        let after_names: std::collections::HashSet<_> =
            runners_after.iter().map(|r| r.name.clone()).collect();
        let before_names: std::collections::HashSet<_> =
            runners.iter().map(|r| r.name.clone()).collect();
        assert_eq!(before_names, after_names, "second boot is a no-op");
    }

    #[tokio::test]
    async fn test_pipeline_queries() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        // Create user first
        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "test-repo".to_string(),
            user.id,
            "/git/test-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Test Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };

        // Create
        PipelineQueries::create(&pool, &pipeline).await.unwrap();

        // Get
        let found = PipelineQueries::get(&pool, pipeline.id).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "Test Pipeline");

        // List by repo
        let pipelines = PipelineQueries::list_by_repo(&pool, repo.id).await.unwrap();
        assert_eq!(pipelines.len(), 1);

        // List all
        let all_pipelines = PipelineQueries::list(&pool).await.unwrap();
        assert_eq!(all_pipelines.len(), 1);
    }

    #[tokio::test]
    async fn test_pipeline_list_rejects_malformed_timestamp_without_panicking() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "malformed-repo".to_string(),
            user.id,
            "/git/malformed-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        sqlx::query(
            "INSERT INTO pipelines (id, repo_id, name, trigger_type, config, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(PipelineId::new().to_string())
        .bind(repo.id.to_string())
        .bind("malformed")
        .bind("push")
        .bind("{}")
        .bind("2026-08-29 03:40:39")
        .execute(pool.pool())
        .await
        .unwrap();

        assert!(PipelineQueries::list_by_repo(&pool, repo.id).await.is_err());
    }

    #[tokio::test]
    async fn test_pipeline_run_queries() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        // Create user first
        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "test-repo".to_string(),
            user.id,
            "/git/test-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Test Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();

        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "abc123".to_string(),
        );

        // Create
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        // Get
        let found = PipelineRunQueries::get(&pool, run.id).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().commit_hash, "abc123");

        // Update status
        PipelineRunQueries::update_status(&pool, run.id, "running")
            .await
            .unwrap();
        let found = PipelineRunQueries::get(&pool, run.id).await.unwrap();
        assert_eq!(found.unwrap().status, "running");

        PipelineRunQueries::update_status(&pool, run.id, "succeeded")
            .await
            .unwrap();
        let found = PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.status, "succeeded");
        assert!(found.finished_at.is_some());

        // List by pipeline
        let runs = PipelineRunQueries::list_by_pipeline(&pool, pipeline.id)
            .await
            .unwrap();
        assert_eq!(runs.len(), 1);

        // List all
        let all_runs = PipelineRunQueries::list(&pool).await.unwrap();
        assert_eq!(all_runs.len(), 1);

        sqlx::query("UPDATE pipeline_runs SET created_at = ? WHERE id = ?")
            .bind("2026-08-29 03:40:39")
            .bind(run.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(PipelineRunQueries::get(&pool, run.id).await.is_err());
    }

    #[tokio::test]
    async fn test_list_non_terminal_returns_only_open_runs_oldest_first() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "alice".to_string(),
            "alice@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "test-repo".to_string(),
            user.id,
            "/git/test-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Test Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();

        let open = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "open-sha".to_string(),
        );
        PipelineRunQueries::create(&pool, &open).await.unwrap();

        let closed = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "closed-sha".to_string(),
        );
        PipelineRunQueries::create(&pool, &closed).await.unwrap();
        PipelineRunQueries::update_status(&pool, closed.id, "succeeded")
            .await
            .unwrap();

        // The closed run is filtered out; the open one is returned.
        let open_runs = PipelineRunQueries::list_non_terminal(&pool).await.unwrap();
        assert_eq!(open_runs.len(), 1);
        assert_eq!(open_runs[0].id, open.id);

        // A run that reaches a terminal state leaves the listing.
        PipelineRunQueries::update_status(&pool, open.id, "failed")
            .await
            .unwrap();
        assert!(PipelineRunQueries::list_non_terminal(&pool)
            .await
            .unwrap()
            .is_empty());

        // The listing orders oldest first, so a backlog is drained from
        // the front instead of being re-read in full on every pass.
        let older = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "older-sha".to_string(),
        );
        let newer = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "newer-sha".to_string(),
        );
        PipelineRunQueries::create(&pool, &older).await.unwrap();
        PipelineRunQueries::create(&pool, &newer).await.unwrap();
        sqlx::query("UPDATE pipeline_runs SET created_at = ? WHERE id = ?")
            .bind("2026-01-01T00:00:00+00:00")
            .bind(older.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE pipeline_runs SET created_at = ? WHERE id = ?")
            .bind("2026-06-01T00:00:00+00:00")
            .bind(newer.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();

        let ordered = PipelineRunQueries::list_non_terminal(&pool).await.unwrap();
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0].id, older.id);
        assert_eq!(ordered[1].id, newer.id);
    }

    #[tokio::test]
    async fn test_pipeline_run_failure_reason_persists() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "test-repo".to_string(),
            user.id,
            "/git/test-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Test Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        // A fresh run carries no failure reason.
        let found = PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.error, None);

        // Failing with a reason records it alongside the terminal verdict.
        let reason = "workspace clone exceeded its time budget and was killed";
        PipelineRunQueries::update_status_with_error(&pool, run.id, "failed", Some(reason))
            .await
            .unwrap();
        let found = PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.status, "failed");
        assert_eq!(found.error.as_deref(), Some(reason));
        assert!(found.finished_at.is_some());

        // A reason-less rewrite of the same status never erases the cause.
        PipelineRunQueries::update_status(&pool, run.id, "failed")
            .await
            .unwrap();
        let found = PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.error.as_deref(), Some(reason));

        // The terminal-verdict guard still holds with the error variant.
        PipelineRunQueries::update_status_with_error(&pool, run.id, "succeeded", None)
            .await
            .unwrap();
        let found = PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.status, "failed");
        assert_eq!(found.error.as_deref(), Some(reason));
    }

    #[tokio::test]
    async fn test_job_queries_cancel_unclaimed_for_run() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "test-repo".to_string(),
            user.id,
            "/git/test-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Test Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "push".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        let pending = crate::models::Job::new(run.id, "pending-job".to_string());
        let mut queued = crate::models::Job::new(run.id, "queued-job".to_string());
        queued.status = "queued".to_string();
        let running = crate::models::Job::new(run.id, "running-job".to_string());
        let done = crate::models::Job::new(run.id, "done-job".to_string());
        for job in [&pending, &queued, &running, &done] {
            JobQueries::create(&pool, job).await.unwrap();
        }
        JobQueries::update_status(&pool, running.id, "running")
            .await
            .unwrap();
        JobQueries::update_status(&pool, done.id, "succeeded")
            .await
            .unwrap();

        // Only the runner-untouched rows are swept.
        let swept = JobQueries::cancel_unclaimed_for_run(&pool, run.id)
            .await
            .unwrap();
        assert_eq!(swept, 2);

        let swept_row = JobQueries::get(&pool, pending.id).await.unwrap().unwrap();
        assert_eq!(swept_row.status, "cancelled");
        assert!(swept_row.finished_at.is_some());
        let swept_row = JobQueries::get(&pool, queued.id).await.unwrap().unwrap();
        assert_eq!(swept_row.status, "cancelled");
        let untouched = JobQueries::get(&pool, running.id).await.unwrap().unwrap();
        assert_eq!(untouched.status, "running");
        let untouched = JobQueries::get(&pool, done.id).await.unwrap().unwrap();
        assert_eq!(untouched.status, "succeeded");

        // A second sweep over an already-terminal run is a no-op.
        let swept = JobQueries::cancel_unclaimed_for_run(&pool, run.id)
            .await
            .unwrap();
        assert_eq!(swept, 0);
    }

    #[tokio::test]
    async fn test_job_queries() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        // Create user first
        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "test-repo".to_string(),
            user.id,
            "/git/test-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Test Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();

        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        let job = crate::models::Job::new(run.id, "build".to_string());

        // Create
        JobQueries::create(&pool, &job).await.unwrap();

        // Get
        let found = JobQueries::get(&pool, job.id).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "build");

        JobQueries::set_definition_with_image_and_timeout(
            &pool,
            job.id,
            &["cargo test".to_string()],
            "rust:latest",
            None,
            900,
        )
        .await
        .unwrap();
        let configured = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
        assert_eq!(configured.commands, vec!["cargo test"]);
        assert_eq!(configured.timeout_secs, 900);

        let mut expired = crate::models::Job::new(run.id, "expired".to_string());
        expired.timeout_secs = 5;
        JobQueries::create(&pool, &expired).await.unwrap();
        JobQueries::start(&pool, expired.id).await.unwrap();
        sqlx::query("UPDATE jobs SET started_at = ? WHERE id = ?")
            .bind((Utc::now() - chrono::Duration::seconds(60)).to_rfc3339())
            .bind(expired.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        assert_eq!(JobQueries::reconcile_expired(&pool).await.unwrap(), 1);
        assert_eq!(
            JobQueries::get(&pool, expired.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "timed_out"
        );

        // Update status
        JobQueries::start(&pool, job.id).await.unwrap();
        let found = JobQueries::get(&pool, job.id).await.unwrap();
        assert_eq!(found.unwrap().status, "running");

        // Assign runner
        let runner = crate::models::Runner::new(
            "test-runner".to_string(),
            crate::models::RunnerType::Docker,
            2,
        );
        RunnerQueries::create(&pool, &runner).await.unwrap();
        JobQueries::assign(&pool, job.id, runner.id).await.unwrap();
        JobQueries::cancel(&pool, job.id, r#"{"status":"cancelled"}"#)
            .await
            .unwrap();
        let cancelled = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert!(cancelled.finished_at.is_some());

        // List by run
        let jobs = JobQueries::list_by_run(&pool, run.id).await.unwrap();
        assert_eq!(jobs.len(), 2);

        sqlx::query("UPDATE jobs SET created_at = ? WHERE id = ?")
            .bind("2026-08-29 03:40:39")
            .bind(job.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(JobQueries::get(&pool, job.id).await.is_err());
        assert!(JobQueries::list_by_run(&pool, run.id).await.is_err());
    }

    #[tokio::test]
    async fn test_reconcile_evidence_rows_grades_stranded_rows() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "evidence-repo".to_string(),
            user.id,
            "/git/evidence-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Evidence Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        // Simulate the F21/F23 one-shot-write-loss shape: the completion
        // receipt (finished_at + result_json) persisted while the status and
        // started-at writes were lost, stranding the rows non-terminal. New
        // rows default to `pending`, and the lease write can fail from
        // `assigned` too, so both shapes must be covered.
        let mut succeeded_receipt =
            crate::models::Job::new(run.id, "receipt-succeeded".to_string());
        let mut unknown_receipt = crate::models::Job::new(run.id, "receipt-unknown".to_string());
        let mut garbage_receipt = crate::models::Job::new(run.id, "receipt-garbage".to_string());
        let mut live_queued = crate::models::Job::new(run.id, "still-queued".to_string());
        // GF-01: the scheduler's runner-completion receipt carries
        // `success`, not `status`. Grading only `status` read this row's
        // `success: true` as no verdict at all and failed it closed, so a
        // green job was recorded as failed.
        let mut runner_completion =
            crate::models::Job::new(run.id, "receipt-runner-completion".to_string());
        // A backend failure keeps its class through the receipt: the
        // runner records `outcome`, and the row must not come back as a
        // plain code failure.
        let mut runner_infrastructure =
            crate::models::Job::new(run.id, "receipt-runner-infrastructure".to_string());
        for job in [
            &mut succeeded_receipt,
            &mut unknown_receipt,
            &mut garbage_receipt,
            &mut live_queued,
            &mut runner_completion,
            &mut runner_infrastructure,
        ] {
            JobQueries::create(&pool, job).await.unwrap();
        }
        let runner = crate::models::Runner::new(
            "evidence-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        RunnerQueries::create(&pool, &runner).await.unwrap();
        let assigned_receipt = crate::models::Job::new(run.id, "receipt-assigned".to_string());
        JobQueries::create(&pool, &assigned_receipt).await.unwrap();
        JobQueries::assign(&pool, assigned_receipt.id, runner.id)
            .await
            .unwrap();

        let tear = |job_id: gitforge_common::JobId, receipt: &str| {
            let pool = &pool;
            let job_id = job_id.to_string();
            let receipt = receipt.to_string();
            async move {
                sqlx::query("UPDATE jobs SET finished_at = ?, result_json = ? WHERE id = ?")
                    .bind(Utc::now().to_rfc3339())
                    .bind(receipt)
                    .bind(job_id)
                    .execute(pool.pool())
                    .await
                    .unwrap();
            }
        };
        tear(
            succeeded_receipt.id,
            r#"{"status":"succeeded","exit_code":0}"#,
        )
        .await;
        tear(unknown_receipt.id, r#"{"status":"exploded"}"#).await;
        tear(garbage_receipt.id, "runner died mid-write").await;
        tear(assigned_receipt.id, r#"{"status":"failed"}"#).await;
        tear(
            runner_completion.id,
            r#"{"job_id":"x","success":true,"exit_code":0,"step_results":[],"artifacts":[]}"#,
        )
        .await;
        tear(
            runner_infrastructure.id,
            r#"{"job_id":"y","success":false,"outcome":"infrastructure_failure","exit_code":-1}"#,
        )
        .await;

        assert_eq!(JobQueries::reconcile_evidence_rows(&pool).await.unwrap(), 6);

        let graded = |job_id: gitforge_common::JobId| {
            let pool = &pool;
            async move { JobQueries::get(pool, job_id).await.unwrap().unwrap() }
        };
        assert_eq!(graded(succeeded_receipt.id).await.status, "succeeded");
        // Unrecognized and unparseable evidence fail closed.
        assert_eq!(graded(unknown_receipt.id).await.status, "failed");
        assert_eq!(graded(garbage_receipt.id).await.status, "failed");
        assert_eq!(graded(assigned_receipt.id).await.status, "failed");
        // A runner-completion receipt grades from its `success` boolean.
        assert_eq!(graded(runner_completion.id).await.status, "succeeded");
        // A backend failure keeps `infrastructure_failure`, not `failed`:
        // the two mean different things to an operator (R6.3).
        assert_eq!(
            graded(runner_infrastructure.id).await.status,
            "infrastructure_failure"
        );

        // The repair grades from evidence without rewriting it: the receipt
        // columns keep their values and no start time is invented.
        let repaired = graded(succeeded_receipt.id).await;
        assert_eq!(
            repaired.result_json.as_deref(),
            Some(r#"{"status":"succeeded","exit_code":0}"#)
        );
        assert!(repaired.finished_at.is_some());
        assert!(repaired.started_at.is_none());

        // A live pre-terminal row without terminal evidence is left alone,
        // and a second sweep is a no-op (the repair is idempotent).
        assert_eq!(graded(live_queued.id).await.status, "pending");
        assert_eq!(JobQueries::reconcile_evidence_rows(&pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_job_queries_list_dispatchable() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        // Create user, repo, pipeline, run, job
        let user = crate::models::User::new(
            "owner".to_string(),
            "owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "test-repo".to_string(),
            user.id,
            "/git/test-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Test Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();

        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        // A planned row (durable DAG planning) sits at `pending` until its
        // dependency stage is released.
        let planned = crate::models::Job::new(run.id, "planned-later".to_string());
        JobQueries::create(&pool, &planned).await.unwrap();

        // A released row is flipped to `queued` before it is enqueued.
        let released = crate::models::Job::new(run.id, "build".to_string());
        JobQueries::create(&pool, &released).await.unwrap();
        JobQueries::update_status(&pool, released.id, "queued")
            .await
            .unwrap();

        // Only the queued row is dispatchable; the planned row must never
        // reach the scheduler's recovery scan.
        let dispatchable = JobQueries::list_dispatchable(&pool).await.unwrap();
        assert_eq!(dispatchable.len(), 1);
        assert_eq!(dispatchable[0].name, "build");
    }

    #[tokio::test]
    async fn test_dispatch_observability_reads() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "obs-owner".to_string(),
            "obs-owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();

        let repo = crate::models::Repository::new(
            "obs-repo".to_string(),
            user.id,
            "/git/obs-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "Obs Pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();

        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "alice".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        // No started rows yet: the latency sample is honestly empty.
        assert!(JobQueries::recent_dispatch_latencies(&pool, 20)
            .await
            .unwrap()
            .is_empty());

        // One started job: the queued→started latency sample must be a
        // non-negative integer number of seconds, per job.
        let started = crate::models::Job::new(run.id, "started-job".to_string());
        JobQueries::create(&pool, &started).await.unwrap();
        JobQueries::start(&pool, started.id).await.unwrap();
        let latencies = JobQueries::recent_dispatch_latencies(&pool, 20)
            .await
            .unwrap();
        assert_eq!(latencies.len(), 1);
        assert_eq!(latencies[0].0, started.id);
        assert!(latencies[0].1 >= 0, "latency must not be negative");

        // The limit is honored (bounded report, newest first).
        let second = crate::models::Job::new(run.id, "second-started".to_string());
        JobQueries::create(&pool, &second).await.unwrap();
        JobQueries::start(&pool, second.id).await.unwrap();
        let bounded = JobQueries::recent_dispatch_latencies(&pool, 1)
            .await
            .unwrap();
        assert_eq!(bounded.len(), 1);
    }

    #[tokio::test]
    async fn test_requeue_inflight_clears_assignment_and_start_state() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "recovery-owner".to_string(),
            "recovery@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "recovery-repo".to_string(),
            user.id,
            "/git/recovery".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "recovery-pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "main".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();
        let job = crate::models::Job::new(run.id, "build".to_string());
        JobQueries::create(&pool, &job).await.unwrap();
        JobQueries::start(&pool, job.id).await.unwrap();

        // A runner-loss race can leave a durable row queued while retaining
        // the offline runner identity. Requeue must clear that identity too,
        // otherwise the replacement runner cannot claim the job.
        let stale_runner_id = RunnerId::new();
        let mut stale_runner = crate::models::Runner::new(
            "stale-requeue-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        stale_runner.id = stale_runner_id;
        RunnerQueries::create(&pool, &stale_runner).await.unwrap();
        JobQueries::assign(&pool, job.id, stale_runner_id)
            .await
            .unwrap();
        JobQueries::update_status(&pool, job.id, "queued")
            .await
            .unwrap();

        // Runner-loss recovery must clear an already-running lease, not only
        // jobs that were assigned but had not started execution yet.
        JobQueries::requeue(&pool, job.id).await.unwrap();
        let requeued = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
        assert_eq!(requeued.status, "queued");
        assert!(requeued.runner_id.is_none());

        JobQueries::start(&pool, job.id).await.unwrap();

        let queued_job = crate::models::Job::new(run.id, "queued-stale".to_string());
        JobQueries::create(&pool, &queued_job).await.unwrap();
        JobQueries::assign(&pool, queued_job.id, stale_runner_id)
            .await
            .unwrap();
        JobQueries::update_status(&pool, queued_job.id, "queued")
            .await
            .unwrap();

        // Since #243, restart recovery fences a running job only when its
        // liveness proof is silent beyond the grace. A freshly started job
        // (recent `started_at` as the fallback proof) survives so its runner
        // can complete it against the durable lease.
        let survivor = crate::models::Job::new(run.id, "restart-survivor".to_string());
        JobQueries::create(&pool, &survivor).await.unwrap();
        JobQueries::start(&pool, survivor.id).await.unwrap();

        // A running job silent past the grace window is still fenced.
        let fenced = crate::models::Job::new(run.id, "restart-fenced".to_string());
        JobQueries::create(&pool, &fenced).await.unwrap();
        JobQueries::start(&pool, fenced.id).await.unwrap();
        let stale_started = (Utc::now() - chrono::Duration::seconds(600)).to_rfc3339();
        sqlx::query("UPDATE jobs SET started_at = ? WHERE id = ?")
            .bind(&stale_started)
            .bind(fenced.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();

        assert_eq!(JobQueries::requeue_inflight(&pool, 300).await.unwrap(), 2);

        // The silent job is failed with the restart-fence receipt.
        let fenced_recovered = JobQueries::get(&pool, fenced.id).await.unwrap().unwrap();
        assert_eq!(fenced_recovered.status, "failed");
        assert!(fenced_recovered.runner_id.is_none());
        assert!(fenced_recovered.started_at.is_some());
        assert!(fenced_recovered
            .result_json
            .as_deref()
            .is_some_and(|receipt| receipt.contains("scheduler_restart_fenced_running_job")));
        // The fresh job survives, still running and reclaimable.
        let survivor_recovered = JobQueries::get(&pool, survivor.id).await.unwrap().unwrap();
        assert_eq!(survivor_recovered.status, "running");
        let queued_recovered = JobQueries::get(&pool, queued_job.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued_recovered.status, "queued");
        assert!(queued_recovered.runner_id.is_none());
    }

    #[tokio::test]
    async fn test_job_heartbeat_is_lease_gated_and_recovers_runner() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "beat-owner".to_string(),
            "beat@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "beat-repo".to_string(),
            user.id,
            "/git/beat".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "beat-pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "main".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        let runner_id = RunnerId::new();
        let mut runner = crate::models::Runner::new(
            "beat-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        runner.id = runner_id;
        RunnerQueries::create(&pool, &runner).await.unwrap();
        let job = crate::models::Job::new(run.id, "beat".to_string());
        JobQueries::create(&pool, &job).await.unwrap();
        // Lease sync parks the row at `assigned`; the row must be
        // dispatchable first.
        JobQueries::update_status(&pool, job.id, "queued")
            .await
            .unwrap();
        assert!(JobQueries::sync_lease(&pool, job.id, runner_id, "lease-1")
            .await
            .unwrap());

        // The runner's global state is stale and offline: a delivered job
        // beat must refresh it and recover the runner, because the request
        // proves the runner process is alive and in contact.
        let stale_beat = (Utc::now() - chrono::Duration::seconds(600)).to_rfc3339();
        sqlx::query("UPDATE runners SET last_heartbeat = ?, status = 'offline' WHERE id = ?")
            .bind(&stale_beat)
            .bind(runner_id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();

        // A wrong lease is rejected and writes nothing.
        assert!(!JobQueries::heartbeat(&pool, job.id, runner_id, "lease-2")
            .await
            .unwrap());
        let untouched = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
        assert!(untouched.heartbeat_at.is_none());
        let still_offline = RunnerQueries::get(&pool, runner_id).await.unwrap().unwrap();
        assert_eq!(still_offline.status, "offline");

        // The matching lease is accepted and recovers both sides.
        assert!(JobQueries::heartbeat(&pool, job.id, runner_id, "lease-1")
            .await
            .unwrap());
        let beaten = JobQueries::get(&pool, job.id).await.unwrap().unwrap();
        assert!(beaten.heartbeat_at.is_some());
        let recovered = RunnerQueries::get(&pool, runner_id).await.unwrap().unwrap();
        assert_eq!(recovered.status, "online");
        let stale_time = DateTime::parse_from_rfc3339(&stale_beat)
            .unwrap()
            .with_timezone(&Utc);
        assert_ne!(recovered.last_heartbeat, Some(stale_time));

        // A terminal job can no longer be heartbeated.
        JobQueries::update_status(&pool, job.id, "failed")
            .await
            .unwrap();
        assert!(!JobQueries::heartbeat(&pool, job.id, runner_id, "lease-1")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn test_requeue_inflight_honors_job_heartbeat_over_runner_heartbeat() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "grace-owner".to_string(),
            "grace@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "grace-repo".to_string(),
            user.id,
            "/git/grace".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "grace-pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "main".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        // Two runners, both globally stale: the fence must judge each job by
        // its own liveness proof, not by a runner-wide verdict.
        let stale_runner_id = RunnerId::new();
        let mut stale_runner = crate::models::Runner::new(
            "grace-stale-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        stale_runner.id = stale_runner_id;
        RunnerQueries::create(&pool, &stale_runner).await.unwrap();
        let beat_runner_id = RunnerId::new();
        let mut beat_runner = crate::models::Runner::new(
            "grace-beat-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        beat_runner.id = beat_runner_id;
        RunnerQueries::create(&pool, &beat_runner).await.unwrap();
        let stale_beat = (Utc::now() - chrono::Duration::seconds(600)).to_rfc3339();
        for runner_id in [stale_runner_id, beat_runner_id] {
            sqlx::query("UPDATE runners SET last_heartbeat = ? WHERE id = ?")
                .bind(&stale_beat)
                .bind(runner_id.to_string())
                .execute(pool.pool())
                .await
                .unwrap();
        }

        // Legacy fallback: no per-job heartbeat at all, and the runner's
        // global heartbeat is stale past the grace — the job is fenced.
        let legacy = crate::models::Job::new(run.id, "legacy-stale".to_string());
        JobQueries::create(&pool, &legacy).await.unwrap();
        JobQueries::update_status(&pool, legacy.id, "queued")
            .await
            .unwrap();
        assert!(
            JobQueries::sync_lease(&pool, legacy.id, stale_runner_id, "lease-legacy")
                .await
                .unwrap()
        );
        JobQueries::start(&pool, legacy.id).await.unwrap();

        // The #243 case: the runner's global heartbeat is equally stale, but
        // the job itself reported liveness moments ago — it survives.
        let alive = crate::models::Job::new(run.id, "job-beat-fresh".to_string());
        JobQueries::create(&pool, &alive).await.unwrap();
        JobQueries::update_status(&pool, alive.id, "queued")
            .await
            .unwrap();
        assert!(
            JobQueries::sync_lease(&pool, alive.id, beat_runner_id, "lease-alive")
                .await
                .unwrap()
        );
        JobQueries::start(&pool, alive.id).await.unwrap();
        assert!(
            JobQueries::heartbeat(&pool, alive.id, beat_runner_id, "lease-alive")
                .await
                .unwrap()
        );

        assert_eq!(JobQueries::requeue_inflight(&pool, 300).await.unwrap(), 1);
        let legacy_recovered = JobQueries::get(&pool, legacy.id).await.unwrap().unwrap();
        assert_eq!(legacy_recovered.status, "failed");
        assert!(legacy_recovered
            .result_json
            .as_deref()
            .is_some_and(|receipt| receipt.contains("scheduler_restart_fenced_running_job")));
        let alive_recovered = JobQueries::get(&pool, alive.id).await.unwrap().unwrap();
        assert_eq!(alive_recovered.status, "running");
        assert!(alive_recovered.lease_token.is_some());
    }

    // The silent-failure class (2026-10-10 audit): a terminal row whose
    // result_json is empty or absent is undiagnosable — nothing on the
    // platform may grade a job terminal without stamping a reason. The
    // watchdog reconcile additionally owes the operator provenance: which
    // runner held the job, its lease generation, and how stale its
    // heartbeat was, because the bulk form used to null runner_id and leave
    // a static reason behind.
    #[tokio::test]
    async fn test_watchdog_reconcile_stamps_provenance_and_reason() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "wd-owner".to_string(),
            "wd@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo =
            crate::models::Repository::new("wd-repo".to_string(), user.id, "/git/wd".to_string());
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "wd-pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "main".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        // Expired job held by a runner whose last heartbeat is 10 minutes
        // old: reconcile must time it out, clear the lease columns, and
        // stamp the full forensic receipt.
        let expired = crate::models::Job::new(run.id, "wd-expired".to_string());
        JobQueries::create(&pool, &expired).await.unwrap();
        JobQueries::set_definition_with_image_and_timeout(
            &pool,
            expired.id,
            &["true".to_string()],
            "rust:latest",
            None,
            5,
        )
        .await
        .unwrap();
        let runner = crate::models::Runner::new(
            "wd-runner".to_string(),
            crate::models::RunnerType::Docker,
            1,
        );
        RunnerQueries::create(&pool, &runner).await.unwrap();
        // Drive the claim lifecycle the way dispatch really does: the
        // scheduler assigns under a durable lease and the runner starts
        // against that lease. The leaseless `assign`/`start` helpers leave
        // `lease_token` NULL, and a lease-gated heartbeat would then
        // (correctly) refuse the row.
        JobQueries::update_status(&pool, expired.id, "queued")
            .await
            .unwrap();
        assert!(
            JobQueries::assign_with_lease(&pool, expired.id, runner.id, "wd-lease")
                .await
                .unwrap()
        );
        assert!(
            JobQueries::start_with_lease(&pool, expired.id, runner.id, "wd-lease")
                .await
                .unwrap()
        );
        let stale_beat = (Utc::now() - chrono::Duration::seconds(600)).to_rfc3339();
        assert!(
            JobQueries::heartbeat(&pool, expired.id, runner.id, "wd-lease")
                .await
                .unwrap()
        );
        sqlx::query("UPDATE jobs SET heartbeat_at = ?, started_at = ? WHERE id = ?")
            .bind(&stale_beat)
            .bind((Utc::now() - chrono::Duration::seconds(60)).to_rfc3339())
            .bind(expired.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();

        assert_eq!(JobQueries::reconcile_expired(&pool).await.unwrap(), 1);
        let row = JobQueries::get(&pool, expired.id).await.unwrap().unwrap();
        assert_eq!(row.status, "timed_out");
        assert!(row.finished_at.is_some());
        // The lease columns are cleared, but the provenance lives on in the
        // receipt — that is the entire point of the per-row reconcile.
        assert!(row.runner_id.is_none());
        let receipt: serde_json::Value = serde_json::from_str(
            row.result_json
                .as_deref()
                .expect("watchdog receipt present"),
        )
        .unwrap();
        assert_eq!(receipt["reason"], "job_timeout_reconciled_by_watchdog");
        assert_eq!(receipt["runner_id"], runner.id.to_string());
        assert_eq!(receipt["lease_generation"], 1);
        assert_eq!(receipt["heartbeat_at"], stale_beat.as_str());
        assert!(receipt["heartbeat_age_secs"].as_i64().unwrap() >= 600);
        assert!(receipt["reconciled_at"].as_str().is_some());

        // A genuinely completed row is untouchable: the per-row status guard
        // leaves its own receipt and terminal grade alone.
        let completed = crate::models::Job::new(run.id, "wd-completed".to_string());
        JobQueries::create(&pool, &completed).await.unwrap();
        JobQueries::set_definition_with_image_and_timeout(
            &pool,
            completed.id,
            &["true".to_string()],
            "rust:latest",
            None,
            5,
        )
        .await
        .unwrap();
        JobQueries::start(&pool, completed.id).await.unwrap();
        sqlx::query("UPDATE jobs SET started_at = ? WHERE id = ?")
            .bind((Utc::now() - chrono::Duration::seconds(60)).to_rfc3339())
            .bind(completed.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        JobQueries::complete(
            &pool,
            completed.id,
            "succeeded",
            r#"{"status":"succeeded","exit_code":0}"#,
        )
        .await
        .unwrap();
        assert_eq!(JobQueries::reconcile_expired(&pool).await.unwrap(), 0);
        let survivor = JobQueries::get(&pool, completed.id).await.unwrap().unwrap();
        assert_eq!(survivor.status, "succeeded");
        assert!(survivor
            .result_json
            .as_deref()
            .is_some_and(|receipt| receipt.contains("exit_code")));

        // The runner-loss fence carries a reason too — no terminal grade
        // without one, ever.
        let lost = crate::models::Job::new(run.id, "wd-lost".to_string());
        JobQueries::create(&pool, &lost).await.unwrap();
        JobQueries::start(&pool, lost.id).await.unwrap();
        JobQueries::fail_lost(&pool, lost.id).await.unwrap();
        let lost_row = JobQueries::get(&pool, lost.id).await.unwrap().unwrap();
        assert_eq!(lost_row.status, "failed");
        assert!(lost_row
            .result_json
            .as_deref()
            .is_some_and(|receipt| receipt.contains("runner_lost_while_running")));
    }

    #[tokio::test]
    async fn test_list_running_returns_only_running_jobs() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "running-owner".to_string(),
            "running@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        let repo = crate::models::Repository::new(
            "running-repo".to_string(),
            user.id,
            "/git/running".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "running-pipeline".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();
        let run = crate::models::PipelineRun::new(
            pipeline.id,
            repo.id,
            "main".to_string(),
            "abc123".to_string(),
        );
        PipelineRunQueries::create(&pool, &run).await.unwrap();

        let running = crate::models::Job::new(run.id, "running".to_string());
        JobQueries::create(&pool, &running).await.unwrap();
        JobQueries::start(&pool, running.id).await.unwrap();
        let queued = crate::models::Job::new(run.id, "queued".to_string());
        JobQueries::create(&pool, &queued).await.unwrap();
        JobQueries::update_status(&pool, queued.id, "queued")
            .await
            .unwrap();
        let failed = crate::models::Job::new(run.id, "failed".to_string());
        JobQueries::create(&pool, &failed).await.unwrap();
        JobQueries::start(&pool, failed.id).await.unwrap();
        JobQueries::update_status(&pool, failed.id, "failed")
            .await
            .unwrap();

        let listed = JobQueries::list_running(&pool).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, running.id);
        assert_eq!(listed[0].status, "running");
    }

    #[tokio::test]
    async fn test_runner_queries_list_online() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let runner = crate::models::Runner::new(
            "test-runner".to_string(),
            crate::models::RunnerType::Docker,
            2,
        );
        RunnerQueries::create(&pool, &runner).await.unwrap();

        // List online runners
        let online = RunnerQueries::list_online(&pool).await.unwrap();
        assert_eq!(online.len(), 1);

        sqlx::query("UPDATE runners SET created_at = ? WHERE id = ?")
            .bind("2026-08-29 03:40:39")
            .bind(runner.id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(RunnerQueries::get(&pool, runner.id).await.is_err());
        assert!(RunnerQueries::list_online(&pool).await.is_err());
    }

    #[tokio::test]
    async fn test_event_queries_list_by_type_none() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let event = crate::models::Event::new(
            "push.received".to_string(),
            serde_json::json!({"repo": "test"}),
        );
        EventQueries::create(&pool, &event).await.unwrap();

        // List non-existent type
        let events = EventQueries::list_by_type(&pool, "nonexistent.type", 10)
            .await
            .unwrap();
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn test_event_queries_list_recent_limit() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        // Create multiple events
        for i in 0..5 {
            let event = crate::models::Event::new(
                "push.received".to_string(),
                serde_json::json!({"repo": format!("test{}", i)}),
            );
            EventQueries::create(&pool, &event).await.unwrap();
        }

        // List with limit 3
        let recent = EventQueries::list_recent(&pool, 3).await.unwrap();
        assert_eq!(recent.len(), 3);

        sqlx::query("UPDATE events SET payload = ? WHERE id = (SELECT id FROM events LIMIT 1)")
            .bind("not-json")
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(EventQueries::list_recent(&pool, 5).await.is_err());
    }

    #[tokio::test]
    async fn test_event_queries_empty() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        // List when no events
        let events = EventQueries::list_by_type(&pool, "push.received", 10)
            .await
            .unwrap();
        assert!(events.is_empty());

        let recent = EventQueries::list_recent(&pool, 10).await.unwrap();
        assert!(recent.is_empty());
    }

    #[tokio::test]
    async fn test_job_queries_get_nonexistent() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let found = JobQueries::get(&pool, JobId::new()).await.unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn test_job_idempotency_reservation_is_stable() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let job_id = JobId::new();
        assert!(JobQueries::reserve_idempotency(
            &pool,
            "operator",
            "retry-1",
            "fingerprint",
            job_id
        )
        .await
        .unwrap());
        assert!(!JobQueries::reserve_idempotency(
            &pool,
            "operator",
            "retry-1",
            "fingerprint",
            JobId::new()
        )
        .await
        .unwrap());
        assert_eq!(
            JobQueries::get_idempotency(&pool, "operator", "retry-1")
                .await
                .unwrap()
                .unwrap(),
            (job_id, "fingerprint".to_string())
        );
    }

    #[tokio::test]
    async fn test_pipeline_queries_get_nonexistent() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let found = PipelineQueries::get(&pool, PipelineId::new())
            .await
            .unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn test_pipeline_run_queries_get_nonexistent() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let found = PipelineRunQueries::get(&pool, PipelineRunId::new())
            .await
            .unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn test_runner_queries_get_nonexistent() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let found = RunnerQueries::get(&pool, RunnerId::new()).await.unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn test_user_queries_get_nonexistent() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let found = UserQueries::get(&pool, UserId::new()).await.unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn test_user_role_defaults_to_developer() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = crate::models::User::new(
            "role-user".to_string(),
            "role@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(&pool, &user).await.unwrap();
        assert_eq!(
            UserQueries::get_role(&pool, user.id).await.unwrap(),
            Some("developer".to_string())
        );
    }

    #[tokio::test]
    async fn test_event_queries() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let event = crate::models::Event::new(
            "push.received".to_string(),
            serde_json::json!({"repo": "test"}),
        );

        // Create
        EventQueries::create(&pool, &event).await.unwrap();

        // List by type
        let events = EventQueries::list_by_type(&pool, "push.received", 10)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "push.received");

        // List recent
        let recent = EventQueries::list_recent(&pool, 10).await.unwrap();
        assert_eq!(recent.len(), 1);
    }

    #[tokio::test]
    async fn test_refresh_token_lifecycle_filters_and_prunes() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();

        let user = crate::models::User::new(
            "refresh-lifecycle".to_string(),
            "refresh-lifecycle@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();

        let live_digest = "digest-live";
        let expired_digest = "digest-expired";
        let now = Utc::now();
        RefreshTokenQueries::create(
            &pool,
            user.id,
            live_digest,
            now + chrono::Duration::days(30),
        )
        .await
        .unwrap();
        RefreshTokenQueries::create(
            &pool,
            user.id,
            expired_digest,
            now - chrono::Duration::days(1),
        )
        .await
        .unwrap();

        // Only the unexpired row is live.
        let live = RefreshTokenQueries::find_active_by_hash(&pool, live_digest)
            .await
            .unwrap()
            .expect("unexpired row must be live");
        assert_eq!(live.user_id, user.id);
        assert!(
            RefreshTokenQueries::find_active_by_hash(&pool, expired_digest)
                .await
                .unwrap()
                .is_none()
        );

        // Revocation is immediate and idempotent.
        RefreshTokenQueries::revoke(&pool, live_digest)
            .await
            .unwrap();
        assert!(RefreshTokenQueries::find_active_by_hash(&pool, live_digest)
            .await
            .unwrap()
            .is_none());
        RefreshTokenQueries::revoke(&pool, live_digest)
            .await
            .unwrap();

        // revoke_all_for_user only touches that user's rows.
        let other = crate::models::User::new(
            "refresh-lifecycle-2".to_string(),
            "refresh-lifecycle-2@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &other)
            .await
            .unwrap();
        RefreshTokenQueries::create(
            &pool,
            other.id,
            "digest-other",
            now + chrono::Duration::days(30),
        )
        .await
        .unwrap();
        let revoked = RefreshTokenQueries::revoke_all_for_user(&pool, user.id)
            .await
            .unwrap();
        // Only the expired-but-never-revoked row counts: the live row was
        // revoked earlier in this test and revocation is not re-applied.
        assert_eq!(revoked, 1);
        assert!(
            RefreshTokenQueries::find_active_by_hash(&pool, "digest-other")
                .await
                .unwrap()
                .is_some()
        );

        // Prune is age-based housekeeping: a cutoff of `now` drops only
        // the row already expired before it; rows revoked after `now`
        // (and the other user's future-expiry row) survive.
        let pruned = RefreshTokenQueries::prune(&pool, now).await.unwrap();
        assert_eq!(pruned, 1);

        // A cutoff past every lifetime clears the table.
        let pruned = RefreshTokenQueries::prune(&pool, now + chrono::Duration::days(31))
            .await
            .unwrap();
        assert_eq!(pruned, 2);
        assert!(
            RefreshTokenQueries::find_active_by_hash(&pool, "digest-other")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_pipeline_update_round_trip() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let owner = crate::models::User::new(
            "upd-owner".to_string(),
            "upd-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "upd-repo".to_string(),
            owner.id,
            "/git/upd-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();
        let pipeline = crate::models::Pipeline {
            id: PipelineId::new(),
            repo_id: repo.id,
            name: "ci".to_string(),
            trigger_type: "push".to_string(),
            config: serde_json::json!({"jobs": []}),
            created_at: Utc::now(),
            active: true,
        };
        PipelineQueries::create(&pool, &pipeline).await.unwrap();

        // Updating name and config round-trips through the store.
        let new_config = serde_json::json!({"jobs": [{"name": "build"}]});
        let updated =
            PipelineQueries::update(&pool, pipeline.id, Some("renamed"), Some(&new_config))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.config, new_config);

        // `None` leaves each field unchanged.
        let updated = PipelineQueries::update(&pool, pipeline.id, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.config, new_config);

        // A missing id yields None, not an error.
        let missing = PipelineQueries::update(&pool, PipelineId::new(), Some("x"), None)
            .await
            .unwrap();
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn test_cron_schedule_crud_round_trip() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let owner = crate::models::User::new(
            "cron-owner".to_string(),
            "cron-owner@example.com".to_string(),
            "hash".to_string(),
        );
        crate::queries::UserQueries::create(&pool, &owner)
            .await
            .unwrap();
        let repo = crate::models::Repository::new(
            "cron-repo".to_string(),
            owner.id,
            "/git/cron-repo".to_string(),
        );
        RepoQueries::create(&pool, &repo).await.unwrap();

        let schedule = crate::models::CronSchedule::new(repo.id, "0 0 * * * *".to_string(), None);
        CronScheduleQueries::create(&pool, &schedule).await.unwrap();

        let got = CronScheduleQueries::get(&pool, schedule.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.expression, "0 0 * * * *");
        assert!(got.enabled);
        assert!(got.pipeline_id.is_none());
        assert!(got.last_fired_at.is_none());

        let listed = CronScheduleQueries::list_by_repo(&pool, repo.id)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);

        // Update: new expression, disabled, pipeline cleared.
        let updated = CronScheduleQueries::update(
            &pool,
            schedule.id,
            Some("30 4 * * * *"),
            Some(false),
            Some(None),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(updated.expression, "30 4 * * * *");
        assert!(!updated.enabled);
        assert!(updated.pipeline_id.is_none());

        // A disabled schedule is never due.
        let due = CronScheduleQueries::due_schedules(&pool, Utc::now())
            .await
            .unwrap();
        assert!(due.is_empty());

        // mark_fired stamps the row; delete removes it exactly once.
        CronScheduleQueries::mark_fired(&pool, schedule.id, Utc::now())
            .await
            .unwrap();
        let fired = CronScheduleQueries::get(&pool, schedule.id)
            .await
            .unwrap()
            .unwrap();
        assert!(fired.last_fired_at.is_some());
        assert!(CronScheduleQueries::delete(&pool, schedule.id)
            .await
            .unwrap());
        assert!(!CronScheduleQueries::delete(&pool, schedule.id)
            .await
            .unwrap());
    }
}
