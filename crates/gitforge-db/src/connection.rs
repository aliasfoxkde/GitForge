//! Database connection pool management with SQLite for MVP

use gitforge_common::{Error, Result};
use gitforge_metrics::Metrics;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::Row;
use std::path::Path;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Optional process-wide metrics collector. Instrumentation is a no-op
/// until a service installs one via [`set_metrics`]; library code never
/// requires a collector to function.
static METRICS: OnceLock<Metrics> = OnceLock::new();

/// Install the process-wide metrics collector. Only the first call wins;
/// later calls are ignored so a service and its embedded libraries can
/// both attempt installation safely.
pub fn set_metrics(metrics: Metrics) {
    let _ = METRICS.set(metrics);
}

pub(crate) fn metrics() -> Option<&'static Metrics> {
    METRICS.get()
}

/// How many poisoned-connection recovery passes `begin_immediate` attempts
/// before giving up. Each pass takes a fresh connection, so the cap bounds
/// the added latency without masking a genuinely dead database.
const BEGIN_RECOVERY_PASSES: usize = 3;

/// Begin a `BEGIN IMMEDIATE` transaction, recovering a poisoned connection.
///
/// sqlx tracks transaction depth per connection, but a write that loses a
/// race against task cancellation or a write freeze can desync that counter
/// from the SQLite handle in either direction:
///
/// 1. *Handle inside a transaction, counter at zero* — the next
///    `begin_with` fails with `(code: 1) cannot start a transaction within
///    a transaction`. Recovery is a bare `ROLLBACK` on a fresh pooled
///    connection — a no-op error on a healthy one — then the begin is
///    retried. Observed live 2026-10-08: five `persist_with_retry` attempts
///    at job completion all failed against the same poisoned connection
///    while the runner's work had succeeded; the lease-dead fence then
///    graded the run failed.
/// 2. *Counter above zero with no live `Transaction` owner* — the next
///    `begin_with` carrying a custom statement fails with `attempted to
///    call begin_with at non-zero transaction depth` (sqlx rejects a custom
///    BEGIN inside what it believes is an open transaction) before any
///    statement reaches SQLite. A raw ROLLBACK cannot fix this direction:
///    it clears the SQLite side but the counter only moves through sqlx's
///    managed commit/rollback commands. Recovery opens plain managed
///    transactions (`pool.begin()`, which issues a SAVEPOINT at depth > 0)
///    and rolls them back, decrementing the counter one level per pass.
///    Observed live 2026-11-02: every `pipeline activation` trigger failed
///    five times with the non-zero-depth error while healthy runs kept
///    serving from the same pool, so commit `c844a4b` (OpenCodifier) sat
///    un-run for hours.
///
/// Neither failure is a transient lock: `persist_with_retry` alone cannot
/// clear either, because every retry is handed the same poisoned
/// connection (the pool hands out the most recently used connection
/// first).
pub(crate) async fn begin_immediate(
    pool: &SqlitePool,
    context: &str,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
    let write_start = Instant::now();
    match pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => {
            if let Some(m) = metrics() {
                m.record_db_write(context, write_start.elapsed().as_secs_f64());
            }
            Ok(tx)
        }
        Err(begin_error) => {
            let counter_stuck = begin_error
                .to_string()
                .contains("non-zero transaction depth");
            let mut last = begin_error;
            for _ in 0..BEGIN_RECOVERY_PASSES {
                let Ok(mut conn) = pool.acquire().await else {
                    break;
                };
                if counter_stuck {
                    // Direction 2: unwind sqlx's own counter. A managed
                    // begin at depth > 0 issues a SAVEPOINT (no custom
                    // statement, so sqlx allows it); the managed rollback
                    // decrements the counter one level. Keep the
                    // connection out of the pool across the unwind —
                    // dropping it mid-desync would hand the next caller
                    // the same stuck counter.
                    drop(conn);
                    let Ok(mut unwind_conn) = pool.acquire().await else {
                        break;
                    };
                    let unwind =
                        match sqlx::Transaction::<sqlx::Sqlite>::begin(&mut *unwind_conn, None)
                            .await
                        {
                            Ok(tx) => tx.rollback().await,
                            Err(error) => Err(error),
                        };
                    match unwind {
                        Ok(()) => {
                            tracing::warn!(
                                context = %context,
                                "unwound a stuck sqlx transaction-depth counter with a managed SAVEPOINT rollback"
                            );
                        }
                        Err(error) => {
                            // The counter cannot be unwound on this
                            // connection, and the pool keeps handing it
                            // back: further passes would repeat the same
                            // failure. Surface the unwind error instead.
                            last = error;
                            break;
                        }
                    }
                    drop(unwind_conn);
                    match pool.begin_with("BEGIN IMMEDIATE").await {
                        Ok(tx) => {
                            if let Some(m) = metrics() {
                                m.record_db_write(context, write_start.elapsed().as_secs_f64());
                            }
                            return Ok(tx);
                        }
                        Err(error) => last = error,
                    }
                    continue;
                }
                // A bare ROLLBACK clears the desynced SQLite-side
                // transaction. On a healthy connection it fails with
                // "no transaction is active", which carries no signal.
                let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
                // Return the healed connection BEFORE re-beginning:
                // begin_with acquires its own connection, and holding this
                // one across that wait deadlocks any pool already at its
                // connection cap (a single-connection pool burns a full
                // acquire timeout per recovery pass). The pool hands out
                // the most recently used connection first, so the re-begin
                // gets the connection just healed.
                drop(conn);
                match pool.begin_with("BEGIN IMMEDIATE").await {
                    Ok(tx) => {
                        tracing::warn!(
                            context = %context,
                            "recovered a desynced pooled connection with ROLLBACK"
                        );
                        if let Some(m) = metrics() {
                            m.record_db_write(context, write_start.elapsed().as_secs_f64());
                        }
                        return Ok(tx);
                    }
                    Err(error) => last = error,
                }
            }
            Err(Error::database(format!(
                "failed to begin {context}: {last}"
            )))
        }
    }
}

/// Acquire a pooled connection, recording the queue wait.
///
/// `begin_with` performs its own internal acquire, which cannot be hooked;
/// call sites that take a connection directly go through here so pool
/// starvation is observable.
pub(crate) async fn acquire_timed(
    pool: &SqlitePool,
) -> Result<sqlx::pool::PoolConnection<sqlx::Sqlite>> {
    let start = Instant::now();
    let conn = pool
        .acquire()
        .await
        .map_err(|e| Error::database(format!("failed to acquire pooled connection: {e}")))?;
    if let Some(m) = metrics() {
        m.record_db_pool_acquire(start.elapsed().as_secs_f64());
    }
    Ok(conn)
}

/// Heal a pooled connection that still holds a SQLite-side transaction.
///
/// This is the `before_acquire` hook every GitForge pool installs. A
/// connection whose SQLite handle is inside a transaction that sqlx's
/// depth counter does not know about does not just fail the next
/// `begin_with` — any *single-statement* write routed to it in
/// autocommit silently joins the orphaned transaction and evaporates
/// when that transaction is rolled back (observed live 2026-10-08: run
/// `99c463db` logged `persisted planned job rows planned=4` yet zero
/// rows existed afterwards). Healing at the idle->borrowed boundary
/// closes the whole class for every caller, including plain queries
/// that never open a transaction themselves.
///
/// A bare ROLLBACK is the probe and the cure in one statement: it
/// succeeds exactly when an orphaned transaction existed (now cleared),
/// fails with "no transaction is active" on a healthy connection, and
/// any other failure retires the connection by reporting `false` (the
/// pool closes it instead of handing it out).
pub(crate) fn heal_poisoned_connection<'c>(
    conn: &'c mut sqlx::SqliteConnection,
) -> futures::future::BoxFuture<'c, sqlx::Result<bool>> {
    Box::pin(async move {
        match sqlx::raw_sql("ROLLBACK").execute(conn).await {
            Ok(_) => {
                tracing::warn!("healed an orphaned SQLite transaction on a pooled connection");
                Ok(true)
            }
            Err(error) => {
                let message = error.to_string();
                if message.contains("no transaction is active") {
                    Ok(true)
                } else {
                    tracing::warn!(
                        %error,
                        "retiring unusable pooled SQLite connection"
                    );
                    Ok(false)
                }
            }
        }
    })
}

/// SQLite connection pool wrapper
#[derive(Clone)]
pub struct Pool {
    read_pool: SqlitePool,
    write_pool: SqlitePool,
}

/// Execute a migration statement, tolerating a concurrent process that
/// applied it first. Returns true when this call applied the change.
///
/// Every service migrates at boot, and a release cutover starts the
/// stateless pair together: two services can probe the schema at the same
/// moment and race on the same ADD COLUMN. The loser must not fail its
/// boot over a change the winner already made, so the duplicate-column
/// error is tolerated; every other error still fails the migration.
async fn execute_tolerating_duplicate(pool: &SqlitePool, statement: &'static str) -> Result<bool> {
    match sqlx::query(statement).execute(pool).await {
        Ok(_) => Ok(true),
        Err(error) => {
            let message = error.to_string();
            if message.contains("duplicate column name") {
                Ok(false)
            } else {
                Err(Error::database(format!(
                    "failed to migrate schema with '{statement}': {error}"
                )))
            }
        }
    }
}

/// How many times a pool connect may be attempted before the failure is
/// reported. One retry is enough for the case this exists for: a cold
/// WAL-mode SQLite file whose creation (fsync-heavy) outruns the pool's
/// acquire timeout on a loaded host.
const CONNECT_ATTEMPTS: usize = 3;

/// Pause between connect attempts.
const CONNECT_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Open the pool, retrying a timed-out connect.
///
/// The acquire timeout bounds *one* attempt, and it is deliberately short
/// (see [`Pool::new`]): a starved waiter must fail fast. That bound also
/// governs the very first connection, and creating a fresh WAL database
/// under host load can outrun it — the CI test job failed that way on
/// 2026-12-13 (`pool timed out while waiting for an open connection` in
/// `gitforge-cli`'s admin bootstrap, on a loaded CI host). Retrying the
/// connect keeps the fail-fast property for every caller that already
/// holds a pool — checkouts still time out at the caller's bound — while
/// giving a cold start the second chance it needs.
async fn connect_with_retry<F, Fut>(mut connect: F) -> std::result::Result<SqlitePool, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<SqlitePool, sqlx::Error>>,
{
    let mut attempt = 1;
    loop {
        match connect().await {
            Ok(pool) => return Ok(pool),
            Err(sqlx::Error::PoolTimedOut) if attempt < CONNECT_ATTEMPTS => {
                tracing::warn!(attempt, "pool connect timed out; retrying the connect");
                tokio::time::sleep(CONNECT_RETRY_DELAY).await;
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

impl Pool {
    /// Create a new connection pool from a database URL or file path
    pub async fn new(database_url: &str) -> Result<Self> {
        Self::new_with_acquire_timeout(database_url, Duration::from_secs(10)).await
    }

    /// Create a pool with an explicit acquire timeout.
    ///
    /// The 10 s bound in [`Pool::new`] is a deliberate fail-fast guard for
    /// the scheduler's hot loops (measured 2026-10-25: an hour of `pool
    /// timed out` warnings with zero job containers). It is the right bound
    /// for a caller that must fail fast, but it is not a property of the
    /// database: a caller that legitimately waits longer - a test that
    /// opens a fresh pool while a sibling test saturates the machine, or a
    /// maintenance path that must outlast a long writer - needs the bound
    /// to be its own choice rather than a fixed constant it cannot see.
    pub async fn new_with_acquire_timeout(
        database_url: &str,
        acquire_timeout: Duration,
    ) -> Result<Self> {
        // Handle file paths - SQLite uses file: prefix or bare paths
        let connect_url =
            if database_url.starts_with("sqlite:") || database_url.starts_with("file:") {
                database_url.to_string()
            } else if Path::new(database_url).exists() || database_url.contains('/') {
                format!("sqlite:{database_url}?mode=rwc")
            } else {
                // Memory database
                "sqlite::memory:".to_string()
            };

        // GitForge serves one SQLite file from several processes (gateway,
        // scheduler, git server). The default rollback journal takes an
        // exclusive lock for every write and fails concurrent writers
        // immediately with SQLITE_BUSY; under job assignment plus log
        // appends that cascaded into lost leases and dropped log chunks.
        // WAL keeps readers concurrent, and a busy timeout makes writers
        // queue instead of erroring. 30 s is set above the 19–40 s COMMIT
        // stalls observed live on 2026-09-23: victims that gave up at 15 s
        // cascaded into missed heartbeats and lease-sync failures the
        // scheduler misread as runner loss. Writers here use deferred
        // reads only; every multi-statement write path opens with
        // BEGIN IMMEDIATE so the upgrade-to-write BUSY (which ignores the
        // busy handler in WAL) cannot happen.
        let options = SqliteConnectOptions::from_str(&connect_url)
            .map_err(|e| Error::database(format!("invalid database URL: {e}")))?
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(30))
            .foreign_keys(true);

        // Create write pool (smaller, for writes)
        let write_pool = connect_with_retry(|| {
            SqlitePoolOptions::new()
                .max_connections(3)
                .acquire_timeout(acquire_timeout)
                .before_acquire(|conn, _meta| heal_poisoned_connection(conn))
                .connect_with(options.clone())
        })
        .await
        .map_err(|e| Error::database(format!("failed to connect write pool: {e}")))?;

        // Create read pool (larger, for reads)
        let read_pool = connect_with_retry(|| {
            SqlitePoolOptions::new()
                .max_connections(10)
                .acquire_timeout(acquire_timeout)
                .before_acquire(|conn, _meta| heal_poisoned_connection(conn))
                .connect_with(options.clone())
        })
        .await
        .map_err(|e| Error::database(format!("failed to connect read pool: {e}")))?;

        Ok(Self {
            read_pool,
            write_pool,
        })
    }

    /// Create an in-memory pool for testing
    pub async fn memory() -> Result<Self> {
        Self::new("sqlite::memory:").await
    }

    /// Get the underlying pool
    pub fn pool(&self) -> &SqlitePool {
        &self.write_pool
    }

    /// Get the read pool for read-only operations
    pub fn read_pool(&self) -> &SqlitePool {
        &self.read_pool
    }

    /// Run migrations to create tables
    pub async fn migrate(&self) -> Result<()> {
        // Create users table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS users (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL UNIQUE,
                email TEXT NOT NULL,
                password_hash TEXT NOT NULL,
                role TEXT NOT NULL DEFAULT 'developer',
                created_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create users table: {e}")))?;

        // Add the role column for databases created before role persistence
        // existed. Existing accounts receive the least-privileged developer
        // role and can be promoted explicitly by an administrative workflow.
        execute_tolerating_duplicate(
            &self.write_pool,
            "ALTER TABLE users ADD COLUMN role TEXT NOT NULL DEFAULT 'developer'",
        )
        .await?;

        // Create repositories table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS repositories (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                owner_id TEXT NOT NULL,
                visibility TEXT NOT NULL DEFAULT 'private',
                git_path TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                FOREIGN KEY (owner_id) REFERENCES users(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create repositories table: {e}")))?;

        // Additive migration for ref-update policy (#240). Existing databases
        // predate the columns; SQLite has no portable IF NOT EXISTS form for
        // ADD COLUMN, so tolerate only the known duplicate-column case.
        for statement in [
            "ALTER TABLE repositories ADD COLUMN required_checks TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE repositories ADD COLUMN deny_non_fast_forward INTEGER NOT NULL DEFAULT 0",
        ] {
            execute_tolerating_duplicate(&self.write_pool, statement).await?;
        }

        // Create ssh_keys table. A key's fingerprint is globally unique:
        // the same public key may never authenticate as two different
        // accounts.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS ssh_keys (
                id TEXT PRIMARY KEY,
                user_id TEXT NOT NULL,
                name TEXT NOT NULL,
                fingerprint TEXT NOT NULL UNIQUE,
                public_key TEXT NOT NULL,
                created_at TEXT NOT NULL,
                FOREIGN KEY (user_id) REFERENCES users(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create ssh_keys table: {e}")))?;

        // Create pipelines table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS pipelines (
                id TEXT PRIMARY KEY,
                repo_id TEXT NOT NULL,
                name TEXT NOT NULL,
                trigger_type TEXT NOT NULL,
                config TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                FOREIGN KEY (repo_id) REFERENCES repositories(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create pipelines table: {e}")))?;

        // One active pipeline version per repository and name; superseded
        // versions stay as history with active = 0.
        sqlx::query(
            r#"
            CREATE UNIQUE INDEX IF NOT EXISTS idx_pipelines_active_repo_name
            ON pipelines(repo_id, name) WHERE active = 1
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create pipelines active index: {e}")))?;

        // Create pipeline_runs table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS pipeline_runs (
                id TEXT PRIMARY KEY,
                pipeline_id TEXT NOT NULL,
                repo_id TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                triggered_by TEXT NOT NULL,
                commit_hash TEXT NOT NULL,
                started_at TEXT,
                finished_at TEXT,
                created_at TEXT NOT NULL,
                error TEXT,
                ref_name TEXT,
                push_base_sha TEXT,
                FOREIGN KEY (pipeline_id) REFERENCES pipelines(id),
                FOREIGN KEY (repo_id) REFERENCES repositories(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create pipeline_runs table: {e}")))?;

        // Durable cause for a non-success run verdict. A planning-stage
        // failure (workspace prep, job planning) produces a run with zero
        // job rows, and a job-backed failure leaves the reason only in the
        // process log, which is unreadable after the fact. SQLite has no
        // portable IF NOT EXISTS form for ADD COLUMN, so tolerate only the
        // known duplicate-column case.
        for statement in [
            "ALTER TABLE pipeline_runs ADD COLUMN error TEXT",
            "ALTER TABLE pipeline_runs ADD COLUMN ref_name TEXT",
            "ALTER TABLE pipeline_runs ADD COLUMN push_base_sha TEXT",
        ] {
            execute_tolerating_duplicate(&self.write_pool, statement).await?;
        }

        // Create pipeline_trigger_requests table: the durable hand-off
        // between the CI trigger endpoint and the event consumer. The
        // endpoint inserts here before publishing to the in-memory bus, so
        // a restart or a dropped bus event can no longer lose a trigger
        // after the git-server has already marked the webhook delivered.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS pipeline_trigger_requests (
                id TEXT PRIMARY KEY,
                repo_id TEXT NOT NULL,
                ref_name TEXT NOT NULL,
                old_hash TEXT NOT NULL,
                new_hash TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                run_id TEXT,
                attempts INTEGER NOT NULL DEFAULT 0,
                error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                FOREIGN KEY (repo_id) REFERENCES repositories(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| {
            Error::database(format!(
                "failed to create pipeline_trigger_requests table: {e}"
            ))
        })?;

        // Migration for G1 (2026-11-02): an explicit pipeline trigger names
        // the row to run. The dedup key must include that id, or a second
        // pipeline triggered on the same commit dedups onto the first's
        // row and never runs. Existing rows read as push triggers (NULL =
        // no explicit pipeline), which keeps the old key semantics.
        let has_pipeline_id: Option<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('pipeline_trigger_requests') \
             WHERE name = 'pipeline_id'",
        )
        .fetch_optional(&self.write_pool)
        .await
        .map_err(|e| {
            Error::database(format!(
                "failed to inspect pipeline_trigger_requests columns: {e}"
            ))
        })?;
        if has_pipeline_id.is_none() {
            // A concurrent boot of another service can win the race between
            // this probe and the ADD COLUMN. The loser must not fail its
            // boot over a column the winner already added, so the
            // duplicate is tolerated the way every other ADD COLUMN
            // migration here is.
            execute_tolerating_duplicate(
                &self.write_pool,
                "ALTER TABLE pipeline_trigger_requests ADD COLUMN pipeline_id TEXT",
            )
            .await?;
            // The old active-triggers index keyed on (repo_id, new_hash)
            // only; drop it so the widened replacement can be created. The
            // process that lost the race above reaches this line too, and
            // the drop is idempotent: whichever process creates the
            // widened index last leaves it in place.
            sqlx::query("DROP INDEX IF EXISTS idx_trigger_requests_active")
                .execute(&self.write_pool)
                .await
                .map_err(|e| {
                    Error::database(format!(
                        "failed to drop superseded trigger dedup index: {e}"
                    ))
                })?;
        }

        // At most one in-flight trigger per (repository, commit, pipeline):
        // the API and the webhook both fire on the same push, and the
        // correlation window can answer `queued` to one of them while the
        // other is still cloning — without this index every retry minted
        // another duplicate run for the same commit. Completed and failed
        // rows are excluded so an explicit re-trigger (manual re-run of an
        // old commit) stays possible. The pipeline id is part of the key so
        // two explicit pipelines on one commit can both run (G1). SQLite
        // treats NULLs as distinct in a UNIQUE index, so the key uses a
        // COALESCE expression: push triggers (NULL pipeline) dedup on
        // (repo_id, hash, '') exactly as the pre-G1 (repo_id, hash) index
        // did, while explicit pipelines dedup per id.
        sqlx::query(
            r#"
            CREATE UNIQUE INDEX IF NOT EXISTS idx_trigger_requests_active
            ON pipeline_trigger_requests(
                repo_id,
                new_hash,
                COALESCE(pipeline_id, '')
            )
            WHERE status IN ('pending', 'processing')
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create trigger request index: {e}")))?;

        // The trigger-request sweep claims stale rows by status and age.
        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_trigger_requests_status
            ON pipeline_trigger_requests(status, updated_at)
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| {
            Error::database(format!(
                "failed to create trigger request status index: {e}"
            ))
        })?;

        // Refresh tokens: long-lived, revocable session credentials. Only
        // the SHA-256 digest is stored (unsalted: the token is 244-bit
        // random, so a leak cannot be reversed and equality lookup needs a
        // deterministic digest) — a database leak must not yield usable
        // credentials. Old databases gain
        // the table on first boot after upgrade; tokens issued before the
        // upgrade simply don't exist, which is the correct state.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS refresh_tokens (
                id TEXT PRIMARY KEY,
                user_id TEXT NOT NULL,
                token_hash TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                revoked_at TEXT,
                FOREIGN KEY (user_id) REFERENCES users(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create refresh_tokens table: {e}")))?;

        // The login/refresh paths look tokens up by exact hash.
        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_refresh_tokens_hash
            ON refresh_tokens(token_hash)
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create refresh token index: {e}")))?;

        // Create runners table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS runners (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                runner_type TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'offline',
                capacity INTEGER NOT NULL DEFAULT 1,
                storage_domain TEXT NOT NULL DEFAULT 'default',
                paused INTEGER NOT NULL DEFAULT 0,
                pause_generation INTEGER NOT NULL DEFAULT 0,
                labels TEXT NOT NULL DEFAULT '[]',
                last_heartbeat TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create runners table: {e}")))?;

        execute_tolerating_duplicate(
            &self.write_pool,
            "ALTER TABLE runners ADD COLUMN paused INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        execute_tolerating_duplicate(
            &self.write_pool,
            "ALTER TABLE runners ADD COLUMN storage_domain TEXT NOT NULL DEFAULT 'default'",
        )
        .await?;
        execute_tolerating_duplicate(
            &self.write_pool,
            "ALTER TABLE runners ADD COLUMN pause_generation INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        execute_tolerating_duplicate(
            &self.write_pool,
            "ALTER TABLE runners ADD COLUMN labels TEXT NOT NULL DEFAULT '[]'",
        )
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS runner_drain_receipts (runner_id TEXT PRIMARY KEY REFERENCES runners(id) ON DELETE CASCADE, generation INTEGER NOT NULL, active_job_ids TEXT NOT NULL, owned_container_ids TEXT NOT NULL, acknowledged_at TEXT NOT NULL)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|error| Error::database(format!("failed to create runner drain receipts: {error}")))?;

        // Runner names are stable identities: registration adopts the row
        // that already carries the name (RunnerQueries::register_or_refresh).
        // Databases created before that contract hold one row per restart of
        // the same runner. Keep the newest row per name under the
        // operator-facing name and rename the older duplicates so their audit
        // records survive the unique index below. RFC3339 timestamps compare
        // lexicographically, so the concatenated key orders by recency with
        // the row id as a deterministic tiebreaker.
        //
        // This runs on every boot, so it must not write when there is nothing
        // to do: the old unconditional UPDATE read its snapshot from the
        // `NOT IN (SELECT ...)` subquery and then escalated to the write lock,
        // and that upgrade-to-write BUSY ignores the busy handler in WAL.
        // Under CI write churn the gateway lost that lottery on every boot
        // and crash-looped (observed 2026-09-25, 11 consecutive restarts).
        // Check read-only first, and when duplicates exist take the write
        // lock up front via BEGIN IMMEDIATE like every other write path.
        let duplicate_names = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM (SELECT name FROM runners GROUP BY name HAVING COUNT(*) > 1)",
        )
        .fetch_one(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to check duplicate runner names: {e}")))?;
        if duplicate_names > 0 {
            let mut tx = begin_immediate(&self.write_pool, "runner rename").await?;
            sqlx::query(
                r#"
                UPDATE runners SET name = name || '-legacy-' || id
                WHERE updated_at || id NOT IN (
                    SELECT MAX(updated_at || id) FROM runners GROUP BY name
                )
                "#,
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                Error::database(format!("failed to rename duplicate runner names: {e}"))
            })?;
            tx.commit()
                .await
                .map_err(|e| Error::database(format!("failed to commit runner rename: {e}")))?;
        }
        sqlx::query("CREATE UNIQUE INDEX IF NOT EXISTS idx_runners_name ON runners(name)")
            .execute(&self.write_pool)
            .await
            .map_err(|e| Error::database(format!("failed to create runners name index: {e}")))?;

        // Detect the legacy layout before CREATE/ALTER adds the new column.
        // Old `working_dir` values were host workspace paths. Keep them in
        // that legacy column and backfill the explicit workspace path.
        let prior_job_columns = sqlx::query("PRAGMA table_info(jobs)")
            .fetch_all(&self.write_pool)
            .await
            .map_err(|e| Error::database(format!("failed to inspect jobs schema: {e}")))?;
        let had_jobs_table = !prior_job_columns.is_empty();
        let had_workspace_path = prior_job_columns.iter().any(|row| {
            row.try_get::<String, _>("name")
                .is_ok_and(|name| name == "workspace_path")
        });

        // Create jobs table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                pipeline_run_id TEXT NOT NULL,
                name TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                runner_id TEXT,
                started_at TEXT,
                finished_at TEXT,
                retry_count INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                commands TEXT NOT NULL DEFAULT '[]',
                image TEXT NOT NULL DEFAULT 'rust:latest',
                workspace_path TEXT,
                container_working_dir TEXT,
                step_working_directories TEXT NOT NULL DEFAULT '[]',
                working_dir TEXT,
                timeout_secs INTEGER NOT NULL DEFAULT 300,
                runs_on TEXT NOT NULL DEFAULT '[]',
                result_json TEXT,
                FOREIGN KEY (pipeline_run_id) REFERENCES pipeline_runs(id),
                FOREIGN KEY (runner_id) REFERENCES runners(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create jobs table: {e}")))?;

        // Additive migration for databases created before job definitions and
        // receipts were persisted. SQLite has no portable IF NOT EXISTS form
        // for ADD COLUMN, so tolerate only the known duplicate-column case.
        for statement in [
            "ALTER TABLE jobs ADD COLUMN commands TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE jobs ADD COLUMN image TEXT NOT NULL DEFAULT 'rust:latest'",
            "ALTER TABLE jobs ADD COLUMN workspace_path TEXT",
            "ALTER TABLE jobs ADD COLUMN container_working_dir TEXT",
            "ALTER TABLE jobs ADD COLUMN step_working_directories TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE jobs ADD COLUMN working_dir TEXT",
            "ALTER TABLE jobs ADD COLUMN timeout_secs INTEGER NOT NULL DEFAULT 300",
            "ALTER TABLE jobs ADD COLUMN result_json TEXT",
            "ALTER TABLE jobs ADD COLUMN lease_token TEXT",
            "ALTER TABLE jobs ADD COLUMN lease_generation INTEGER NOT NULL DEFAULT 0",
            // Per-job liveness proof (issue #243): the runner refreshes this
            // while the job executes, so fencing waits for the JOB to go
            // quiet instead of judging from the runner's global heartbeat,
            // which starves under host load while the build is healthy.
            "ALTER TABLE jobs ADD COLUMN heartbeat_at TEXT",
            // Execution lane (#338): fast/standard/heavy/background. The
            // assigner consults this for per-lane admission and reserved
            // capacity; 'standard' keeps pre-lane rows dispatchable.
            "ALTER TABLE jobs ADD COLUMN lane TEXT NOT NULL DEFAULT 'standard'",
            // Durable queue-reason (#338): why the assigner last deferred
            // this job (lane_limit, fast_reserved_capacity, ...). NULL once the
            // job is assigned; surfaced in queue status so a queued job
            // explains its wait instead of just reading 'queued'.
            "ALTER TABLE jobs ADD COLUMN deferred_reason TEXT",
            // Capability requirements (DRS-505): JSON array of runner labels
            // a job requires. '[]' matches every runner, keeping pre-505
            // rows dispatchable unchanged.
            "ALTER TABLE jobs ADD COLUMN runs_on TEXT NOT NULL DEFAULT '[]'",
        ] {
            execute_tolerating_duplicate(&self.write_pool, statement).await?;
        }
        if had_jobs_table && !had_workspace_path {
            sqlx::query(
                "UPDATE jobs SET workspace_path = working_dir WHERE working_dir IS NOT NULL",
            )
            .execute(&self.write_pool)
            .await
            .map_err(|e| {
                Error::database(format!("failed to migrate legacy job workspace paths: {e}"))
            })?;
        }

        // Create artifacts table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS artifacts (
                id TEXT PRIMARY KEY,
                job_id TEXT NOT NULL,
                name TEXT NOT NULL,
                path TEXT NOT NULL,
                checksum TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                FOREIGN KEY (job_id) REFERENCES jobs(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create artifacts table: {e}")))?;

        // Append-only, bounded runner log chunks. The lease fields are not
        // duplicated here: every append is authorized against the current
        // job row in JobQueries, so reassigned runners cannot append late
        // output from an old execution.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS job_log_chunks (
                job_id TEXT NOT NULL,
                sequence INTEGER NOT NULL,
                chunk TEXT NOT NULL,
                created_at TEXT NOT NULL,
                PRIMARY KEY (job_id, sequence),
                FOREIGN KEY (job_id) REFERENCES jobs(id) ON DELETE CASCADE
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create job log chunks table: {e}")))?;

        // Create events table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS events (
                id TEXT PRIMARY KEY,
                event_type TEXT NOT NULL,
                payload TEXT NOT NULL,
                created_at TEXT NOT NULL,
                delivery_token TEXT,
                delivery_until TEXT,
                delivery_attempts INTEGER NOT NULL DEFAULT 0
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create events table: {e}")))?;

        // Durable CI event delivery claims must survive a process restart.
        // Older databases predate the lease columns, so add them idempotently.
        for statement in [
            "ALTER TABLE events ADD COLUMN delivery_token TEXT",
            "ALTER TABLE events ADD COLUMN delivery_until TEXT",
            "ALTER TABLE events ADD COLUMN delivery_attempts INTEGER NOT NULL DEFAULT 0",
        ] {
            execute_tolerating_duplicate(&self.write_pool, statement).await?;
        }

        // Operator submissions use a durable idempotency record so retries
        // after a client timeout cannot create a second executable job.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS job_idempotency_keys (
                scope TEXT NOT NULL,
                idempotency_key TEXT NOT NULL,
                request_fingerprint TEXT NOT NULL,
                job_id TEXT NOT NULL,
                created_at TEXT NOT NULL,
                PRIMARY KEY (scope, idempotency_key)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create job idempotency table: {e}")))?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS publication_outbox (
                id TEXT PRIMARY KEY,
                job_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                kind TEXT NOT NULL,
                payload TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('pending', 'in_flight', 'published', 'retryable', 'permanent_failure')),
                attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
                next_attempt_at TEXT NOT NULL,
                claim_token TEXT,
                claim_until TEXT,
                external_id TEXT,
                last_error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE (job_id, provider, kind)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create publication outbox: {e}")))?;

        // Review runs (ADR 20260905 code review contract, R3). Mirrors the
        // PostgreSQL migration in migrations/002_review_domain.sql using this
        // file's SQLite conventions: TEXT ids, RFC3339 TEXT timestamps, and
        // enforced foreign keys. The idempotency key is UNIQUE so retries can
        // create-or-get a single run per key; a matching key against a
        // different head SHA is a typed conflict handled in ReviewQueries.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS review_runs (
                id TEXT PRIMARY KEY,
                repo_id TEXT REFERENCES repositories(id) ON DELETE SET NULL,
                base_sha TEXT NOT NULL,
                head_sha TEXT NOT NULL,
                idempotency_key TEXT NOT NULL UNIQUE
                    CHECK (length(idempotency_key) > 0 AND length(idempotency_key) <= 128),
                status TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'running', 'succeeded', 'failed', 'cancelled')),
                attempt INTEGER NOT NULL DEFAULT 1,
                receipt_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create review_runs table: {e}")))?;

        // Review findings (ADR R4/R5). Content-addressed fingerprints are
        // unique per run so retried ingestion is idempotent, and the
        // line-position invariant is enforced in the database: a `line`
        // position must carry a 1-based line; every other status must carry
        // no line.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS review_findings (
                id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL REFERENCES review_runs(id) ON DELETE CASCADE,
                source TEXT NOT NULL,
                fingerprint TEXT NOT NULL,
                path TEXT NOT NULL,
                line INTEGER,
                severity TEXT NOT NULL,
                category TEXT NOT NULL,
                title TEXT NOT NULL,
                message TEXT NOT NULL,
                evidence TEXT,
                confidence TEXT NOT NULL,
                position_status TEXT NOT NULL
                    CHECK (position_status IN ('line', 'file', 'deleted', 'unavailable')),
                disposition TEXT NOT NULL DEFAULT 'pending',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                CHECK (
                    (position_status = 'line' AND line IS NOT NULL AND line >= 1)
                    OR (position_status <> 'line' AND line IS NULL)
                ),
                UNIQUE (run_id, fingerprint)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create review_findings table: {e}")))?;

        sqlx::query("CREATE INDEX IF NOT EXISTS idx_review_runs_repo ON review_runs(repo_id)")
            .execute(&self.write_pool)
            .await
            .map_err(|e| Error::database(format!("failed to create idx_review_runs_repo: {e}")))?;

        sqlx::query("CREATE INDEX IF NOT EXISTS idx_review_runs_status ON review_runs(status)")
            .execute(&self.write_pool)
            .await
            .map_err(|e| {
                Error::database(format!("failed to create idx_review_runs_status: {e}"))
            })?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_review_findings_run ON review_findings(run_id)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_review_findings_run: {e}")))?;

        // Create indexes for performance
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status)")
            .execute(&self.write_pool)
            .await
            .map_err(|e| Error::database(format!("failed to create idx_jobs_status: {e}")))?;

        // The 60 s timeout watchdog scans exactly this shape every pass
        // (`WHERE status = 'running' AND started_at IS NOT NULL`), and under
        // load each unindexed pass added minutes of drift to timeout
        // enforcement on top of the interval itself. The partial index keeps
        // the scan proportional to the number of live jobs, not the table.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_jobs_running_started ON jobs(started_at) WHERE status = 'running'",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| {
            Error::database(format!("failed to create idx_jobs_running_started: {e}"))
        })?;

        // Same story for the evidence-strand sweep (F31 residual): it selects
        // non-terminal rows carrying terminal evidence on every watchdog pass.
        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_jobs_stranded_evidence
            ON jobs(finished_at)
            WHERE finished_at IS NOT NULL
              AND status IN ('pending', 'queued', 'assigned', 'running')
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| {
            Error::database(format!("failed to create idx_jobs_stranded_evidence: {e}"))
        })?;

        sqlx::query("CREATE INDEX IF NOT EXISTS idx_jobs_pipeline_run_id ON jobs(pipeline_run_id)")
            .execute(&self.write_pool)
            .await
            .map_err(|e| {
                Error::database(format!("failed to create idx_jobs_pipeline_run_id: {e}"))
            })?;

        sqlx::query("CREATE INDEX IF NOT EXISTS idx_pipeline_runs_pipeline_id ON pipeline_runs(pipeline_id)")
            .execute(&self.write_pool)
            .await
            .map_err(|e| Error::database(format!("failed to create idx_pipeline_runs_pipeline_id: {e}")))?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_repositories_owner_id ON repositories(owner_id)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_repositories_owner_id: {e}")))?;

        // The queue dispatcher polls `WHERE status = 'queued' ORDER BY
        // created_at ASC` on every dispatch cycle. With only the
        // single-column status index, SQLite had to sort the whole queued
        // set on every pass; under the 2026-10-21 backlog (3643 queued
        // rows) that scan took 16-114 s per pass and starved the runner's
        // 30 s client timeout. The composite index makes the poll an
        // index-only range scan that is already in the required order.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_jobs_status_created ON jobs(status, created_at)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_jobs_status_created: {e}")))?;

        // The reconciliation sweep and the engine rebuild read the
        // non-terminal runs on every pass. Listing them through the
        // full table and skipping the terminal ones in Rust meant a
        // full scan of every run ever recorded on a loop that runs
        // continuously. The partial index holds exactly the rows those
        // sweeps can act on, already ordered oldest first.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_pipeline_runs_nonterminal \
             ON pipeline_runs(created_at ASC) \
             WHERE status NOT IN ('succeeded', 'failed', 'cancelled', 'timed_out', 'timeout', 'timed-out')",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_pipeline_runs_nonterminal: {e}")))?;

        // The git server's outbox poll filters on event_type and orders by
        // created_at; without an index on event_type it read every payload
        // in the table on every 2 s pass (measured 190 s per pass).
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_events_type_created ON events(event_type, created_at)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_events_type_created: {e}")))?;

        // The delivery poll only ever looks at the two CI trigger event
        // types; a partial index keeps that sweep proportional to the
        // outbox rather than to the event history.
        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_events_delivery
            ON events(created_at)
            WHERE event_type IN ('ci.trigger.pending', 'ci.trigger.delivering')
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_events_delivery: {e}")))?;

        // The API's pipeline-run listing orders by created_at DESC over
        // every run (measured 93-549 s for 7659 rows).
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_pipeline_runs_created ON pipeline_runs(created_at DESC)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_pipeline_runs_created: {e}")))?;

        // The per-repository listing filters on repo_id and orders by
        // created_at DESC; without it every repository-scoped read scanned
        // the whole run table.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_pipeline_runs_repo_created ON pipeline_runs(repo_id, created_at DESC)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| {
            Error::database(format!("failed to create idx_pipeline_runs_repo_created: {e}"))
        })?;

        // Permanently-failed CI triggers land here instead of being silently
        // dropped (git-server dead_letter_cleanup_loop purges entries older
        // than 30 days). The table was written to and deleted from by the
        // git-server but never created here, so every cleanup pass failed
        // with "no such table" and a dead trigger could not be persisted.
        // Mirrors migrations/002_dead_letter.sql in SQLite conventions.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS ci_trigger_dead_letter (
                id TEXT PRIMARY KEY,
                payload TEXT NOT NULL,
                created_at TEXT NOT NULL,
                retry_count INTEGER NOT NULL DEFAULT 0,
                last_error TEXT
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| {
            Error::database(format!(
                "failed to create ci_trigger_dead_letter table: {e}"
            ))
        })?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_dead_letter_created ON ci_trigger_dead_letter(created_at DESC)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_dead_letter_created: {e}")))?;

        // Create ref_versions table for pack reuse across branches
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS ref_versions (
                id TEXT PRIMARY KEY,
                repo_id TEXT NOT NULL,
                ref_name TEXT NOT NULL,
                tip_commit TEXT NOT NULL,
                pack_id TEXT NOT NULL,
                parent_ref_version_id TEXT,
                created_at TEXT NOT NULL,
                FOREIGN KEY (repo_id) REFERENCES repositories(id),
                FOREIGN KEY (parent_ref_version_id) REFERENCES ref_versions(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create ref_versions table: {e}")))?;

        // Index for efficient ref version lookups
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_ref_versions_repo_ref ON ref_versions(repo_id, ref_name, created_at DESC)"#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_ref_versions_repo_ref: {e}")))?;

        // Index for pack ID lookups
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_ref_versions_pack_id ON ref_versions(pack_id)"#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create idx_ref_versions_pack_id: {e}")))?;

        // Durable cron schedules: time-based pipeline triggers managed via
        // the /api/cron-schedules surface. The CI service's firing ticker
        // consumes due rows; `last_fired_at` makes the tick idempotent.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS cron_schedules (
                id TEXT PRIMARY KEY,
                repo_id TEXT NOT NULL,
                pipeline_id TEXT,
                expression TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                last_fired_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                FOREIGN KEY (repo_id) REFERENCES repositories(id),
                FOREIGN KEY (pipeline_id) REFERENCES pipelines(id)
            )
            "#,
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| Error::database(format!("failed to create cron_schedules table: {e}")))?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_cron_schedules_enabled ON cron_schedules(enabled)",
        )
        .execute(&self.write_pool)
        .await
        .map_err(|e| {
            Error::database(format!("failed to create idx_cron_schedules_enabled: {e}"))
        })?;

        tracing::info!("database migrations completed successfully");
        Ok(())
    }

    /// Check database health
    pub async fn health_check(&self) -> Result<()> {
        sqlx::query("SELECT 1")
            .execute(&self.write_pool)
            .await
            .map_err(|e| Error::database(format!("health check failed: {e}")))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn connect_with_retry_retries_a_timed_out_connect() {
        // A cold WAL create under load can outrun the acquire timeout; the
        // connect is retried instead of failing the caller.
        let attempts = AtomicUsize::new(0);
        let pool = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
            .await
            .unwrap();
        let result = connect_with_retry(|| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            let pool = pool.clone();
            async move {
                if attempt < CONNECT_ATTEMPTS {
                    Err(sqlx::Error::PoolTimedOut)
                } else {
                    Ok(pool)
                }
            }
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), CONNECT_ATTEMPTS);
    }

    #[tokio::test]
    async fn connect_with_retry_does_not_retry_other_failures() {
        // Only a timeout is worth a second attempt: every other error is a
        // verdict about the URL or the file, and retrying it just delays
        // the report.
        let attempts = AtomicUsize::new(0);
        let result: std::result::Result<SqlitePool, sqlx::Error> = connect_with_retry(|| {
            attempts.fetch_add(1, Ordering::SeqCst);
            async { Err(sqlx::Error::RowNotFound) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_memory_pool_creation() {
        let pool = Pool::memory().await;
        assert!(pool.is_ok());
    }

    #[tokio::test]
    async fn test_migrations() {
        let pool = Pool::memory().await.unwrap();
        let result = pool.migrate().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn ci_trigger_dead_letter_table_is_created_by_migrate() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let table = sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'ci_trigger_dead_letter'",
        )
        .fetch_optional(pool.pool())
        .await
        .unwrap();
        assert_eq!(table.as_deref(), Some("ci_trigger_dead_letter"));
        // The git-server cleanup loop deletes by created_at; the index must
        // exist so the purge stays proportional to the table.
        let index = sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_dead_letter_created'",
        )
        .fetch_optional(pool.pool())
        .await
        .unwrap();
        assert_eq!(index.as_deref(), Some("idx_dead_letter_created"));
    }

    #[tokio::test]
    async fn legacy_runner_table_gains_pause_storage_and_drain_columns() {
        let pool = Pool::memory().await.unwrap();
        sqlx::query(
            "CREATE TABLE runners (id TEXT PRIMARY KEY, name TEXT NOT NULL, runner_type TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'offline', capacity INTEGER NOT NULL DEFAULT 1, labels TEXT NOT NULL DEFAULT '[]', last_heartbeat TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        pool.migrate().await.unwrap();
        let columns = sqlx::query("PRAGMA table_info(runners)")
            .fetch_all(pool.pool())
            .await
            .unwrap();
        let names = columns
            .iter()
            .map(|row| row.try_get::<String, _>("name").unwrap())
            .collect::<Vec<_>>();
        assert!(names.iter().any(|name| name == "paused"));
        assert!(names.iter().any(|name| name == "storage_domain"));
        assert!(names.iter().any(|name| name == "pause_generation"));
        let receipt_table = sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'runner_drain_receipts'",
        )
        .fetch_optional(pool.pool())
        .await
        .unwrap();
        assert_eq!(receipt_table.as_deref(), Some("runner_drain_receipts"));
    }

    #[tokio::test]
    async fn test_event_delivery_lease_columns_are_idempotently_migrated() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        // A restart runs the migration path again. It must tolerate the
        // already-present lease columns rather than failing startup.
        pool.migrate().await.unwrap();
        let columns = sqlx::query("PRAGMA table_info(events)")
            .fetch_all(pool.pool())
            .await
            .unwrap();
        let names = columns
            .iter()
            .map(|row| row.try_get::<String, _>("name").unwrap())
            .collect::<Vec<_>>();
        assert!(names.iter().any(|name| name == "delivery_token"));
        assert!(names.iter().any(|name| name == "delivery_until"));
        assert!(names.iter().any(|name| name == "delivery_attempts"));

        let runner_columns = sqlx::query("PRAGMA table_info(runners)")
            .fetch_all(pool.pool())
            .await
            .unwrap();
        let runner_names = runner_columns
            .iter()
            .map(|row| row.try_get::<String, _>("name").unwrap())
            .collect::<Vec<_>>();
        assert!(runner_names.iter().any(|name| name == "paused"));
        assert!(runner_names.iter().any(|name| name == "storage_domain"));
    }

    #[tokio::test]
    async fn test_health_check() {
        let pool = Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let result = pool.health_check().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_pool_new_with_memory_url() {
        // Test with explicit memory URL
        let pool = Pool::new("sqlite::memory:").await;
        assert!(pool.is_ok());
    }

    /// Concurrent writers must queue, not fail: the scheduler (lease sync),
    /// gateway, and runner log appends all write to one file. Pins WAL mode,
    /// a busy timeout, and enforced foreign keys on file-backed pools.
    #[tokio::test]
    async fn test_file_pool_enables_concurrency_pragmas() {
        let db_path =
            std::env::temp_dir().join(format!("gitforge-pragma-test-{}.db", uuid::Uuid::new_v4()));
        let pool = Pool::new(&db_path.to_string_lossy()).await.unwrap();

        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(
            journal_mode, "wal",
            "file pools must use WAL for concurrent readers"
        );

        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert!(
            busy_timeout > 0,
            "writers must wait on locks instead of failing"
        );

        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1, "foreign keys must be enforced");

        // Two pooled writers inserting concurrently must both succeed.
        pool.migrate().await.unwrap();
        let (left, right) = tokio::join!(
            sqlx::query("INSERT INTO events (id, event_type, payload, created_at) VALUES ('a', 't', '{}', '2026-01-01T00:00:00Z')").execute(pool.pool()),
            sqlx::query("INSERT INTO events (id, event_type, payload, created_at) VALUES ('b', 't', '{}', '2026-01-01T00:00:00Z')").execute(pool.pool()),
        );
        assert!(
            left.is_ok() && right.is_ok(),
            "concurrent writes must not fail with SQLITE_BUSY"
        );

        drop(pool);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    }

    /// A boot must not fail because a concurrent boot applied the same
    /// schema change first. The release cutover starts the stateless pair
    /// together, so two services really do race on the same ADD COLUMN.
    #[tokio::test]
    async fn test_add_column_tolerates_a_concurrent_winner() {
        let pool = Pool::memory().await.unwrap();
        sqlx::query("CREATE TABLE race (id TEXT PRIMARY KEY)")
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(
            execute_tolerating_duplicate(pool.pool(), "ALTER TABLE race ADD COLUMN c TEXT")
                .await
                .unwrap(),
            "the first caller adds the column"
        );
        assert!(
            !execute_tolerating_duplicate(pool.pool(), "ALTER TABLE race ADD COLUMN c TEXT")
                .await
                .unwrap(),
            "a caller that lost the race must not fail its boot"
        );
    }

    /// Whole-schema concurrency: three services migrating the same file at
    /// once must all succeed. This is the release cutover's actual shape,
    /// and the widened trigger-dedup index must survive the race.
    #[tokio::test]
    async fn test_concurrent_migrations_all_succeed() {
        let db_path =
            std::env::temp_dir().join(format!("gitforge-migrate-race-{}.db", uuid::Uuid::new_v4()));
        let url = db_path.to_string_lossy().to_string();
        // Create the file first: this test is about the migration race,
        // not about two processes racing to create the database file
        // itself (which is a different, connect-time lock).
        {
            let pool = Pool::new(&url).await.unwrap();
            sqlx::query("CREATE TABLE IF NOT EXISTS marker (id TEXT PRIMARY KEY)")
                .execute(pool.pool())
                .await
                .unwrap();
        }
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let url = url.clone();
            tasks.push(tokio::spawn(async move {
                let pool = Pool::new(&url).await.unwrap();
                pool.migrate().await
            }));
        }
        for task in tasks {
            task.await
                .unwrap()
                .expect("a concurrent migration must not fail");
        }
        let pool = Pool::new(&url).await.unwrap();
        let columns = sqlx::query("PRAGMA table_info(pipeline_trigger_requests)")
            .fetch_all(pool.pool())
            .await
            .unwrap();
        let names = columns
            .iter()
            .map(|row| row.try_get::<String, _>("name").unwrap())
            .collect::<Vec<_>>();
        assert!(names.iter().any(|name| name == "pipeline_id"));
        drop(pool);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    }

    #[test]
    fn test_pool_clone() {
        // Pool is Clone, verify it can be cloned
        // We can't clone without &self but we can verify the type is Clone
        fn assert_clone<T: Clone>() {}
        assert_clone::<Pool>();
    }
}
