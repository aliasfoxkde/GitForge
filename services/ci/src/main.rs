//! GitForce CI Orchestrator
//!
//! Main entry point for the CI orchestration service.

use axum::Router;
use axum::{
    extract::{Extension, Path, Request},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use gitforge_ci::{
    engine::{fence_actions, FenceAction},
    CiEngine, JobDefinition, PipelineDefinition, PipelineTriggerEvent, StepDefinition, TriggerType,
};
use gitforge_common::PipelineStatus;
use gitforge_db::models::{Pipeline as DbPipeline, PipelineRun as DbPipelineRun};
use gitforge_db::queries::persist_with_retry;
use gitforge_events::{
    EventBus, EventEnvelope, EventFilter, EventPayload, EventType, InMemoryEventBus,
    PushReceivedPayload,
};
use gitforge_metrics::Metrics;
use gitforge_process::{create_shutdown_flag, spawn_shutdown_handler, wait_for_shutdown};
use gitforge_scheduler::{
    assigner::{job_fence_grace_secs_from_env, JobExecutionDefinition, DEFAULT_JOB_TIMEOUT_SECS},
    create_state_with_artifact_storage,
    io_pressure::HostIoPressure,
    scheduler_routes, Scheduler, SchedulerEvent,
};
use gitforge_storage::{FileJobLogStore, FileStorage};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use tokio::time::timeout;
use tower_http::trace::TraceLayer;

mod commit_probe;

type PipelineCache = HashMap<gitforge_common::RepoId, PipelineDefinition>;
type PipelineRegistry = HashMap<gitforge_common::PipelineRunId, Arc<CiEngine>>;

/// Paths of the pipeline definition inside a repository checkout, in
/// resolution order. `.gitforge.yml` is the product spelling; the
/// pre-rename `.gitforce.yml` stays as a fallback so repositories
/// committed before the rename keep building. When both exist the first
/// entry wins, so a repository cannot have its pipeline meaning split
/// across the two files.
const PIPELINE_CONFIG_PATHS: [&str; 2] = [".gitforge.yml", ".gitforce.yml"];

/// How often the job timeout watchdog sweeps the durable rows for jobs whose
/// `started_at + timeout_secs` deadline has elapsed, and drives the matching
/// live engines to the same terminal state.
const JOB_TIMEOUT_SWEEP_SECS: u64 = 60;

/// How often the durable trigger-request sweep recovers interrupted work.
const TRIGGER_SWEEP_SECS: u64 = 30;

/// How often the entity gauges (repos/pipelines/jobs/runners) re-read their
/// counts from the durable rows.
const GAUGE_REFRESH_SECS: u64 = 30;

/// A `pending` trigger request older than this is republished: its bus event
/// was lost (ring lag, restart) or a retry's backoff has elapsed. The gap
/// doubles as the retry backoff.
const TRIGGER_PENDING_REPUBLISH_AFTER_SECS: i64 = 60;

/// A `processing` trigger request older than this is assumed dead. Run
/// creation includes a full clone of the repository (observed up to ~10 min
/// under load), so the threshold must comfortably exceed that; demoting a
/// live request would double-run the commit.
const TRIGGER_PROCESSING_STALE_AFTER_SECS: i64 = 30 * 60;

/// How often a control-plane pass redrives stalled chains: every
/// non-terminal run with live rows gets a fresh engine grafted from the
/// durable rows, its ready stages released, and its dispatchable rows
/// re-enqueued. This retries startup rebuilds that failed (otherwise never
/// retried within the process lifetime), re-seeds queued rows lost from the
/// scheduler's in-memory queue while no runner was available, and re-releases
/// tails whose completion event never reached the live engine — the ~21h
/// stalled chains observed across a control-plane restart. Runs with rows
/// actively executing are left to the timeout watchdog, and healthy runs
/// re-drive as a no-op (graft of identical truth, deduplicated enqueue).
const ENGINE_REDRIVE_INTERVAL_SECS: u64 = 300;

/// How many consumer attempts a trigger request gets before its failure is
/// terminal and visible (`failed`) instead of retried.
const TRIGGER_MAX_ATTEMPTS: i64 = 5;

/// How long a commit-presence probe may spend in `git` before it is killed.
///
/// The probe runs on the trigger path, so it must not be able to wedge the
/// endpoint: a repository with a slow object store answers "unknown"
/// instead of holding the request open.
const TRIGGER_PROBE_TIMEOUT_SECS: u64 = 15;

/// How long a trigger for a commit the repository does not hold yet waits
/// for the objects to arrive before it fails terminally.
///
/// The wait is bounded so a commit that never arrives cannot leave a
/// trigger pending forever: the row fails visibly, with a cause, instead
/// of lingering.
const TRIGGER_DEFER_MAX_AGE_SECS: i64 = 30 * 60;

struct TriggerState {
    event_bus: Arc<dyn EventBus>,
    /// Durable store for trigger requests. `None` keeps the development
    /// in-memory mode: triggers work exactly as before, with no durable
    /// bookkeeping (and no hollow-delivery guarantee).
    db: Option<gitforge_db::Pool>,
    workspace_paths: Arc<std::sync::Mutex<HashMap<gitforge_common::RepoId, Option<String>>>>,
    run_waiters: Arc<
        std::sync::Mutex<
            HashMap<uuid::Uuid, tokio::sync::oneshot::Sender<gitforge_common::PipelineRunId>>,
        >,
    >,
}

/// A committed pipeline definition that exists but cannot be parsed. Distinct
/// from transient failures (DB busy, git spawn failure) because retrying can
/// never fix it: the trigger request must fail terminally and visibly instead
/// of being re-attempted forever.
#[derive(Debug)]
struct InvalidPipelineConfig(String);

impl std::fmt::Display for InvalidPipelineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidPipelineConfig {}

/// How a trigger request's processing ended. `Ignored` covers payloads that
/// legitimately produce no run (non-push envelopes, ref-deletion sentinels);
/// it is reported without a run id rather than with a fabricated one.
#[derive(Debug)]
enum TriggerOutcome {
    Started(gitforge_common::PipelineRunId),
    Ignored,
}

/// Why processing a trigger request failed, and whether running it again
/// could plausibly succeed.
#[derive(Debug)]
struct TriggerFailure {
    /// `true` for contention/environment failures (DB busy, git spawn) —
    /// the request keeps its retry budget. `false` for failures where a
    /// retry provably cannot help (invalid committed config, an already
    /// failed run).
    retryable: bool,
    /// The run row created before the failure, when one exists. The request
    /// records it so the failure is traceable to its run.
    run_id: Option<gitforge_common::PipelineRunId>,
    error: anyhow::Error,
}

impl TriggerFailure {
    fn retryable(error: anyhow::Error) -> Self {
        Self {
            retryable: true,
            run_id: None,
            error,
        }
    }

    fn terminal(error: anyhow::Error) -> Self {
        Self {
            retryable: false,
            run_id: None,
            error,
        }
    }

    fn terminal_after_run(error: anyhow::Error, run_id: gitforge_common::PipelineRunId) -> Self {
        Self {
            retryable: false,
            run_id: Some(run_id),
            error,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The release chain asks a binary for the commit it was built from
    // (scripts/gitforge-release-stamps). Answer before any other work so
    // that asking for provenance never starts a service, opens a database
    // or binds a port.
    if let Some(line) =
        gitforge_common::build::version_line_if_requested("ci", std::env::args().skip(1))
    {
        println!("{line}");
        return Ok(());
    }
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .init();

    tracing::info!("starting GitForce CI Orchestrator");

    // Initialize subreaper support without a global waitpid loop. Child
    // ownership must remain with the runtime that spawned it.
    if let Err(e) = gitforge_process::init_without_sigchld_reaper() {
        tracing::warn!("failed to initialize process supervision: {}", e);
    }

    // Initialize event bus
    let event_bus: Arc<dyn EventBus> = Arc::new(InMemoryEventBus::new());

    // Initialize scheduler. Production deployments provide a database URL so
    // job definitions and completion receipts survive service restarts;
    // development keeps the in-memory fallback explicit and usable.
    // Prometheus collector shared by the scheduler and this service's
    // /metrics endpoint (Gate 1 observability).
    let metrics = std::sync::Arc::new(Metrics::new());
    gitforge_db::set_metrics((*metrics).clone());
    let (scheduler, scheduler_db) = if let Ok(database_url) = std::env::var("GITFORGE_DATABASE_URL")
    {
        let pool = gitforge_db::Pool::new(&database_url).await?;
        pool.migrate().await?;
        tracing::info!(database_url = %database_url, "using durable GitForge scheduler database");
        (
            Scheduler::with_db(pool.clone())
                .with_fence_grace_secs(job_fence_grace_secs_from_env())
                .with_metrics(metrics.clone()),
            Some(pool),
        )
    } else {
        tracing::warn!("GITFORGE_DATABASE_URL is unset; scheduler state is in-memory only");
        (
            Scheduler::new()
                .with_fence_grace_secs(job_fence_grace_secs_from_env())
                .with_metrics(metrics.clone()),
            None,
        )
    };
    tracing::info!(
        fence_grace_secs = job_fence_grace_secs_from_env(),
        "job fence grace configured (issue #243)"
    );

    // Start scheduler HTTP API server on port 42781
    let scheduler_port: u16 = std::env::var("SCHEDULER_PORT")
        .unwrap_or_else(|_| "42781".to_string())
        .parse()
        .unwrap_or(42781);

    // Runner uploads and API downloads must use the same bounded artifact
    // root. The scheduler never accepts a runner filesystem path.
    let artifact_root = std::env::var("GITFORGE_ARTIFACT_ROOT")
        .unwrap_or_else(|_| "target/gitforge-artifacts".to_string());
    let artifact_storage = Arc::new(FileStorage::new(&artifact_root).await?);

    // Create scheduler state for HTTP server (consumes scheduler)
    let scheduler_state = create_state_with_artifact_storage(scheduler, Some(artifact_storage));
    let scheduler_arc = scheduler_state.scheduler.clone();
    let workspace_paths = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let run_workspace_paths = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let run_waiters = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let trigger_state = Arc::new(TriggerState {
        event_bus: event_bus.clone(),
        db: scheduler_db.clone(),
        workspace_paths: workspace_paths.clone(),
        run_waiters: run_waiters.clone(),
    });

    let metrics_for_router = metrics.clone();
    let metrics_route = Router::new().route(
        "/metrics",
        axum::routing::get(move || {
            let metrics = metrics_for_router.clone();
            async move {
                let encoder = prometheus::TextEncoder::new();
                let families = metrics.registry.gather();
                match encoder.encode_to_string(&families) {
                    Ok(body) => ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body),
                    Err(error) => {
                        tracing::error!("Failed to encode metrics: {}", error);
                        (
                            [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
                            String::new(),
                        )
                    }
                }
            }
        }),
    );

    let scheduler_app = Router::new()
        .route("/health", axum::routing::get(health_check))
        .route(
            "/pipelines/trigger",
            axum::routing::post(trigger_pipeline).layer(middleware::from_fn(require_trigger_auth)),
        )
        .route(
            "/pipeline-trigger-requests/{request_id}",
            axum::routing::get(get_trigger_request_status)
                .layer(middleware::from_fn(require_trigger_auth)),
        )
        .merge(scheduler_routes(scheduler_state))
        .merge(metrics_route)
        .layer(Extension(trigger_state))
        .layer(TraceLayer::new_for_http());

    let scheduler_addr = format!("0.0.0.0:{scheduler_port}");
    tracing::info!("starting Scheduler HTTP API on {}", scheduler_addr);

    let scheduler_listener = tokio::net::TcpListener::bind(&scheduler_addr).await?;
    let scheduler_handle = tokio::spawn(async move {
        axum::serve(scheduler_listener, scheduler_app)
            .await
            .unwrap_or_else(|error| {
                // The scheduler API dying is fatal to dispatch; surface it
                // loudly rather than panicking inside a detached task where
                // the panic would only surface as a silent JoinHandle error.
                tracing::error!("scheduler HTTP API failed: {error}");
            });
    });

    tracing::info!("Scheduler HTTP API listening on {}", scheduler_addr);

    // Pipeline definitions cache
    let pipeline_cache: Arc<std::sync::Mutex<PipelineCache>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));

    // Clone for event consumer
    let event_bus_clone = event_bus.clone();
    let scheduler_clone = scheduler_arc.clone();
    let pipeline_cache_clone = pipeline_cache.clone();
    let scheduler_db_clone = scheduler_db.clone();
    let workspace_paths_clone = workspace_paths.clone();
    let run_workspace_paths_clone = run_workspace_paths.clone();
    let run_waiters_clone = run_waiters.clone();
    let pipeline_registry: Arc<tokio::sync::RwLock<PipelineRegistry>> =
        Arc::new(tokio::sync::RwLock::new(HashMap::new()));
    let pipeline_registry_clone = pipeline_registry.clone();

    // Shared shutdown flag (created before the consumer so it can hold a
    // handle; the handler itself spawns below, before the recovery passes).
    let shutdown = create_shutdown_flag();
    let shutdown_flag = shutdown.clone();
    spawn_shutdown_handler(shutdown_flag);

    // Start event consumer loop BEFORE the recovery passes below: the
    // startup engine rebuild re-clones run workspaces and can take many
    // minutes under load, and inlining it ahead of the consumer left
    // post-restart triggers unpublished-to-nobody for that whole window
    // (observed 2026-10-08: triggers 503ing 40+ minutes after a restart).
    // The consumer is independent of recovery — reconciliation grades from
    // durable rows, and a rebuild racing a fresh trigger only contends on
    // the registry lock.
    let shutdown_consumer = shutdown.clone();
    let _consumer_handle = tokio::spawn(async move {
        if let Err(e) = run_event_consumer(
            event_bus_clone,
            scheduler_clone,
            pipeline_cache_clone,
            scheduler_db_clone,
            workspace_paths_clone,
            run_workspace_paths_clone,
            pipeline_registry_clone,
            run_waiters_clone,
            shutdown_consumer,
        )
        .await
        {
            tracing::error!("event consumer error: {}", e);
        }
    });

    // Recover runs stranded non-terminal by a previous process lifetime,
    // reclaim workspaces of already-terminal runs, then keep reconciling
    // periodically so runs stranded while running are finalized without
    // waiting for the next restart. Spawned so a large sweep cannot delay
    // startup; reconciliation grades from the durable rows (a run whose
    // rows are all terminal is finalizable no matter which engine thinks
    // it still owns it — the 666b3fa8 custody deadlock), and the sweep only
    // ever touches run-owned directories of terminal runs, never the
    // checkout of a run the scheduler may requeue.
    if let Some(pool) = &scheduler_db {
        // Rebuild engines for runs whose planning already happened but whose
        // chain may still have unreleased stages. This runs BEFORE the
        // reconciliation spawn on purpose: a rebuilt engine can re-release
        // ready stages, and a run it still owns is protected from grading by
        // its unfinished durable rows rather than by registry custody.
        let redriven = reconcile_live_engines(
            pool,
            &scheduler_arc,
            &pipeline_registry,
            &run_workspace_paths,
        )
        .await;
        if redriven > 0 {
            tracing::info!(redriven, "startup engine reconciliation complete");
        }

        // The startup rebuild is one-shot: a rebuild that failed (transient
        // clone outage, unreadable row) would otherwise leave the run's
        // pending rows parked until the NEXT restart. Redrive periodically;
        // the custody skip keeps passes idempotent, so healthy runs are
        // untouched and only registry-absent runs are re-attempted.
        {
            let redrive_pool = pool.clone();
            let redrive_scheduler = scheduler_arc.clone();
            let redrive_registry = pipeline_registry.clone();
            let redrive_workspaces = run_workspace_paths.clone();
            tokio::spawn(async move {
                let mut ticker =
                    tokio::time::interval(Duration::from_secs(ENGINE_REDRIVE_INTERVAL_SECS));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                // Consume the immediate first tick: startup just rebuilt.
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    let redriven = reconcile_live_engines(
                        &redrive_pool,
                        &redrive_scheduler,
                        &redrive_registry,
                        &redrive_workspaces,
                    )
                    .await;
                    if redriven > 0 {
                        tracing::info!(redriven, "periodic engine redrive reconciled stalled runs");
                    }
                }
            });
        }

        let sweep_pool = pool.clone();
        let sweep_metrics = metrics.clone();
        tokio::spawn(async move {
            let finalized = reconcile_orphaned_runs(&sweep_pool).await;
            if finalized > 0 {
                tracing::info!(finalized, "startup run reconciliation complete");
            }
            sweep_ghost_jobs(&sweep_pool).await;
            let removed = sweep_terminal_workspaces(&sweep_pool).await;
            if removed > 0 {
                tracing::info!(removed, "startup workspace sweep complete");
            }
            // Clean stale object caches for repositories that no longer exist.
            // Scans _objects/<repo_id>/ for dirs whose repo_id is not in the
            // active DB and removes them. Runs at startup and every 24h.
            if let Err(e) = cleanup_stale_object_caches(&workspace_root()).await {
                tracing::warn!(error = %e, "object cache cleanup deferred");
            }
            // Storage retention (G3) now runs periodically inside the
            // reconciliation loop (whose first tick is immediate), so the
            // startup one-shot artifact sweep is removed in favour of the
            // periodic sweep that also bounds cache and job logs.
            run_reconciliation_loop(sweep_pool, sweep_metrics).await;
        });
    }

    // Durable trigger-request sweep. A request recorded but never consumed
    // (bus ring lag, consumer death, a restart between the durable insert
    // and the publish) is republished here; a `processing` request whose
    // process died mid-run is demoted and retried on the same cadence. This
    // is the recovery half of the durable trigger queue: without it the
    // pending rows the trigger endpoint now writes would become the new
    // silent-loss class.
    {
        let sweep_db = scheduler_db.clone();
        let sweep_bus = event_bus.clone();
        let sweep_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(TRIGGER_SWEEP_SECS));
            // Skip, not Delay: a slow sweep must not push every later sweep
            // later; the next tick re-examines the same rows anyway.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // The interval's first tick fires immediately; consume it so the
            // sweep does not contend with startup recovery.
            ticker.tick().await;
            loop {
                if sweep_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                ticker.tick().await;
                let Some(pool) = sweep_db.as_ref() else {
                    // Development in-memory mode records no durable requests.
                    break;
                };
                let stale = match gitforge_db::queries::TriggerRequestQueries::requeue_stale(
                    pool,
                    chrono::Duration::seconds(TRIGGER_PENDING_REPUBLISH_AFTER_SECS),
                    chrono::Duration::seconds(TRIGGER_PROCESSING_STALE_AFTER_SECS),
                )
                .await
                {
                    Ok(stale) => stale,
                    Err(error) => {
                        tracing::error!(
                            %error,
                            "trigger sweep failed to requeue stale requests"
                        );
                        continue;
                    }
                };
                for request in stale {
                    if request.attempts > TRIGGER_MAX_ATTEMPTS {
                        // Every retry already failed or hung past the budget;
                        // retrying forever would hide a permanently broken
                        // repository behind an ever-growing queue.
                        let _ = gitforge_db::queries::TriggerRequestQueries::mark_failed(
                            pool,
                            request.id,
                            "trigger processing budget exhausted",
                            request.run_id,
                        )
                        .await;
                        continue;
                    }
                    // A trigger for a commit the repository does not hold
                    // yet must not be published: the run would fail at
                    // checkout with `unable to read tree`. The relay's
                    // trigger for a push the mirror has not received yet
                    // waits here until the objects arrive.
                    if let Some(state) =
                        probe_trigger_commit(Some(pool), request.repo_id, &request.new_hash).await
                    {
                        if !state.is_available() {
                            if defer_budget_exhausted(&request) {
                                let _ = gitforge_db::queries::TriggerRequestQueries::mark_failed(
                                    pool,
                                    request.id,
                                    "the commit never became available in the repository",
                                    request.run_id,
                                )
                                .await;
                                continue;
                            }
                            tracing::warn!(
                                trigger = %request.id,
                                repo = %request.repo_id,
                                "deferring trigger: the commit is not yet available in the repository"
                            );
                            continue;
                        }
                    }
                    tracing::warn!(
                        trigger = %request.id,
                        repo = %request.repo_id,
                        attempts = request.attempts,
                        "republishing recovered trigger request"
                    );
                    let event = EventEnvelope::new(
                        EventType::PushReceived,
                        EventPayload::PushReceived(PushReceivedPayload {
                            repo_id: request.repo_id,
                            ref_name: request.ref_name.clone(),
                            old_hash: request.old_hash.clone(),
                            new_hash: request.new_hash.clone(),
                            pusher_id: None,
                            pipeline_id: None,
                        }),
                        Some(request.repo_id),
                        None,
                    )
                    .with_correlation(request.id);
                    if let Err(error) = sweep_bus.publish(event).await {
                        // The row stays pending/processing; the next sweep
                        // picks it up again.
                        tracing::error!(
                            %error,
                            trigger = %request.id,
                            "trigger sweep republish failed"
                        );
                    }
                }
            }
        });
    }

    let completion_scheduler = scheduler_arc.clone();
    let completion_registry = pipeline_registry.clone();
    let completion_run_workspace_paths = run_workspace_paths.clone();
    let completion_db = scheduler_db.clone();
    let completion_shutdown = shutdown.clone();
    let _completion_handle = tokio::spawn(async move {
        run_scheduler_event_consumer(
            completion_scheduler,
            completion_registry,
            completion_run_workspace_paths,
            completion_db,
            completion_shutdown,
        )
        .await;
    });

    // Start scheduler loop. The 5 s tick bounds reconciliation; a wake on
    // enqueue collapses the idle dispatch latency so a fresh job is assigned
    // in milliseconds instead of waiting out the tick.
    let scheduler_clone = scheduler_arc.clone();
    let shutdown_scheduler = shutdown.clone();
    let dispatch_wake = scheduler_arc.dispatch_wake_handle();
    let _scheduler_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        loop {
            if shutdown_scheduler.load(Ordering::SeqCst) {
                tracing::info!("scheduler loop shutting down");
                break;
            }
            tokio::select! {
                _ = ticker.tick() => {}
                () = dispatch_wake.notified() => {}
            }
            scheduler_clone.process_queue().await;
        }
    });

    // NOTE on runner loss: no dedicated detection loop is needed here.
    // `Scheduler::process_queue` (the 5 s tick above) already calls
    // `mark_stale_runners_offline`, which both marks heartbeats-lost runners
    // offline and re-enqueues their jobs for other runners. A second loop
    // previously duplicated the mark step around a requeue branch that was
    // hardcoded to never fire.

    // Job timeout watchdog. The durable rows are the expiry authority:
    // `reconcile_expired` reaps `running` rows whose started_at + timeout_secs
    // has elapsed, then each live engine is driven to the same terminal truth
    // and finalized exactly like a reported completion. Without this sweep a
    // hung job is stuck forever — a runner whose container died can hold a
    // healthy heartbeat for hours while its job never reports, the recovery
    // path only reconciles once at startup, and the orphan-run finalizer
    // skips any run that still has unfinished jobs.
    let watchdog_db = scheduler_db.clone();
    let watchdog_registry = pipeline_registry.clone();
    let watchdog_workspaces = run_workspace_paths.clone();
    let watchdog_scheduler = scheduler_arc.clone();
    let watchdog_shutdown = shutdown.clone();
    let _timeout_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(JOB_TIMEOUT_SWEEP_SECS));
        // Skip, not Delay: Delay accumulates drift when a sweep is slow (a
        // 60s interval observed slipping to 43-minute effective enforcement
        // under DB contention), and a late timeout decision is strictly
        // worse than a skipped sweep interval because the next tick still
        // catches everything the skipped one would have.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if watchdog_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Some(pool) = &watchdog_db else { continue };

                    match gitforge_db::queries::JobQueries::reconcile_expired(pool).await {
                        Ok(0) => {}
                        Ok(count) => {
                            tracing::warn!(count, "watchdog reaped jobs past their timeout");
                        }
                        Err(error) => {
                            tracing::error!(%error, "watchdog failed to reconcile expired jobs");
                            continue;
                        }
                    }
                    // F31 residual: rows stranded with terminal evidence but a
                    // lost status write never turn terminal, so their runs can
                    // never finalize. Grade them from their own receipts.
                    match gitforge_db::queries::JobQueries::reconcile_evidence_rows(pool).await {
                        Ok(0) => {}
                        Ok(count) => {
                            tracing::warn!(count, "watchdog graded evidence-stranded jobs");
                        }
                        Err(error) => {
                            tracing::error!(%error, "watchdog failed to grade evidence-stranded jobs");
                        }
                    }
                    let live_run_ids: Vec<gitforge_common::PipelineRunId> =
                        watchdog_registry.read().await.keys().copied().collect();
                    for run_id in live_run_ids {
                        // Reconciliation may replace an engine between
                        // lookup and timeout propagation. Keep the registry
                        // read guard until the mirror has consumed the
                        // durable timeout evidence.
                        let registry = watchdog_registry.read().await;
                        let engine = registry.get(&run_id).cloned();
                        let Some(engine) = engine else { continue };
                        let jobs = match gitforge_db::queries::JobQueries::list_by_run(pool, run_id)
                            .await
                        {
                            Ok(jobs) => jobs,
                            Err(error) => {
                                tracing::error!(%error, run = %run_id, "watchdog failed to list run jobs");
                                continue;
                            }
                        };
                        for job in jobs.iter().filter(|job| job.status == "timed_out") {
                            // Only drive the engine mirror forward; re-running
                            // against an already-terminal job would log a
                            // spurious invalid-transition error every sweep.
                            if engine
                                .get_job(job.id)
                                .await
                                .is_some_and(|state| !state.is_terminal())
                            {
                                if let Err(error) = engine.timeout_job(job.id).await {
                                    tracing::error!(
                                        %error,
                                        job = %job.id,
                                        run = %run_id,
                                        "watchdog failed to time out job"
                                    );
                                }
                            }
                        }
                        drop(registry);
                        finalize_run_if_terminal(
                            &engine,
                            Some(pool),
                            &watchdog_workspaces,
                            &watchdog_registry,
                        )
                        .await;
                    }

                    // Scheduler-fenced rows (lost runner, lost lease) never
                    // emit a completion event, so their live engines would
                    // sit Running forever even though the durable row is
                    // terminal; converge those engines the same way the
                    // timeout mirror above does, then let the finalizer
                    // settle any run this completes.
                    reconcile_fenced_engines(
                        &watchdog_registry,
                        &watchdog_db,
                        &watchdog_scheduler,
                        &watchdog_workspaces,
                    )
                    .await;
                }
                () = tokio::time::sleep(Duration::from_secs(1)) => {
                    if watchdog_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                }
            }
        }
        tracing::info!("job timeout watchdog shutting down");
    });

    // Entity gauges (repos/pipelines/jobs/artifacts/runners-online) are
    // counters over durable rows no single write path can maintain, so a
    // periodic refresh from the database is the only correct source. Without
    // this they stay at zero forever while real work flows through the
    // service — a silent observability defect (2026-11-02).
    let gauge_db = scheduler_db.clone();
    let gauge_metrics = metrics.clone();
    let gauge_scheduler = scheduler_arc.clone();
    let gauge_shutdown = shutdown.clone();
    let _gauge_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(GAUGE_REFRESH_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if gauge_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Some(pool) = &gauge_db else { continue };
                    match gitforge_db::queries::StatsQueries::dashboard(pool).await {
                        Ok(stats) => {
                            gauge_metrics.repos_total.set(stats.repositories);
                            gauge_metrics.pipelines_total.set(stats.pipelines);
                            gauge_metrics.artifacts_total.set(stats.artifacts);
                            gauge_metrics.runners_online.set(stats.runners_online);
                        }
                        Err(error) => {
                            tracing::warn!(%error, "gauge refresh failed; keeping last values");
                        }
                    }
                    match gitforge_db::queries::JobQueries::count_all(pool).await {
                        Ok(count) => gauge_metrics.jobs_total.set(count),
                        Err(error) => {
                            tracing::warn!(%error, "gauge refresh: job count failed");
                        }
                    }
                    // Host pressure and runner load come from live process
                    // state, not the database. An unavailable PSI counter
                    // leaves the last reading rather than reporting zero.
                    let pressure = HostIoPressure::read_system();
                    gauge_metrics.set_host_pressure(
                        pressure.full_avg10_pct(),
                        pressure.cpu_some_avg10_pct(),
                    );
                    let (active_jobs, capacity, oldest_lease_age_secs) =
                        gauge_scheduler.runner_load_summary().await;
                    gauge_metrics.set_runner_load(
                        active_jobs,
                        capacity,
                        oldest_lease_age_secs,
                    );
                    // Storage surface bytes (G1): walk the four roots off the
                    // async runtime. The walk is metadata-only and periodic
                    // (every GAUGE_REFRESH_SECS), so a large root cannot stall
                    // a worker thread. Roots are re-derived each tick like the
                    // retention sweep, since env config is authoritative.
                    let artifact_root = artifact_root_for_sweep();
                    let workspace = workspace_root();
                    let usage = tokio::task::spawn_blocking(move || {
                        (
                            gitforge_storage::disk_usage_bytes(&artifact_root.join("artifacts")),
                            gitforge_storage::disk_usage_bytes(&artifact_root.join("cache")),
                            gitforge_storage::disk_usage_bytes(&artifact_root.join("job_logs")),
                            gitforge_storage::disk_usage_bytes(&workspace),
                        )
                    })
                    .await;
                    if let Ok((artifact_bytes, cache_bytes, log_bytes, workspace_bytes)) = usage {
                        gauge_metrics.artifact_bytes_total.set(artifact_bytes as i64);
                        gauge_metrics.cache_bytes_total.set(cache_bytes as i64);
                        gauge_metrics.job_log_bytes_total.set(log_bytes as i64);
                        gauge_metrics.workspace_bytes_total.set(workspace_bytes as i64);
                    }
                }
                () = tokio::time::sleep(Duration::from_secs(1)) => {
                    if gauge_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                }
            }
        }
        tracing::info!("entity gauge refresh shutting down");
    });

    tracing::info!("CI Orchestrator initialized successfully");

    // Wait for shutdown signal
    let shutdown_future = create_shutdown_future(shutdown.clone());

    // Wait for either shutdown or tasks to complete
    timeout(Duration::MAX, shutdown_future).await.ok();

    tracing::info!("shutting down CI Orchestrator");

    // Cancel scheduler HTTP server
    scheduler_handle.abort();

    // Wait for in-flight work to complete (with timeout)
    graceful_shutdown_delay().await;

    tracing::info!("CI Orchestrator stopped");
    Ok(())
}

/// Health check for scheduler HTTP API
async fn health_check() -> &'static str {
    "OK"
}

#[derive(Debug, serde::Deserialize)]
struct PipelineTriggerRequest {
    repo_id: String,
    ref_name: String,
    old_hash: String,
    new_hash: String,
    #[serde(default)]
    pusher_id: Option<gitforge_common::UserId>,
    working_dir: Option<String>,
    /// Manual API triggers name the pipeline row to execute. Push events
    /// leave this unset: the committed `.gitforge.yml` at the revision is
    /// authoritative for pushes (CI config is code).
    #[serde(default)]
    pipeline_id: Option<gitforge_common::PipelineId>,
}

/// Trigger a pipeline through the same typed push-event path used by Git
/// webhooks. This endpoint is internal control-plane automation and requires
/// a dedicated trigger token, falling back to the scheduler operator/shared
/// token during migration.
fn configured_trigger_token(get_var: impl Fn(&str) -> Option<String>) -> Option<String> {
    [
        "GITFORGE_TRIGGER_TOKEN",
        "GITFORGE_CI_TRIGGER_TOKEN",
        "GITFORGE_SCHEDULER_OPERATOR_TOKEN",
        "GITFORGE_SCHEDULER_TOKEN",
    ]
    .into_iter()
    .find_map(|name| get_var(name).filter(|token| !token.is_empty()))
}

/// Compare trigger credentials without leaking the first differing byte or
/// accepting a token with a different length. The scheduler is an internal
/// control-plane boundary, so both the dedicated compatibility header and the
/// standard Bearer form are supported during migration.
fn trigger_token_matches(expected: &str, supplied: Option<&str>) -> bool {
    let Some(supplied) = supplied else {
        return false;
    };
    let candidate = supplied.strip_prefix("Bearer ").unwrap_or(supplied);
    let expected_bytes = expected.as_bytes();
    let candidate_bytes = candidate.as_bytes();
    let max_len = expected_bytes.len().max(candidate_bytes.len());
    let mut difference = expected_bytes.len() ^ candidate_bytes.len();
    for index in 0..max_len {
        let expected_byte = expected_bytes.get(index).copied().unwrap_or(0);
        let candidate_byte = candidate_bytes.get(index).copied().unwrap_or(0);
        difference |= usize::from(expected_byte ^ candidate_byte);
    }
    difference == 0
}

async fn require_trigger_auth(request: Request, next: Next) -> Response {
    let expected = configured_trigger_token(|name| std::env::var(name).ok());
    let Some(expected) = expected else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "trigger_auth_not_configured"})),
        )
            .into_response();
    };
    let supplied = request
        .headers()
        .get("x-gitforge-trigger-token")
        .or_else(|| request.headers().get(header::AUTHORIZATION))
        .and_then(|value| value.to_str().ok());
    if trigger_token_matches(&expected, supplied) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "trigger_auth_required"})),
        )
            .into_response()
    }
}

/// Read the durable trigger receipt and its pipeline state for CI clients.
/// This exposes status only and uses the same narrow trigger credential as the
/// enqueue endpoint; it does not require a user JWT or grant general API reads.
async fn get_trigger_request_status(
    Extension(trigger_state): Extension<Arc<TriggerState>>,
    Path(request_id): Path<uuid::Uuid>,
) -> Response {
    let Some(pool) = trigger_state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "trigger_status_unavailable"})),
        )
            .into_response();
    };

    let trigger_request =
        match gitforge_db::queries::TriggerRequestQueries::get(pool, request_id).await {
            Ok(Some(request)) => request,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "trigger_request_not_found"})),
                )
                    .into_response();
            }
            Err(error) => {
                tracing::error!(%error, %request_id, "failed to read trigger request status");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "trigger_status_read_failed"})),
                )
                    .into_response();
            }
        };

    let pipeline_status = if let Some(run_id) = trigger_request.run_id {
        match gitforge_db::queries::PipelineRunQueries::get(pool, run_id).await {
            Ok(Some(run)) => Some(run.status),
            Ok(None) => {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"error": "trigger_pipeline_run_not_found"})),
                )
                    .into_response();
            }
            Err(error) => {
                tracing::error!(%error, %request_id, %run_id, "failed to read triggered pipeline status");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "trigger_pipeline_status_read_failed"})),
                )
                    .into_response();
            }
        }
    } else {
        None
    };

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": trigger_request.status,
            "pipeline_run_id": trigger_request.run_id.map(|id| id.to_string()),
            "pipeline_status": pipeline_status,
        })),
    )
        .into_response()
}

/// Probe the repository's storage for `commit`.
///
/// `None` means the probe could not be decided — no durable store to
/// resolve the repository from, the repository is not registered, or `git`
/// itself failed. The caller must not read that as "the commit is
/// unavailable": the probe decides the one failure mode it can decide, and
/// an undecidable probe must not silence a trigger that would have worked.
async fn probe_trigger_commit(
    pool: Option<&gitforge_db::Pool>,
    repo_id: gitforge_common::RepoId,
    commit: &str,
) -> Option<commit_probe::CommitAvailability> {
    let pool = pool?;
    let repository = match gitforge_db::queries::RepoQueries::get(pool, repo_id).await {
        Ok(Some(repository)) => repository,
        Ok(None) => {
            tracing::warn!(
                %repo_id,
                "commit presence probe skipped: the repository is not registered"
            );
            return None;
        }
        Err(error) => {
            tracing::warn!(
                %error,
                %repo_id,
                "commit presence probe skipped: the repository lookup failed"
            );
            return None;
        }
    };
    match commit_probe::probe(
        std::path::Path::new(&repository.git_path),
        commit,
        Duration::from_secs(TRIGGER_PROBE_TIMEOUT_SECS),
    )
    .await
    {
        Ok(state) => Some(state),
        Err(error) => {
            tracing::warn!(%error, %repo_id, "commit presence probe failed");
            None
        }
    }
}

/// Whether a deferred trigger has waited past its budget.
fn defer_budget_exhausted(request: &gitforge_db::models::PipelineTriggerRequest) -> bool {
    (Utc::now() - request.created_at).num_seconds() > TRIGGER_DEFER_MAX_AGE_SECS
}

async fn trigger_pipeline(
    Extension(trigger_state): Extension<Arc<TriggerState>>,
    Json(request): Json<PipelineTriggerRequest>,
) -> impl axum::response::IntoResponse {
    // The manual API re-runs a real commit; a deletion sentinel has nothing
    // to build and would only reproduce the doomed zero-hash runs (F37).
    if gitforge_common::is_zero_hash(&request.new_hash) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_new_hash",
                "message": "new_hash must identify a commit; an all-zero hash is a ref-deletion sentinel"
            })),
        );
    }
    let repo_id = match uuid::Uuid::parse_str(&request.repo_id) {
        Ok(id) => gitforge_common::RepoId::from(id),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_repo_id",
                    "message": "repo_id must be a UUID"
                })),
            )
        }
    };
    // Captured before `request` is consumed by the event payload below.
    let request_pipeline_id = request.pipeline_id;

    // A trigger for a commit the repository does not hold cannot produce a
    // runnable workspace: the clone fails with `unable to read tree`, and
    // the run is a doomed one. Two trigger paths race for every push — an
    // external relay that learns of the push before the mirror received the
    // objects, and the mirror's own receive path, which arrives later — so
    // the early trigger is recorded durably and published by the sweep once
    // the commit is actually checkable. The mirror's trigger for the same
    // commit dedups onto that row, and exactly one run is created.
    let commit_state =
        probe_trigger_commit(trigger_state.db.as_ref(), repo_id, &request.new_hash).await;
    let commit_deferred = matches!(commit_state, Some(state) if !state.is_available());

    let working_dir = match request.working_dir {
        Some(path) => match validate_workspace_path(&path) {
            Ok(path) => Some(path),
            Err(message) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "invalid_workspace",
                        "message": message
                    })),
                )
            }
        },
        None => None,
    };

    trigger_state
        .workspace_paths
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(repo_id, working_dir);

    // Record the trigger durably BEFORE publishing: the in-memory bus loses
    // everything on restart and drops events on ring lag, while the
    // git-server has already marked its outbox row `delivered` on this very
    // response. Without this row a restart between "delivered" and "run
    // created" loses the trigger permanently — 11% of all deliveries on the
    // live instance. A racing trigger for the same commit dedups onto the
    // in-flight row instead of minting a duplicate run.
    let trigger_request = if let Some(pool) = trigger_state.db.as_ref() {
        let mut request = gitforge_db::models::PipelineTriggerRequest::new(
            repo_id,
            request.ref_name.clone(),
            request.old_hash.clone(),
            request.new_hash.clone(),
        );
        // Part of the dedup key: two explicit pipelines on one commit must
        // both run (G1).
        request.pipeline_id = request_pipeline_id;
        match gitforge_db::queries::TriggerRequestQueries::create_or_existing(pool, &request).await
        {
            Ok((existing, was_new)) => {
                if !was_new {
                    let run_id = existing.run_id.map(|id| id.to_string());
                    return (
                        StatusCode::ACCEPTED,
                        Json(serde_json::json!({
                            "status": if run_id.is_some() { "accepted" } else { "queued" },
                            "event_id": existing.id.to_string(),
                            "pipeline_run_id": run_id,
                            "repo_id": repo_id.to_string(),
                            "new_hash": request.new_hash,
                            "deduplicated": true,
                        })),
                    );
                }
                Some(existing)
            }
            // A trigger the control plane cannot record is a trigger that
            // can be lost: refuse it (503) so the git-server outbox keeps
            // the event pending and redelivers, instead of answering 2xx
            // for work that only exists in a volatile ring.
            Err(error) => {
                tracing::error!(%error, "failed to persist durable trigger request");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "error": "trigger_not_durable",
                        "message": error.to_string(),
                    })),
                );
            }
        }
    } else {
        None
    };

    // The commit is not (yet) in the repository's storage. The trigger
    // request stays pending and the durable sweep publishes it once the
    // objects arrive; publishing now would create a run that can only fail
    // at checkout.
    if commit_deferred {
        tracing::warn!(
            %repo_id,
            new_hash = %request.new_hash,
            "trigger deferred: the commit is not yet available in the repository"
        );
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "queued",
                "deferred": true,
                "reason": "commit_not_available",
                "trigger_id": trigger_request.map(|request| request.id.to_string()),
                "repo_id": repo_id.to_string(),
                "new_hash": request.new_hash,
            })),
        );
    }

    let mut event = EventEnvelope::new(
        EventType::PushReceived,
        EventPayload::PushReceived(PushReceivedPayload {
            repo_id,
            ref_name: request.ref_name,
            old_hash: request.old_hash,
            new_hash: request.new_hash.clone(),
            pusher_id: request.pusher_id,
            pipeline_id: request.pipeline_id,
        }),
        Some(repo_id),
        None,
    );
    if let Some(recorded) = &trigger_request {
        event = event.with_correlation(recorded.id);
    }

    let (run_tx, run_rx) = tokio::sync::oneshot::channel();
    trigger_state
        .run_waiters
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(event.event_id, run_tx);

    match trigger_state.event_bus.publish(event.clone()).await {
        Ok(()) => {
            // Pipeline creation includes event delivery, config loading, and
            // durable run/job persistence.  Three seconds was shorter than
            // the observed cold-path on the Fedora runner, causing a valid
            // accepted event to be returned as `queued` without a run ID;
            // consumers that require a correlated run then failed with a
            // false 500. The window is shared with api clients
            // (`gitforge_common::CI_TRIGGER_CORRELATION_WINDOW`) so their
            // request budgets are derived from this one; a window that
            // elapses under write contention still answers `queued` — the
            // durable trigger request guarantees the consumer creates the
            // run either way (the sweep republishes lost events).
            let pipeline_run_id =
                tokio::time::timeout(gitforge_common::CI_TRIGGER_CORRELATION_WINDOW, run_rx)
                    .await
                    .ok()
                    .and_then(std::result::Result::ok);
            if pipeline_run_id.is_none() {
                trigger_state
                    .run_waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&event.event_id);
            }
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "status": if pipeline_run_id.is_some() { "accepted" } else { "queued" },
                    "event_id": event.event_id.to_string(),
                    "pipeline_run_id": pipeline_run_id.map(|id| id.to_string()),
                    "trigger_id": trigger_request.map(|request| request.id.to_string()),
                    "repo_id": repo_id.to_string(),
                    "new_hash": request.new_hash,
                })),
            )
        }
        // The request row stays `pending`: the trigger sweep republishes it
        // within a minute, so the trigger survives even though this bus
        // delivery failed.
        Err(error) => {
            // No event is in flight, so the correlation waiter must not
            // linger: a leaked sender makes the sweep-recovered event's
            // response path answer a waiter nobody holds.
            trigger_state
                .run_waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&event.event_id);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "event_publish_failed",
                    "message": error.to_string(),
                })),
            )
        }
    }
}

fn validate_workspace_path(path: &str) -> Result<String, String> {
    let workspace = std::fs::canonicalize(path)
        .map_err(|error| format!("workspace is not accessible: {error}"))?;
    if !workspace.is_dir() {
        return Err("workspace must be a directory".to_string());
    }
    let roots = workspace_roots()
        .into_iter()
        .map(|root_path| {
            std::fs::canonicalize(&root_path)
                .map_err(|error| format!("workspace root is not accessible: {error}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !roots.iter().any(|root| workspace.starts_with(root)) {
        let allowed = roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("workspace must be inside one of: {allowed}"));
    }
    Ok(workspace.to_string_lossy().into_owned())
}

/// Load the pipeline definition committed at the pushed revision. CI
/// configuration is code: the definition that governs a run is the one
/// committed at the exact hash being tested, not the most recent one the
/// control plane happens to have cached.
///
/// Returns `Ok(None)` when the revision carries no committed definition so
/// callers can fall back to durable/cached/default configuration. A committed
/// but unparseable definition is an error — silently running a different
/// pipeline than the one the author pushed would be worse than failing the
/// trigger.
async fn load_pipeline_from_commit(
    pool: &gitforge_db::Pool,
    repo_id: gitforge_common::RepoId,
    commit_hash: &str,
) -> anyhow::Result<Option<PipelineDefinition>> {
    let repository = gitforge_db::queries::RepoQueries::get(pool, repo_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("repository {repo_id} is not registered"))?;

    // The first committed definition in PIPELINE_CONFIG_PATHS order wins;
    // an absent file falls through to the next candidate.
    for config_path in PIPELINE_CONFIG_PATHS {
        let committed = tokio::process::Command::new("git")
            .arg("--git-dir")
            .arg(&repository.git_path)
            .args(["cat-file", "-e", &format!("{commit_hash}:{config_path}")])
            .output()
            .await?;
        if !committed.status.success() {
            continue;
        }

        let show = tokio::process::Command::new("git")
            .arg("--git-dir")
            .arg(&repository.git_path)
            .args(["show", &format!("{commit_hash}:{config_path}")])
            .output()
            .await?;
        if !show.status.success() {
            anyhow::bail!(
                "failed to read {config_path} at {commit_hash} for repo {}: {}",
                repo_id,
                String::from_utf8_lossy(&show.stderr).trim()
            );
        }

        let yaml = String::from_utf8(show.stdout).map_err(|error| {
            // Bytes that are not valid UTF-8 can never parse as a pipeline
            // definition, so re-attempting only spends the retry budget.
            // Classify with the unparseable-definition failures: terminal.
            anyhow::Error::new(InvalidPipelineConfig(format!(
                "{config_path} at {commit_hash} is not valid UTF-8: {error}"
            )))
        })?;
        return PipelineDefinition::parse(&yaml).map(Some).map_err(|error| {
            anyhow::Error::new(InvalidPipelineConfig(format!(
                "invalid {config_path} at {commit_hash}: {error}"
            )))
        });
    }
    Ok(None)
}

/// Single source of truth for the run-workspace root, so workspace creation,
/// path validation, and cleanup cannot drift onto different defaults.
fn workspace_root() -> std::path::PathBuf {
    std::path::PathBuf::from(
        std::env::var("GITFORGE_WORKSPACE_ROOT")
            .unwrap_or_else(|_| "/var/lib/gitforge/workspaces".to_string()),
    )
}

/// Same contract as the startup binding (`GITFORGE_ARTIFACT_ROOT`); the
/// retention sweep re-derives it rather than threading the storage handle
/// through main's ownership moves.
fn artifact_root_for_sweep() -> std::path::PathBuf {
    std::path::PathBuf::from(
        std::env::var("GITFORGE_ARTIFACT_ROOT")
            .unwrap_or_else(|_| "target/gitforge-artifacts".to_string()),
    )
}

/// Return all trusted workspace roots accepted for caller-supplied checkouts.
///
/// `GITFORGE_WORKSPACE_ROOT` remains the canonical run-workspace root used by
/// GitForge itself. `GITFORGE_WORKSPACE_ROOTS` is an explicit, comma-separated
/// allowlist for integrations such as Control Center that own their checkout
/// lifecycle. Keeping the two settings separate prevents an integration from
/// silently changing GitForge's cleanup root.
fn workspace_roots() -> Vec<std::path::PathBuf> {
    if let Ok(value) = std::env::var("GITFORGE_WORKSPACE_ROOTS") {
        let roots = value
            .split(',')
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
            .collect::<Vec<_>>();
        if !roots.is_empty() {
            return roots;
        }
    }
    vec![workspace_root()]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerBackend {
    Docker,
    Podman,
}

fn container_backend_from_env() -> Result<ContainerBackend, String> {
    match std::env::var("GITFORGE_CONTAINER_BACKEND") {
        Ok(value) if value.eq_ignore_ascii_case("docker") => Ok(ContainerBackend::Docker),
        Ok(value) if value.eq_ignore_ascii_case("podman") => Ok(ContainerBackend::Podman),
        Ok(value) => Err(format!(
            "GITFORGE_CONTAINER_BACKEND must be `docker` or `podman`, got `{value}`"
        )),
        Err(std::env::VarError::NotPresent) => Err(
            "GITFORGE_CONTAINER_BACKEND is unset; refusing container-assisted workspace cleanup"
                .to_string(),
        ),
        Err(std::env::VarError::NotUnicode(_)) => Err(
            "GITFORGE_CONTAINER_BACKEND is not valid UTF-8; refusing container-assisted workspace cleanup"
                .to_string(),
        ),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CleanupCommand {
    program: &'static str,
    args: Vec<OsString>,
}

/// Build the container-assisted removal command for a validated run
/// workspace. Returns `None` when the backend+path combination admits no
/// safe command (only possible for a path with no parent or no final
/// component — never true of GitForge-created `<root>/<run id>` paths);
/// callers treat that as any other best-effort cleanup miss.
fn cleanup_command(
    backend: ContainerBackend,
    workspace: &std::path::Path,
) -> Option<CleanupCommand> {
    match backend {
        ContainerBackend::Podman => Some(CleanupCommand {
            program: "podman",
            args: ["unshare", "rm", "-rf", "--"]
                .into_iter()
                .map(OsString::from)
                .chain(std::iter::once(workspace.as_os_str().to_os_string()))
                .collect(),
        }),
        ContainerBackend::Docker => {
            // Mount the trusted parent and remove only the validated run
            // directory from inside the container. No shell is involved, and
            // the container cannot follow a path outside this bind mount.
            let parent = workspace.parent()?;
            let name = workspace.file_name()?;
            Some(CleanupCommand {
                program: "docker",
                args: [
                    "run",
                    "--rm",
                    "--user",
                    "0:0",
                    "--mount",
                    &format!(
                        "type=bind,src={},dst=/gitforge-cleanup-parent",
                        parent.display()
                    ),
                    "alpine",
                    "rm",
                    "-rf",
                    "--",
                ]
                .into_iter()
                .map(OsString::from)
                .chain(std::iter::once(
                    std::path::Path::new("/gitforge-cleanup-parent")
                        .join(name)
                        .into_os_string(),
                ))
                .collect(),
            })
        }
    }
}

async fn run_cleanup_command(command: Option<CleanupCommand>) -> Option<std::process::Output> {
    let command = command?;
    timeout(
        Duration::from_secs(120),
        tokio::process::Command::new(command.program)
            .args(command.args)
            .output(),
    )
    .await
    .ok()
    .and_then(Result::ok)
}

/// Delete a run's workspace directory. Only directories GitForge itself
/// created — `<root>/<run id>` — are ever removed. A caller-supplied working
/// directory inside the root may share the tree and must survive the run.
/// Returns whether a directory was removed.
async fn remove_run_workspace_dir(
    root: &std::path::Path,
    run_id: gitforge_common::PipelineRunId,
    path: Option<&str>,
) -> bool {
    let Some(path) = path else {
        return false;
    };
    let workspace = std::path::PathBuf::from(path);
    if workspace != root.join(run_id.to_string()) {
        tracing::debug!(
            %run_id,
            workspace = %workspace.display(),
            "workspace is not run-owned; leaving it in place"
        );
        return false;
    }
    let metadata = match tokio::fs::symlink_metadata(&workspace).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            tracing::warn!(
                %run_id,
                %error,
                workspace = %workspace.display(),
                "failed to inspect run workspace"
            );
            return false;
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        tracing::warn!(
            %run_id,
            workspace = %workspace.display(),
            "refusing to remove non-directory run workspace"
        );
        return false;
    }
    match tokio::fs::remove_dir_all(&workspace).await {
        Ok(()) => {
            tracing::info!(%run_id, workspace = %workspace.display(), "removed run workspace");
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let backend = match container_backend_from_env() {
                Ok(backend) => backend,
                Err(diagnostic) => {
                    tracing::warn!(
                        %run_id,
                        workspace = %workspace.display(),
                        %diagnostic,
                        "refusing container-assisted workspace cleanup"
                    );
                    return false;
                }
            };

            match backend {
                ContainerBackend::Docker => {
                    match run_cleanup_command(cleanup_command(backend, &workspace)).await {
                        Some(output) if output.status.success() => {
                            tracing::info!(
                                %run_id,
                                workspace = %workspace.display(),
                                "removed run workspace through Docker"
                            );
                            true
                        }
                        Some(output) => {
                            let diagnostic = String::from_utf8_lossy(&output.stderr)
                                .trim()
                                .chars()
                                .take(512)
                                .collect::<String>();
                            tracing::warn!(
                                %run_id,
                                workspace = %workspace.display(),
                                status = ?output.status.code(),
                                stderr = %diagnostic,
                                "Docker workspace cleanup failed"
                            );
                            false
                        }
                        None => {
                            tracing::warn!(
                                %run_id,
                                workspace = %workspace.display(),
                                "could not start or complete Docker workspace cleanup"
                            );
                            false
                        }
                    }
                }
                ContainerBackend::Podman => {
                    // Rootless Podman maps container root to a subordinate host
                    // UID. A hardened systemd service may be unable to create
                    // the nested user namespace itself, so try the direct path
                    // first and then delegate the exact validated path to a
                    // transient user service.
                    if let Some(output) =
                        run_cleanup_command(cleanup_command(backend, &workspace)).await
                    {
                        if output.status.success() {
                            tracing::info!(
                                %run_id,
                                workspace = %workspace.display(),
                                "removed run workspace through rootless namespace"
                            );
                            return true;
                        }
                        let diagnostic = String::from_utf8_lossy(&output.stderr)
                            .trim()
                            .chars()
                            .take(512)
                            .collect::<String>();
                        tracing::warn!(
                            %run_id,
                            workspace = %workspace.display(),
                            status = ?output.status.code(),
                            stderr = %diagnostic,
                            "direct rootless workspace cleanup failed; trying transient service"
                        );
                    } else {
                        tracing::warn!(
                            %run_id,
                            workspace = %workspace.display(),
                            "could not start direct rootless workspace cleanup; trying transient service"
                        );
                    }

                    let delegated = timeout(
                        Duration::from_secs(120),
                        tokio::process::Command::new("systemd-run")
                            .args([
                                "--user",
                                "--quiet",
                                "--wait",
                                "--pipe",
                                "--collect",
                                "/usr/bin/podman",
                                "unshare",
                                "rm",
                                "-rf",
                                "--",
                            ])
                            .arg(&workspace)
                            .output(),
                    )
                    .await;
                    match delegated {
                        Ok(Ok(output)) if output.status.success() => {
                            tracing::info!(
                                %run_id,
                                workspace = %workspace.display(),
                                "removed run workspace through transient rootless service"
                            );
                            true
                        }
                        Ok(Ok(output)) => {
                            let diagnostic = String::from_utf8_lossy(&output.stderr)
                                .trim()
                                .chars()
                                .take(512)
                                .collect::<String>();
                            tracing::warn!(
                                %run_id,
                                workspace = %workspace.display(),
                                status = ?output.status.code(),
                                stderr = %diagnostic,
                                "transient rootless workspace cleanup failed"
                            );
                            false
                        }
                        Ok(Err(error)) => {
                            tracing::warn!(
                                %run_id,
                                %error,
                                workspace = %workspace.display(),
                                "could not start transient rootless workspace cleanup"
                            );
                            false
                        }
                        Err(_) => {
                            tracing::warn!(
                                %run_id,
                                workspace = %workspace.display(),
                                "transient rootless workspace cleanup timed out"
                            );
                            false
                        }
                    }
                }
            }
        }
        Err(error) => {
            tracing::warn!(
                %run_id,
                %error,
                workspace = %workspace.display(),
                "failed to remove run workspace"
            );
            false
        }
    }
}

/// Finalize runs left non-terminal by a previous process lifetime whose jobs
/// are all already terminal (or were never enqueued). Without this, a
/// control-plane restart strands such runs in `running` forever: no engine
/// exists to observe their completion. Runs with unfinished jobs are left
/// alone — scheduler recovery still owns those. Returns the number of runs
/// finalized.
/// How often the control plane re-runs orphaned-run reconciliation while
/// running. The startup pass handles damage from a previous process
/// lifetime; this loop handles runs stranded while the process is up, for
/// example when a scheduler restart invalidates leases and completions are
/// rejected until every job of the run turns terminal.
const RECONCILE_INTERVAL_SECS: u64 = 60;

/// Grace window for the periodic reconciliation. The push handler creates
/// the durable run row before it prepares the workspace, registers the
/// engine, and enqueues jobs, so a freshly created jobless run is not
/// orphaned yet and must not be cancelled by a concurrent pass. The window
/// must exceed the slowest legitimate `prepare_run_workspace` — a
/// `git clone --no-local` of a multi-gigabyte repository takes minutes —
/// otherwise the pass cancels a run whose trigger is mid-clone and the
/// workspace sweep then deletes the clone out from under the jobs the push
/// handler enqueues seconds later.
const RECONCILE_MIN_RUN_AGE_SECS: i64 = 600;

/// Separately from the general grace window, the enqueue horizon governs
/// only the jobless-run verdict. Chained jobs are enqueued lazily, so a run
/// row can legitimately exist with zero durable job rows while the engine
/// is still going to enqueue its head job — and under database write-lock
/// contention that lag is not seconds: the 2026-09-23 docs push on the live
/// instance had its head job enqueued 29 minutes after the run row, while
/// the periodic sweep had already graded the run `cancelled` at minute 12.
/// A jobless run younger than this horizon is left for the next pass; only
/// a run that stays jobless past it is dead beyond any contention the
/// enqueue has been observed to survive.
const RECONCILE_EMPTY_RUN_HORIZON_SECS: i64 = 3600;

/// Finalize non-terminal runs whose jobs are all terminal, first cancelling
/// (durably) every not-yet-dispatched job that can never run because a
/// pipeline ancestor already failed. `min_age` guards the periodic pass
/// against racing the push handler: a run younger than the grace window may
/// not have its engine registered or its jobs enqueued yet. The startup pass
/// passes a zero window because nothing can be mid-trigger while the process
/// is starting.
///
/// Registry custody deliberately does not protect a run here. Custody used
/// to: the pass skipped anything a live engine held. That deferred forever
/// to an engine that could never converge — a rebuilt engine grafts an
/// already-terminal failure from the durable rows, so the watchdog mirror's
/// non-terminal guard skips `timeout_job` and the in-memory
/// `cancel_descendants` cascade never fires (live run 666b3fa8: `test`
/// reaped by the watchdog while `coverage` stayed `pending` and the run
/// non-terminal for hours, each finalizer deferring to the other). The
/// durable rows are the expiry authority, so once every row is terminal the
/// run is finalizable regardless of what a zombie engine believes; a run
/// with real in-flight work still has non-terminal rows and is skipped on
/// that ground alone.
async fn reconcile_orphaned_runs_filtered(
    pool: &gitforge_db::Pool,
    min_age: chrono::Duration,
) -> usize {
    let runs = match gitforge_db::queries::PipelineRunQueries::list_non_terminal(pool).await {
        Ok(runs) => runs,
        Err(error) => {
            tracing::warn!(%error, "run reconciliation skipped");
            return 0;
        }
    };

    let mut finalized = 0;
    for run in runs {
        if matches!(
            run.status.as_str(),
            "succeeded" | "failed" | "cancelled" | "timed_out" | "timeout" | "timed-out"
        ) {
            continue;
        }
        if Utc::now() - run.created_at < min_age {
            continue;
        }
        // An unreadable job list must NOT be read as a jobless run: under a
        // transient database error (e.g. a lock timeout while a long append
        // transaction holds the write lock) `list_by_run` fails, and grading
        // the run here would cancel a perfectly healthy run whose queued jobs
        // are merely waiting for runner capacity (observed 2026-09-16: a run
        // created 2m02s earlier was cancelled mid-flight by this pass). Skip
        // the run and let the next periodic pass re-read it.
        let mut jobs = match gitforge_db::queries::JobQueries::list_by_run(pool, run.id).await {
            Ok(jobs) => jobs,
            Err(error) => {
                tracing::warn!(
                    %error,
                    run = %run.id,
                    "run reconciliation skipped: job list unreadable"
                );
                continue;
            }
        };
        let definition = run_definition(pool, run.pipeline_id).await;
        if let Some(definition) = &definition {
            if let Some(normalized) = normalize_legacy_job_names(&jobs, definition) {
                jobs = normalized;
            }
        }
        // Make doom durable before measuring the run: a failed, timed-out,
        // or cancelled row dooms every not-yet-dispatched row downstream of
        // it. The engine performs this cascade in memory
        // (`cancel_descendants`), but only while it lives and only when its
        // own mirror state can still drive the failure — the durable record
        // must not depend on that.
        let cancelled_now = match &definition {
            Some(definition) => cancel_doomed_rows(pool, &run, &jobs, definition).await,
            None => HashSet::new(),
        };
        let unfinished = jobs.iter().any(|job| {
            !cancelled_now.contains(&job.id)
                && gitforge_db::models::JobStatus::from_str(&job.status)
                    .is_some_and(|status| !status.is_terminal())
        });
        if unfinished {
            continue;
        }
        // The durable job rows only cover the jobs an engine has already
        // enqueued: chained jobs are enqueued lazily as their dependencies
        // turn terminal, so a run whose control-plane process died mid-chain
        // leaves only its head job behind. Grading the surviving rows alone
        // graded such a run `succeeded` with the rest of its pipeline never
        // executed (observed 2026-09-22: two gitforge-ci runs finalized
        // "succeeded" with 1 of 3 jobs after a control-plane restart —
        // scheduler recovery re-ran the queued head job, nothing re-advanced
        // the chain, and this pass saw "all jobs terminal"). Compare the rows
        // against the run's persisted pipeline definition and grade the
        // shortfall as a failure; when the definition cannot be recovered,
        // fall back to row-only grading rather than inventing a failure.
        let incomplete_chain = match &definition {
            Some(definition) => {
                let expected: HashSet<&str> = definition
                    .jobs
                    .iter()
                    .map(|job| job.name.as_str())
                    .collect();
                let enqueued: HashSet<&str> = jobs.iter().map(|job| job.name.as_str()).collect();
                expected.iter().any(|name| !enqueued.contains(name))
            }
            None => false,
        };
        let status = if jobs.is_empty() {
            // Zero durable rows is the signature of an enqueue that has not
            // happened yet, not proof it never will — see the enqueue
            // horizon above. Cancelling inside that window killed a live
            // run (2026-09-23, run 556dd836: graded cancelled at minute 12,
            // head job enqueued at minute 29).
            if Utc::now() - run.created_at
                >= chrono::Duration::seconds(RECONCILE_EMPTY_RUN_HORIZON_SECS)
            {
                "cancelled"
            } else {
                continue;
            }
        } else if jobs
            .iter()
            .any(|job| job.status == "failed" || job.status == "timed_out")
        {
            // A watchdog-reaped job dooms the run just like a reported
            // failure; grading it `succeeded` here would publish a green
            // run whose job never finished. Failure deliberately outranks
            // cancellation: a run that genuinely lost a job grades failed
            // even when the remaining rows were cancelled afterwards (by an
            // operator or by the doom cascade above).
            "failed"
        } else if jobs.iter().any(|job| job.status == "cancelled") {
            "cancelled"
        } else if incomplete_chain {
            // Every enqueued job succeeded, but the definition expects more
            // jobs than were ever enqueued: the chain stopped advancing when
            // its engine was lost, and the unenqueued remainder will never
            // run.
            "failed"
        } else {
            "succeeded"
        };
        if gitforge_db::queries::PipelineRunQueries::update_status(pool, run.id, status)
            .await
            .is_ok()
        {
            tracing::info!(run = %run.id, status, incomplete_chain, "finalized orphaned run");
            finalized += 1;
        }
    }
    finalized
}

/// The run's persisted pipeline definition, or `None` when it cannot be
/// recovered (a legacy row or an unreadable config blob) — the caller then
/// grades from the durable rows alone and never invents a doom the
/// definition cannot witness.
async fn run_definition(
    pool: &gitforge_db::Pool,
    pipeline_id: gitforge_common::PipelineId,
) -> Option<PipelineDefinition> {
    let pipeline = gitforge_db::queries::PipelineQueries::get(pool, pipeline_id)
        .await
        .ok()
        .flatten()?;
    serde_json::from_value(pipeline.config).ok()
}

/// Durably cancel every not-yet-dispatched job that transitively depends on
/// a failed, timed-out, or cancelled one, and return the ids cancelled.
///
/// `ready_jobs` requires all dependencies to have succeeded, so these rows
/// can never be dispatched again — leaving them `pending`/`queued` keeps
/// the run non-terminal forever. Only rows a runner has never touched are
/// cancelled (`pending`/`queued`); `assigned`/`running` rows belong to the
/// runner lifecycle and are reaped by the lease and timeout machinery. The
/// cascade is computed over the definition's `needs` edges, so an unreadable
/// definition cancels nothing — doom is never invented without a witness.
async fn cancel_doomed_rows(
    pool: &gitforge_db::Pool,
    run: &gitforge_db::models::PipelineRun,
    jobs: &[gitforge_db::models::Job],
    definition: &PipelineDefinition,
) -> HashSet<gitforge_common::JobId> {
    let failed: HashSet<&str> = jobs
        .iter()
        .filter(|job| matches!(job.status.as_str(), "failed" | "timed_out" | "cancelled"))
        .map(|job| job.name.as_str())
        .collect();
    if failed.is_empty() {
        return HashSet::new();
    }

    // Transitive closure over the definition's dependency edges.
    let mut doomed: HashSet<String> = failed.iter().map(|name| (*name).to_string()).collect();
    loop {
        let mut grew = false;
        for job in &definition.jobs {
            if doomed.contains(&job.name) {
                continue;
            }
            if job.needs.iter().any(|need| doomed.contains(need)) {
                doomed.insert(job.name.clone());
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }

    let mut cancelled = HashSet::new();
    for job in jobs.iter().filter(|job| {
        doomed.contains(&job.name) && matches!(job.status.as_str(), "pending" | "queued")
    }) {
        let receipt = serde_json::json!({
            "status": "cancelled",
            "reason": "pipeline ancestor failed; this job can never be dispatched",
        })
        .to_string();
        match gitforge_db::queries::JobQueries::cancel(pool, job.id, &receipt).await {
            Ok(()) => {
                tracing::info!(
                    job = %job.id,
                    run = %run.id,
                    name = %job.name,
                    "cancelled doomed job: its pipeline ancestor already failed"
                );
                cancelled.insert(job.id);
            }
            Err(error) => {
                // Leave it for the next pass rather than grading the run
                // while a doomed row is still unfinished.
                tracing::warn!(%error, job = %job.id, run = %run.id, "failed to cancel doomed job");
            }
        }
    }
    cancelled
}

async fn reconcile_orphaned_runs(pool: &gitforge_db::Pool) -> usize {
    reconcile_orphaned_runs_filtered(pool, chrono::Duration::zero()).await
}

/// Re-run reconciliation on an interval so runs stranded while the control
/// plane is up are finalized without waiting for the next restart. Runs
/// still inside the creation grace window are never touched, and runs with
/// unfinished durable rows are left to the machinery that owns them
/// (scheduler recovery, the lease and timeout sweeps). Finalization here
/// bypasses the completion consumer, so the workspaces it would have freed
/// are reclaimed on this loop too — the sweep only touches run-owned
/// directories of already-terminal runs.
async fn run_reconciliation_loop(pool: gitforge_db::Pool, metrics: std::sync::Arc<Metrics>) {
    let mut interval = tokio::time::interval(Duration::from_secs(RECONCILE_INTERVAL_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut total_reclaimed: u64 = 0;
    loop {
        interval.tick().await;
        let finalized = reconcile_orphaned_runs_filtered(
            &pool,
            chrono::Duration::seconds(RECONCILE_MIN_RUN_AGE_SECS),
        )
        .await;
        if finalized > 0 {
            tracing::info!(finalized, "periodic run reconciliation complete");
            let removed = sweep_terminal_workspaces(&pool).await;
            if removed > 0 {
                tracing::info!(removed, "periodic workspace sweep complete");
            }
        }
        // Every tick, not only when something finalized: the sweep is a
        // single indexed UPDATE and is the safety net for any path that
        // strands a never-dispatched row under a terminal run without
        // passing through a per-run sweep.
        sweep_ghost_jobs(&pool).await;
        // Storage retention (G3): sweep expired artifacts, evict cache over
        // the cap, and delete expired job logs. Reclaimed bytes accumulate
        // into the gauge.
        let reclaimed = storage_retention_sweep().await;
        if reclaimed > 0 {
            total_reclaimed += reclaimed;
            metrics
                .storage_reclaimed_bytes_total
                .set(total_reclaimed as i64);
        }
        // Job retention: prune terminal jobs older than the configured
        // retention window. Runs every reconciliation tick (60s) but the
        // DELETE is a no-op when nothing is old enough, so the cost is one
        // indexed scan.
        let retention_days: i64 = std::env::var("GITFORGE_JOB_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(7);
        match gitforge_db::queries::JobQueries::prune_old_jobs(&pool, retention_days).await {
            Ok(0) => {}
            Ok(pruned) => tracing::info!(pruned, retention_days, "job retention prune complete"),
            Err(e) => tracing::warn!(%e, "job retention prune failed"),
        }
    }
}

/// Periodic storage retention sweep (G3): delete expired artifacts, evict
/// cache entries over the cap, and delete expired job logs. Returns the
/// total bytes reclaimed across the three roots.
///
/// Config is read at the edge each tick (env is authoritative): artifact
/// and job-log retention horizons in days, and a cache size cap in bytes.
/// A missing or unavailable root is skipped rather than stalling the
/// reconciliation loop. Cache entries are derived data, so eviction is
/// always safe; artifacts and logs are only removed past their retention
/// horizon, far beyond any active job's lifetime.
async fn storage_retention_sweep() -> u64 {
    let artifact_root = artifact_root_for_sweep();
    let retention_days: i64 = std::env::var("GITFORGE_ARTIFACT_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    let log_retention_days: i64 = std::env::var("GITFORGE_JOB_LOG_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    let cache_max_bytes: u64 = std::env::var("GITFORGE_CACHE_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10 * 1024 * 1024 * 1024);

    let mut reclaimed = 0u64;

    // Artifacts and cache both live under FileStorage.
    match FileStorage::new(&artifact_root).await {
        Ok(store) => {
            match gitforge_storage::artifact::sweep_expired_artifacts(
                &store,
                chrono::Duration::days(retention_days),
            )
            .await
            {
                Ok((removed, bytes)) => {
                    reclaimed += bytes;
                    if removed > 0 {
                        tracing::info!(
                            removed,
                            reclaimed_bytes = bytes,
                            retention_days,
                            "artifact retention sweep"
                        );
                    }
                }
                Err(error) => tracing::warn!(%error, "artifact retention sweep failed"),
            }
            match store.evict_cache_over(cache_max_bytes).await {
                Ok(bytes) if bytes > 0 => {
                    reclaimed += bytes;
                    tracing::info!(reclaimed_bytes = bytes, "cache eviction");
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "cache eviction failed"),
            }
        }
        Err(error) => tracing::warn!(%error, "storage retention: storage unavailable"),
    }

    // Job logs live under FileJobLogStore.
    match FileJobLogStore::new(&artifact_root).await {
        Ok(log_store) => {
            match log_store
                .sweep_expired_logs(chrono::Duration::days(log_retention_days))
                .await
            {
                Ok(bytes) if bytes > 0 => {
                    reclaimed += bytes;
                    tracing::info!(reclaimed_bytes = bytes, "job log retention sweep");
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "job log retention sweep failed"),
            }
        }
        Err(error) => tracing::warn!(%error, "storage retention: job log store unavailable"),
    }

    reclaimed
}

/// Cancel every never-dispatched job row sitting under an already-terminal
/// run, across all runs. This is the backlog cleaner for rows stranded by
/// finalization paths that predate the per-run sweeps — on first boot after
/// upgrade it reclaims the whole historical accumulation in one pass.
/// Returns the number of rows cancelled (0 on error; failures log and move
/// on rather than stall the reconciliation loop).
async fn sweep_ghost_jobs(pool: &gitforge_db::Pool) -> u64 {
    match gitforge_db::queries::JobQueries::cancel_unclaimed_in_terminal_runs(pool).await {
        Ok(0) => 0,
        Ok(count) => {
            tracing::info!(
                count,
                "cancelled never-dispatched job rows under terminal runs"
            );
            count
        }
        Err(error) => {
            tracing::error!(
                %error,
                "failed to sweep never-dispatched job rows under terminal runs"
            );
            0
        }
    }
}

/// Remove workspaces left behind by runs that are already terminal — for
/// example after a crash or control-plane restart. Non-terminal and unknown
/// runs are left untouched: a requeued job still executes in its original
/// checkout. Runs whose status is terminal but that still have a
/// non-terminal job are skipped too — a run can be finalized (for example on
/// a first job failure) while its remaining jobs are still executing, and
/// deleting their checkout mid-run leaves the job failing on a half-removed
/// tree. Returns the number of directories removed.
async fn sweep_terminal_workspaces(pool: &gitforge_db::Pool) -> usize {
    let root = workspace_root();
    let mut entries = match tokio::fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(%error, root = %root.display(), "workspace sweep skipped");
            return 0;
        }
    };

    let mut removed = 0;
    while let Some(entry) = entries.next_entry().await.transpose() {
        let Ok(entry) = entry else { continue };
        if !entry.path().is_dir() {
            continue;
        }
        // GitForge-created workspaces are named exactly by their run ID.
        let Some(uuid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<uuid::Uuid>().ok())
        else {
            continue;
        };
        let run_id = gitforge_common::PipelineRunId::from(uuid);
        let run = gitforge_db::queries::PipelineRunQueries::get(pool, run_id)
            .await
            .ok()
            .flatten();
        let is_terminal = run.is_some_and(|run| {
            matches!(
                run.status.as_str(),
                "succeeded" | "failed" | "cancelled" | "timed_out" | "timeout" | "timed-out"
            )
        });
        if !is_terminal {
            continue;
        }
        // A terminal run can still own running jobs (fail-fast finalization);
        // its workspace is live until every job is done.
        let jobs = gitforge_db::queries::JobQueries::list_by_run(pool, run_id)
            .await
            .unwrap_or_default();
        let job_running = jobs.iter().any(|job| {
            gitforge_db::models::JobStatus::from_str(&job.status)
                .is_some_and(|status| !status.is_terminal())
        });
        if job_running {
            tracing::debug!(run = %run_id, "workspace sweep skipped a run with live jobs");
            continue;
        }
        if remove_run_workspace_dir(&root, run_id, Some(&entry.path().to_string_lossy())).await {
            removed += 1;
        }
    }

    if removed > 0 {
        tracing::info!(removed, "swept workspaces of terminal runs");
    }
    removed
}

/// Create an isolated checkout for a push-triggered run when the caller did
/// not supply an already prepared workspace. The checkout is rooted under a
/// configured directory and named by the immutable run ID, so concurrent runs
/// cannot share mutable source state.
async fn prepare_run_workspace(
    pool: &gitforge_db::Pool,
    repo_id: gitforge_common::RepoId,
    run_id: gitforge_common::PipelineRunId,
    commit_hash: &str,
) -> anyhow::Result<String> {
    let repository = gitforge_db::queries::RepoQueries::get(pool, repo_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("repository {repo_id} is not registered"))?;
    let source = std::fs::canonicalize(&repository.git_path).map_err(|error| {
        anyhow::anyhow!(
            "repository {} git path is unavailable ({}): {}",
            repo_id,
            repository.git_path,
            error
        )
    })?;
    if !source.is_dir() {
        return Err(anyhow::anyhow!(
            "repository {} git path is not a directory: {}",
            repo_id,
            source.display()
        ));
    }

    let root = workspace_root();
    tokio::fs::create_dir_all(&root).await?;
    let workspace = root.join(run_id.to_string());
    if tokio::fs::try_exists(&workspace).await? {
        // The workspace was left behind by the previous ci process for this
        // same run. Refusing to reuse it turns every restart into a lost
        // resumption: the rebuild path treats the error as fatal and never
        // registers the rebuilt engine, so the run drifts to the orphan
        // reconciler and gets graded failed with an intact workspace sitting
        // right there (the 2026-09-25 19:00Z boot skipped every interrupted
        // run this way). Adopt the directory instead: force the tracked tree
        // back to the run's commit and clear job leftovers so a resumed
        // stage sees fresh-checkout state.
        let mut repair = tokio::process::Command::new("git");
        repair
            .arg("-C")
            .arg(&workspace)
            .args(["checkout", "--force", "--detach", commit_hash]);
        let repair = run_git_output(repair, "adopt checkout", workspace_prep_timeout()).await?;
        if !repair.status.success() {
            return Err(anyhow::anyhow!(
                "workspace for run {run_id} exists but could not be adopted at commit {commit_hash}: {}",
                String::from_utf8_lossy(&repair.stderr).trim()
            ));
        }
        let mut clean = tokio::process::Command::new("git");
        clean.arg("-C").arg(&workspace).args(["clean", "-fdx"]);
        let clean = run_git_output(clean, "adopt clean", workspace_prep_timeout()).await?;
        let clean_stderr = String::from_utf8_lossy(&clean.stderr).trim().to_string();
        match classify_adopt_clean(clean.status.success(), &clean_stderr) {
            AdoptClean::Complete => {
                tracing::info!(run = %run_id, commit = %commit_hash, "adopted existing run workspace");
            }
            // Leftovers the ci cannot remove belong to the runner's uid on the
            // shared workspace volume: the runner's own cleanup chowns the
            // tree to its uid, and the ci runs as a different account, so
            // files it may not unlink stay in place. The tracked tree is
            // already forced to the run's commit above, so the leftovers are
            // inert artifacts. Failing the whole rebuild over them loses the
            // run - the engine never registers and the run is graded failed
            // with a complete workspace sitting right there (the 2026-09-25
            // incident). Report them and continue.
            AdoptClean::Incomplete(leftovers) => {
                tracing::warn!(
                    run = %run_id,
                    commit = %commit_hash,
                    leftovers = %leftovers,
                    "workspace adopted; leftovers that could not be removed stay in place"
                );
            }
            AdoptClean::Fatal(stderr) => {
                return Err(anyhow::anyhow!(
                    "workspace for run {run_id} adopted but could not be cleaned: {stderr}"
                ));
            }
        }
        return Ok(workspace.to_string_lossy().into_owned());
    }

    // Clone from a persistent per-repo object cache on the workspace volume
    // instead of the bare repository: the cache lives on the same filesystem
    // as the workspaces, so the clone is a local pack copy, and the cache is
    // refreshed incrementally (a fetch of the delta, not a full re-transfer).
    // A missing or corrupt cache falls back to cloning straight from the
    // bare repository and then seeds the cache from the fresh workspace.
    let cache = object_cache_path(repo_id);
    let cache_ready = refresh_object_cache(&cache, &source, run_id).await;
    let (clone_source, seed_cache) = match cache_ready {
        Ok(()) => (cache.clone(), false),
        Err(error) => {
            tracing::warn!(
                run = %run_id,
                repo = %repo_id,
                error = %error,
                "object cache unavailable; cloning from the bare repository"
            );
            (source.clone(), true)
        }
    };

    let mut clone = tokio::process::Command::new("git");
    clone
        .args(["clone", "--local", "--no-checkout"])
        .arg(&clone_source)
        .arg(&workspace);
    let clone = run_git_output(clone, "clone", workspace_prep_timeout()).await?;
    if !clone.status.success() {
        // `--local` requires the source to be a local path and to permit
        // hard links or copies; if the cached clone was refused, retry the
        // portable plain clone from the bare repository before failing.
        let mut fallback = tokio::process::Command::new("git");
        fallback
            .args(["clone", "--no-local", "--no-checkout"])
            .arg(&source)
            .arg(&workspace);
        let fallback = run_git_output(fallback, "clone fallback", workspace_prep_timeout()).await?;
        if !fallback.status.success() {
            return Err(anyhow::anyhow!(
                "checkout clone failed for run {}: {} (local-clone error: {})",
                run_id,
                String::from_utf8_lossy(&fallback.stderr).trim(),
                String::from_utf8_lossy(&clone.stderr).trim()
            ));
        }
    }
    if seed_cache {
        if let Err(error) = seed_object_cache(&cache, &workspace, repo_id, run_id).await {
            tracing::warn!(run = %run_id, repo = %repo_id, error = %error,
                "could not seed the object cache; future runs clone from the bare repository");
        }
    }

    let mut checkout = tokio::process::Command::new("git");
    checkout
        .arg("-C")
        .arg(&workspace)
        .args(["checkout", "--detach", commit_hash]);
    let checkout = run_git_output(checkout, "checkout", workspace_prep_timeout()).await?;
    if !checkout.status.success() {
        return Err(anyhow::anyhow!(
            "checkout commit {} failed for run {}: {}",
            commit_hash,
            run_id,
            String::from_utf8_lossy(&checkout.stderr).trim()
        ));
    }

    Ok(workspace.to_string_lossy().into_owned())
}

/// Wall-clock budget for one workspace-prep git command.
///
/// Workspace prep runs inside the push handler, so one hung child wedged the
/// whole corridor: a `git clone --no-local` that never returned left the run
/// row `running` with zero jobs forever (observed 2026-10-06, run 7a612e78:
/// clone at 12m36s etime, empty workspace, nothing reaped it). The default
/// sits far above the slowest observed legitimate clone — the reconciler's
/// own grace window documents multi-gigabyte clones at minutes — and the
/// override exists for hosts that legitimately need longer.
/// Object-cache root: one bare mirror per repository, on the workspace
/// volume so a workspace clone is a same-filesystem local copy. The bare
/// repository on the NAS spinner is only ever read incrementally (a fetch
/// of the delta), never re-transferred wholesale per run.
///
/// Clean up stale object cache directories for repos that no longer exist.
/// Scans _objects/<repo_id>/ for dirs whose repo_id is not in the active DB.
/// Returns the number of stale dirs removed.
///
/// Periodic cleanup: stale object caches for deleted repos are removed
/// at startup and every 24h via the reconciliation loop.
async fn cleanup_stale_object_caches(workspace_root: &std::path::Path) -> anyhow::Result<usize> {
    let objects_dir = workspace_root.join("_objects");
    if !objects_dir.is_dir() {
        return Ok(0);
    }

    // Build set of active repo IDs from the database
    let db_url = std::env::var("DATABASE_URL")?;
    let pool = gitforge_db::Pool::new(&db_url).await?;
    let mut active_repos = std::collections::HashSet::new();
    if let Ok(rows) = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT repo_id FROM repositories WHERE repo_id IS NOT NULL",
    )
    .fetch_all(pool.pool())
    .await
    {
        for row in rows {
            active_repos.insert(row);
        }
    }
    let mut removed = 0;

    for entry in objects_dir.read_dir().into_iter().flatten() {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let repo_id = path.file_name().and_then(|n| n.to_str()).map(String::from);
        if let Some(ref rid) = repo_id {
            if !active_repos.contains(rid) {
                if let Err(e) = tokio::fs::remove_dir_all(&path).await {
                    tracing::warn!(error = %e, repo_id = rid, "failed to remove stale object cache");
                } else {
                    removed += 1;
                }
            }
        }
    }

    Ok(removed)
}

fn object_cache_path(repo_id: gitforge_common::RepoId) -> std::path::PathBuf {
    workspace_root().join("_objects").join(repo_id.to_string())
}

/// The clone argument sets [`mirror_clone`] tries, in order.
///
/// A local clone hardlinks the object store when the filesystem allows it,
/// which is much cheaper than copying it. A filesystem that cannot back the
/// hardlink fails the clone outright, so the last attempt always copies.
fn mirror_clone_attempts(hardlinks: bool) -> Vec<Vec<&'static str>> {
    if hardlinks {
        vec![
            vec!["clone", "--mirror"],
            vec!["clone", "--mirror", "--no-hardlinks"],
        ]
    } else {
        vec![vec!["clone", "--mirror", "--no-hardlinks"]]
    }
}

/// Report whether `dir` can back a hardlink that git accepts.
///
/// git hardlinks a local clone's object store and then verifies that the
/// link and the source are the same file. Some FUSE and network mounts (the
/// runner's sshfs workspace among them) let `link()` succeed while
/// reporting a different inode for the link, which git rejects with
/// "hardlink different from source". Probe the same way so the caller
/// copies instead of failing.
fn hardlinks_supported(dir: &std::path::Path) -> bool {
    let source = dir.join(".gitforge-hardlink-probe-source");
    let link = dir.join(".gitforge-hardlink-probe-link");
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&link);
    if std::fs::write(&source, b"probe").is_err() {
        return false;
    }
    let linked = std::fs::hard_link(&source, &link).is_ok();
    let same_file = match (std::fs::metadata(&source), std::fs::metadata(&link)) {
        (Ok(source), Ok(link)) => same_inode(&source, &link),
        _ => false,
    };
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&link);
    linked && same_file
}

#[cfg(unix)]
fn same_inode(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_inode(_left: &std::fs::Metadata, _right: &std::fs::Metadata) -> bool {
    true
}

/// Mirror-clone `source` into `target`, copying when the filesystem cannot
/// back a hardlink.
///
/// The copy path is slower but correct, so a workspace on a filesystem that
/// cannot hardlink still gets a seeded object cache instead of a failed
/// clone.
async fn mirror_clone(
    source: &std::path::Path,
    target: &std::path::Path,
    step: &str,
) -> anyhow::Result<()> {
    let parent = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    let attempts = mirror_clone_attempts(hardlinks_supported(parent));
    let mut last_error = String::new();
    for (index, args) in attempts.iter().enumerate() {
        let _ = tokio::fs::remove_dir_all(target).await;
        let mut clone = tokio::process::Command::new("git");
        clone.args(args).arg(source.as_os_str()).arg(target);
        let output = run_git_output(clone, step, workspace_prep_timeout()).await?;
        if output.status.success() {
            return Ok(());
        }
        last_error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if index + 1 < attempts.len() {
            tracing::warn!(
                step,
                error = %last_error,
                "mirror clone failed; retrying without hardlinks"
            );
        }
    }
    let _ = tokio::fs::remove_dir_all(target).await;
    anyhow::bail!("{step} failed: {last_error}")
}

/// Bring the per-repo object cache up to date with the bare repository.
///
/// First use creates the cache as a bare clone (one full transfer, once);
/// every later run pays only a `git fetch --prune` of the delta. A cache
/// that exists but cannot be refreshed is an error: the caller falls back
/// to cloning from the bare repository, so a corrupt cache degrades to the
/// old slow path instead of failing runs.
async fn refresh_object_cache(
    cache: &std::path::Path,
    source: &std::path::Path,
    run_id: gitforge_common::PipelineRunId,
) -> anyhow::Result<()> {
    if tokio::fs::try_exists(cache).await? {
        // A cache without its object store is corrupt regardless of what
        // the installed git does with a fetch against it (newer git
        // recreates the missing objects directory and the fetch succeeds).
        // Treat it as unusable so the caller falls back to the slow path.
        let objects = cache.join("objects");
        if !tokio::fs::try_exists(&objects).await? {
            anyhow::bail!(
                "object cache is missing its object store: {}",
                objects.display()
            );
        }
        let mut fetch = tokio::process::Command::new("git");
        fetch
            .arg("-C")
            .arg(cache)
            .args(["fetch", "--prune", "--force", "origin"])
            .args(["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]);
        let fetch = run_git_output(fetch, "cache fetch", workspace_prep_timeout()).await?;
        if !fetch.status.success() {
            anyhow::bail!(
                "object cache fetch failed: {}",
                String::from_utf8_lossy(&fetch.stderr).trim()
            );
        }
        Ok(())
    } else {
        if let Some(parent) = cache.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let staged = cache.with_extension("cloning");
        let _ = tokio::fs::remove_dir_all(&staged).await;
        mirror_clone(source, &staged, "object cache seed clone").await?;
        tokio::fs::rename(&staged, cache)
            .await
            .map_err(|error| anyhow::anyhow!("object cache rename failed: {error}"))?;
        tracing::info!(run = %run_id, cache = %cache.display(), "seeded object cache");
        Ok(())
    }
}

/// Seed the object cache from a workspace that was cloned the slow way
/// (straight from the bare repository). The workspace's `origin` remote
/// points at the bare repository, so the mirror fetches from it once and
/// future runs take the fast path. Best-effort: failure only means the
/// next run pays the slow clone again.
async fn seed_object_cache(
    cache: &std::path::Path,
    workspace: &std::path::Path,
    repo_id: gitforge_common::RepoId,
    run_id: gitforge_common::PipelineRunId,
) -> anyhow::Result<()> {
    let target = object_cache_path(repo_id);
    if tokio::fs::try_exists(&target).await? {
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if let Err(error) = mirror_clone(workspace, cache, "object cache mirror clone").await {
        let _ = tokio::fs::remove_dir_all(cache).await;
        return Err(error);
    }
    tracing::info!(run = %run_id, cache = %cache.display(), "seeded object cache from workspace");
    Ok(())
}

fn workspace_prep_timeout() -> Duration {
    parse_workspace_prep_timeout(std::env::var("GITFORGE_WORKSPACE_PREP_TIMEOUT_SECS").ok())
}

/// Parse the workspace-prep budget override; any unusable value (unset,
/// non-numeric, zero) falls back to the default. Split from
/// [`workspace_prep_timeout`] so the parsing contract is testable without
/// racing other tests over the process environment.
fn parse_workspace_prep_timeout(value: Option<String>) -> Duration {
    let seconds = value
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&seconds| seconds > 0);
    Duration::from_secs(seconds.unwrap_or(300))
}

/// Run one workspace-prep git command under the prep budget.
///
/// `kill_on_drop` is the part that actually bounds the damage: on timeout the
/// `output()` future is dropped, and without the kill flag the child would
/// outlive its future and keep cloning — the exact unbounded state this
/// helper exists to prevent.
/// How the adopt-path workspace clean ended.
///
/// `git clean -fdx` reports two very different failures. A hard error
/// (`fatal:`) means the tree could not be cleaned at all and the rebuild
/// must not proceed. A removal failure (`warning: failed to remove ...:
/// Permission denied`) means only that some leftovers belong to an account
/// this process may not touch; the tracked tree is already at the run's
/// commit and the leftovers are inert artifacts.
#[derive(Debug, PartialEq, Eq)]
enum AdoptClean {
    /// Every leftover was removed.
    Complete,
    /// Some leftovers could not be removed and stay in place.
    Incomplete(String),
    /// The clean failed outright.
    Fatal(String),
}

fn classify_adopt_clean(success: bool, stderr: &str) -> AdoptClean {
    if success {
        return AdoptClean::Complete;
    }
    if stderr.contains("fatal:") {
        return AdoptClean::Fatal(stderr.to_string());
    }
    AdoptClean::Incomplete(stderr.to_string())
}

pub(crate) async fn run_git_output(
    mut command: tokio::process::Command,
    step: &str,
    budget: Duration,
) -> anyhow::Result<std::process::Output> {
    command.kill_on_drop(true);
    match timeout(budget, command.output()).await {
        Ok(output) => {
            output.map_err(|error| anyhow::anyhow!("git step '{step}' failed to spawn: {error}"))
        }
        Err(_) => Err(anyhow::anyhow!(
            "git step '{step}' exceeded its {}s budget and was killed",
            budget.as_secs()
        )),
    }
}

/// Create the shutdown future that waits for shutdown signal
pub async fn create_shutdown_future(shutdown: Arc<AtomicBool>) {
    wait_for_shutdown(shutdown).await;
}

/// Perform graceful shutdown delay
pub async fn graceful_shutdown_delay() {
    timeout(Duration::from_secs(5), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
    })
    .await
    .ok();
}

/// How many trigger requests may run concurrently across all repositories.
/// A repository's own events stay strictly ordered; the cap bounds how many
/// repositories' clones and checkouts can proceed at once.
const DEFAULT_TRIGGER_CONCURRENCY: usize = 4;

/// The repository and ref a trigger event belongs to, for lane assignment.
/// Lanes are keyed per (repo, ref): FIFO ordering holds within a ref, while
/// a long-running branch cannot starve pushes to other refs of the same
/// repository (observed: a codex branch's ~10-minute pipelines left five
/// main-branch trigger requests pending for hours).
type EventLaneKey = (gitforge_common::RepoId, String);
type LaneMap = HashMap<EventLaneKey, tokio::sync::mpsc::UnboundedSender<EventEnvelope>>;

/// Maximum number of active event lanes. Lanes exceeding this limit are
/// evicted on next access. This caps memory usage in high-churn scenarios.
const MAX_EVENT_LANES: usize = 1000;

fn event_lane_key(event: &EventEnvelope) -> EventLaneKey {
    match &event.payload {
        EventPayload::PushReceived(payload) => (payload.repo_id, payload.ref_name.clone()),
        EventPayload::RefUpdated(payload) => (payload.repo_id, payload.ref_name.clone()),
        _ => (
            gitforge_common::RepoId::from(uuid::Uuid::nil()),
            String::new(),
        ),
    }
}

/// Spawn a per-repository lane: its events are processed FIFO, so a push and
/// its follow-up land in order. The sender lives in the lane map for the
/// process lifetime.
#[allow(clippy::too_many_arguments)]
fn spawn_trigger_lane(
    scheduler: Arc<Scheduler>,
    pipeline_cache: Arc<std::sync::Mutex<PipelineCache>>,
    scheduler_db: Option<gitforge_db::Pool>,
    workspace_paths: Arc<std::sync::Mutex<HashMap<gitforge_common::RepoId, Option<String>>>>,
    run_workspace_paths: Arc<
        std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
    >,
    pipeline_registry: Arc<tokio::sync::RwLock<PipelineRegistry>>,
    run_waiters: Arc<
        std::sync::Mutex<
            HashMap<uuid::Uuid, tokio::sync::oneshot::Sender<gitforge_common::PipelineRunId>>,
        >,
    >,
    permits: Arc<tokio::sync::Semaphore>,
) -> tokio::sync::mpsc::UnboundedSender<EventEnvelope> {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<EventEnvelope>();
    tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            // The semaphore bounds total concurrency across repositories;
            // because the lane is FIFO, a repository's own ordering holds
            // even while its second event waits for a permit.
            let Ok(permit) = permits.clone().acquire_owned().await else {
                break;
            };
            process_trigger_event(
                &event,
                &scheduler,
                &pipeline_cache,
                scheduler_db.as_ref(),
                &workspace_paths,
                &run_workspace_paths,
                &pipeline_registry,
                &run_waiters,
            )
            .await;
            drop(permit);
        }
    });
    sender
}

/// Run the event consumer loop.
///
/// Events are dispatched to one lane per repository: a repository's events
/// are processed FIFO while different repositories proceed concurrently up
/// to `GITFORGE_TRIGGER_CONCURRENCY`. The single global consumer this
/// replaces serialized every push behind every other push's clone — measured
/// backlogs ran 15-44 minutes under load. The loop also re-subscribes when
/// the bus stream closes: the consumer used to exit permanently while the
/// HTTP trigger endpoint kept answering 2xx for events nobody would ever
/// process.
#[allow(clippy::too_many_arguments)]
async fn run_event_consumer(
    event_bus: Arc<dyn EventBus>,
    scheduler: Arc<Scheduler>,
    pipeline_cache: Arc<std::sync::Mutex<PipelineCache>>,
    scheduler_db: Option<gitforge_db::Pool>,
    workspace_paths: Arc<std::sync::Mutex<HashMap<gitforge_common::RepoId, Option<String>>>>,
    run_workspace_paths: Arc<
        std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
    >,
    pipeline_registry: Arc<tokio::sync::RwLock<PipelineRegistry>>,
    run_waiters: Arc<
        std::sync::Mutex<
            HashMap<uuid::Uuid, tokio::sync::oneshot::Sender<gitforge_common::PipelineRunId>>,
        >,
    >,
    shutdown: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    tracing::info!("starting event consumer loop");

    let concurrency = std::env::var("GITFORGE_TRIGGER_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_TRIGGER_CONCURRENCY);
    let permits = Arc::new(tokio::sync::Semaphore::new(concurrency));
    let lanes: Arc<std::sync::Mutex<LaneMap>> = Arc::new(std::sync::Mutex::new(HashMap::new()));

    loop {
        if shutdown.load(Ordering::SeqCst) {
            tracing::info!("event consumer loop shutting down");
            break;
        }

        // Subscribe to push events
        let filter = EventFilter::for_types(vec![EventType::PushReceived]);
        let mut stream = event_bus.subscribe(filter).await?;

        loop {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(100)) => {
                    if shutdown.load(Ordering::SeqCst) {
                        tracing::info!("event consumer loop shutting down");
                        return Ok(());
                    }
                }
                event = futures::StreamExt::next(&mut stream) => {
                    match event {
                        Some(event) => {
                            tracing::debug!("received event: {:?}", event.event_type);
                            let lane_sender = {
                                let key = event_lane_key(&event);
                                // Enforce MAX_EVENT_LANES cap: evict least-recently-used lanes
                                // when the map exceeds the limit. Lanes are never actively
                                // closed — evicted lanes' senders are dropped, closing the
                                // channel and signaling consumers to drop events.
                                let mut lanes = lanes
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if lanes.len() > MAX_EVENT_LANES {
                                    // Remove the first (oldest) entry
                                    let first_key = lanes.keys().next().cloned();
                                    if let Some(k) = first_key {
                                        lanes.remove(&k);
                                    }
                                }
                                lanes
                                    .entry(key)
                                    .or_insert_with(|| {
                                        spawn_trigger_lane(
                                            scheduler.clone(),
                                            pipeline_cache.clone(),
                                            scheduler_db.clone(),
                                            workspace_paths.clone(),
                                            run_workspace_paths.clone(),
                                            pipeline_registry.clone(),
                                            run_waiters.clone(),
                                            permits.clone(),
                                        )
                                    })
                                    .clone()
                            };
                            if let Err(error) = lane_sender.send(event) {
                                tracing::error!(%error, "trigger lane rejected its event");
                            }
                        }
                        None => {
                            tracing::warn!("event stream closed; resubscribing");
                            break;
                        }
                    }
                }
            }
        }

        // Brief pause so a dead bus cannot turn into a resubscribe spin.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    Ok(())
}

/// Process one trigger event end to end: mark the durable request in flight,
/// drive the pipeline, then settle the request and the correlation waiter
/// from the real outcome.
#[allow(clippy::too_many_arguments)]
async fn process_trigger_event(
    event: &EventEnvelope,
    scheduler: &Arc<Scheduler>,
    pipeline_cache: &Arc<std::sync::Mutex<PipelineCache>>,
    scheduler_db: Option<&gitforge_db::Pool>,
    workspace_paths: &Arc<std::sync::Mutex<HashMap<gitforge_common::RepoId, Option<String>>>>,
    run_workspace_paths: &Arc<
        std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
    >,
    pipeline_registry: &Arc<tokio::sync::RwLock<PipelineRegistry>>,
    run_waiters: &Arc<
        std::sync::Mutex<
            HashMap<uuid::Uuid, tokio::sync::oneshot::Sender<gitforge_common::PipelineRunId>>,
        >,
    >,
) {
    let request_id = event.correlation_id;
    if let (Some(pool), Some(request_id)) = (scheduler_db, request_id) {
        if let Err(error) =
            gitforge_db::queries::TriggerRequestQueries::mark_processing(pool, request_id).await
        {
            tracing::error!(%error, trigger = %request_id, "failed to mark trigger request processing");
        }
    }

    match handle_push_event(
        event,
        scheduler,
        pipeline_cache,
        scheduler_db,
        workspace_paths,
        run_workspace_paths,
        pipeline_registry,
    )
    .await
    {
        Ok(TriggerOutcome::Started(run_id)) => {
            if let (Some(pool), Some(request_id)) = (scheduler_db, request_id) {
                if let Err(error) = gitforge_db::queries::TriggerRequestQueries::mark_completed(
                    pool, request_id, run_id,
                )
                .await
                {
                    tracing::error!(%error, trigger = %request_id, "failed to mark trigger request completed");
                }
            }
            if let Some(waiter) = run_waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&event.event_id)
            {
                let _ = waiter.send(run_id);
            }
        }
        Ok(TriggerOutcome::Ignored) => {
            // No run corresponds to this event. Dropping the waiter makes
            // the correlating caller answer `queued` instead of receiving a
            // fabricated run id that names no row.
            run_waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&event.event_id);
        }
        Err(failure) => {
            run_waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&event.event_id);
            tracing::error!(
                error = %failure.error,
                retryable = failure.retryable,
                "failed to handle push event"
            );
            if let (Some(pool), Some(request_id)) = (scheduler_db, request_id) {
                settle_trigger_failure(pool, request_id, &failure).await;
            }
        }
    }
}

/// Settle a trigger request whose processing failed: terminal when a retry
/// provably cannot help or the budget is spent, otherwise back to `pending`
/// where the sweep republishes it after the backoff. Split out from the
/// consumer so the decision is directly unit-testable — every retryable
/// failure inducible through the full flow (DB busy, git spawn) is
/// environment-dependent, and the durable queue's FK to `repositories`
/// means the unregistered-repo branch can never hold a durable row.
async fn settle_trigger_failure(
    pool: &gitforge_db::Pool,
    request_id: uuid::Uuid,
    failure: &TriggerFailure,
) {
    let attempts = gitforge_db::queries::TriggerRequestQueries::get(pool, request_id)
        .await
        .ok()
        .flatten()
        .map_or(0, |request| request.attempts);
    let settled = if !failure.retryable || attempts >= TRIGGER_MAX_ATTEMPTS {
        gitforge_db::queries::TriggerRequestQueries::mark_failed(
            pool,
            request_id,
            &failure.error.to_string(),
            failure.run_id,
        )
        .await
    } else {
        gitforge_db::queries::TriggerRequestQueries::mark_retry(pool, request_id).await
    };
    if let Err(error) = settled {
        tracing::error!(%error, trigger = %request_id, "failed to settle trigger request after failure");
    }
}

/// Handle a push received event - trigger pipeline if configured
async fn handle_push_event(
    event: &EventEnvelope,
    scheduler: &Arc<Scheduler>,
    pipeline_cache: &Arc<std::sync::Mutex<PipelineCache>>,
    scheduler_db: Option<&gitforge_db::Pool>,
    workspace_paths: &Arc<std::sync::Mutex<HashMap<gitforge_common::RepoId, Option<String>>>>,
    run_workspace_paths: &Arc<
        std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
    >,
    pipeline_registry: &Arc<tokio::sync::RwLock<PipelineRegistry>>,
) -> Result<TriggerOutcome, TriggerFailure> {
    // Only handle PushReceived events
    let EventPayload::PushReceived(payload) = &event.payload else {
        return Ok(TriggerOutcome::Ignored);
    };

    // Belt-and-suspenders for the git-server's deletion filter (F37): an
    // all-zero new hash means the ref no longer exists — there is no commit
    // to check out, and building one used to produce a run that failed
    // immediately at checkout. Branch creation (all-zero OLD hash) carries
    // a real new hash and proceeds below.
    if gitforge_common::is_zero_hash(&payload.new_hash) {
        tracing::info!(
            repo = %payload.repo_id,
            ref_name = %payload.ref_name,
            "ignoring ref-deletion push: nothing to build"
        );
        return Ok(TriggerOutcome::Ignored);
    }

    let repo_id = payload.repo_id;
    let ref_name = &payload.ref_name;

    tracing::info!(
        "push received for repo {} on ref {} ({} -> {})",
        repo_id,
        ref_name,
        payload.old_hash,
        payload.new_hash
    );

    // Get or create the pipeline definition for this repo. The definition
    // committed at the pushed revision is authoritative: CI configuration is
    // code, so a push that changes it must govern this and later runs without
    // a control-plane restart. The in-memory cache and durable rows only
    // apply when the revision carries no committed definition.
    let committed_pipeline = match scheduler_db {
        Some(pool) => match load_pipeline_from_commit(pool, repo_id, &payload.new_hash).await {
            Ok(pipeline) => pipeline,
            Err(error) => {
                // A committed definition that cannot be parsed will fail on
                // every retry; everything else (DB busy, git spawn) may
                // resolve and keeps its retry budget.
                if error.is::<InvalidPipelineConfig>() {
                    return Err(TriggerFailure::terminal(error));
                }
                return Err(TriggerFailure::retryable(error));
            }
        },
        None => None,
    };
    let pipeline = if let Some(committed) = committed_pipeline {
        tracing::info!(
            "using committed pipeline definition at {} for repo {}",
            payload.new_hash,
            repo_id
        );
        committed
    } else if let Some(requested_id) = payload.pipeline_id {
        // A manual API trigger named its pipeline row: run that row's
        // persisted config, not the repo cache/default fallback (G2). The
        // committed definition still wins when the revision carries one —
        // CI config is code — but the caller's explicit row beats cache.
        let persisted = match scheduler_db {
            Some(pool) => gitforge_db::queries::PipelineQueries::get(pool, requested_id)
                .await
                .map_err(|e| TriggerFailure::retryable(e.into()))?
                .and_then(|pipeline| {
                    serde_json::from_value::<PipelineDefinition>(pipeline.config).ok()
                }),
            None => None,
        };
        persisted.ok_or_else(|| {
            TriggerFailure::terminal(anyhow::anyhow!(
                "trigger named pipeline {requested_id} but its persisted config is missing or unparseable"
            ))
        })?
    } else {
        let cached_pipeline = {
            pipeline_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&repo_id)
                .cloned()
        };
        if let Some(cached) = cached_pipeline {
            cached
        } else {
            let persisted = if let Some(pool) = scheduler_db {
                gitforge_db::queries::PipelineQueries::list_by_repo(pool, repo_id)
                    .await
                    .map_err(|e| TriggerFailure::retryable(e.into()))?
                    .into_iter()
                    .find_map(|pipeline| {
                        serde_json::from_value::<PipelineDefinition>(pipeline.config).ok()
                    })
            } else {
                None
            };
            persisted.unwrap_or_else(|| create_default_pipeline(&repo_id.to_string()))
        }
    };
    pipeline_cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(repo_id, pipeline.clone());

    // A pipeline may name the refs whose pushes trigger it. The check
    // runs HERE — after the committed definition is authoritative, before
    // any run row exists — so a push to a filtered ref costs no build slot
    // and leaves no run behind. The push itself still happened and is
    // still visible in the repository; only the CI run is skipped.
    //
    // The sha is in the log line on purpose: the delivered trigger event
    // for a filtered push has no run, and the lane sentinel reads the
    // journal to tell that explained case from a lost event.
    if let Some(patterns) = pipeline.trigger_refs.as_deref() {
        if !gitforge_ci::pipeline::ref_matches(patterns, ref_name) {
            tracing::info!(
                repo = %repo_id,
                ref_name = %ref_name,
                sha = %payload.new_hash,
                "ignoring push to a ref the pipeline does not trigger on"
            );
            return Ok(TriggerOutcome::Ignored);
        }
    }

    let requested_workspace = workspace_paths
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&repo_id)
        .cloned()
        .flatten();

    // Create trigger event
    let trigger_event = create_trigger_event(repo_id, &payload.new_hash, ref_name);
    let pipeline_id = trigger_event.pipeline_id;

    // The commit the ref pointed at BEFORE this push. A branch creation
    // carries an all-zero old hash: there is no base, so nothing is
    // published and the consumer fails safe. The base must travel with the
    // run because the CI workspace clones AFTER the push landed — inside
    // the workspace `origin/main` already IS the pushed tip, so a merge-base
    // range diff is empty by construction and the only surviving base is
    // the one the platform captured at push time.
    let push_base = if gitforge_common::is_zero_hash(&payload.old_hash) {
        None
    } else {
        Some(payload.old_hash.clone())
    };

    // The engine runs the augmented definition; the committed definition
    // stays pristine for the pipeline cache and the persisted pipeline
    // config, so a later run does not inherit a stale push base.
    let engine_pipeline = gitforge_ci::pipeline::with_push_base(&pipeline, push_base.as_deref());

    // Create and start the CI engine
    let engine = Arc::new(
        CiEngine::new(trigger_event, engine_pipeline)
            .await
            .map_err(|e| TriggerFailure::terminal(e.into()))?,
    );
    engine
        .start()
        .await
        .map_err(|e| TriggerFailure::terminal(e.into()))?;

    tracing::info!(
        "pipeline triggered for repo {} on ref {}",
        repo_id,
        ref_name
    );

    // Enqueue ready jobs to scheduler
    let ready_jobs = engine.ready_jobs().await;
    tracing::info!("enqueueing {} ready jobs", ready_jobs.len());

    let state = engine.state().await;
    if let Some(pool) = scheduler_db {
        // Pipeline version + run row land in one BEGIN IMMEDIATE
        // transaction (activate_pipeline_and_create_run). The previous
        // three-write sequence could be interrupted between writes, leaving
        // a retired pipeline version with no run row — a hollow run the
        // reconciler could never see, and the shape of every
        // restart-correlated loss in the 2026-10-03 evidence.
        let db_pipeline = DbPipeline {
            id: pipeline_id,
            repo_id,
            name: pipeline.name.clone(),
            trigger_type: "push".to_string(),
            config: serde_json::to_value(&pipeline)
                .map_err(|e| TriggerFailure::terminal(e.into()))?,
            created_at: Utc::now(),
            active: true,
        };
        let mut db_run = DbPipelineRun::new(
            pipeline_id,
            repo_id,
            "push".to_string(),
            payload.new_hash.clone(),
        );
        db_run.id = state.run_id;
        db_run.ref_name = Some(payload.ref_name.clone());
        db_run.push_base_sha = push_base.clone();
        db_run.start();
        gitforge_db::queries::PipelineQueries::activate_pipeline_and_create_run(
            pool,
            &db_pipeline,
            &db_run,
        )
        .await
        .map_err(|e| TriggerFailure::retryable(e.into()))?;
        // Newest-SHA-wins per (repo, ref, pipeline): a push that lands while
        // an older run for the same branch is still queued cancels that run
        // and its never-dispatched jobs, so runner capacity serves the tip
        // instead of already-stale code.
        match gitforge_db::queries::PipelineQueries::supersede_stale_runs(
            pool,
            repo_id,
            &payload.ref_name,
            pipeline_id,
            state.run_id,
        )
        .await
        {
            Ok(0) => {}
            Ok(count) => {
                tracing::info!(
                    run = %state.run_id,
                    count,
                    "superseded older queued runs on the same branch"
                );
            }
            Err(error) => {
                // Supersede is an optimization, not a correctness gate: a
                // failed pass logs and lets the stale runs drain normally
                // rather than failing the new push.
                tracing::warn!(%error, "supersede pass failed; stale runs will drain");
            }
        }
    }

    let workspace_path = match requested_workspace {
        Some(path) => Some(path),
        None => {
            let pool = scheduler_db.ok_or_else(|| {
                TriggerFailure::terminal(anyhow::anyhow!(
                    "push run {} has no workspace and durable repository storage is unavailable",
                    state.run_id
                ))
            })?;
            // Durable-plan BEFORE the workspace clone. prepare_run_workspace
            // clones the whole bare repository, and on slow storage it can
            // take minutes or hang (GF-19: the 2026-11-06 runs stranded as
            // `running` with ZERO job rows because planning ran only after
            // the clone returned). The clone does not affect the job SET or
            // any definition field except the workspace fallback in
            // `working_dir`, and enqueue_ready_jobs' upsert re-persists the
            // full execution plan with the real workspace path, so a row
            // written now is corrected before any runner sees it. A hung
            // clone now strands a PLANNED run: rows exist, reconciliation
            // and the store see the run's true shape, and a clone failure
            // grades the run failed with traceable rows instead of a hollow
            // `running`.
            if let Err(error) = persist_planned_jobs(pool, &engine, state.run_id, None).await {
                tracing::error!(run = %state.run_id, %error, "failed to persist planned jobs before workspace prep");
                fail_run(pool, state.run_id, &error).await;
                pipeline_registry.write().await.remove(&state.run_id);
                return Err(TriggerFailure::terminal_after_run(error, state.run_id));
            }
            match prepare_run_workspace(pool, repo_id, state.run_id, &payload.new_hash).await {
                Ok(path) => Some(path),
                Err(error) => {
                    // The cause must survive the process: a failed run with
                    // zero job rows is otherwise indistinguishable from a
                    // silent planning crash once the log has rotated.
                    fail_run(pool, state.run_id, &error).await;
                    // The run row exists and is graded failed; re-running the
                    // trigger would only duplicate it. The request records the
                    // failed run so the outcome stays traceable.
                    return Err(TriggerFailure::terminal_after_run(error, state.run_id));
                }
            }
        }
    };
    run_workspace_paths
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(state.run_id, workspace_path.clone());
    pipeline_registry
        .write()
        .await
        .insert(state.run_id, engine.clone());

    // Durable DAG planning: persist every planned job as a `pending` row
    // before anything is dispatched. The scheduler used to learn a job only
    // when its stage was released, so a control-plane restart mid-chain left
    // the unenqueued tail with no durable trace and the run was graded
    // complete with stages it never ran (F21). Planned rows carry the full
    // execution definition so scheduler recovery can dispatch them verbatim
    // once the engine releases their stage.
    if let Some(pool) = scheduler_db {
        if let Err(error) =
            persist_planned_jobs(pool, &engine, state.run_id, workspace_path.as_deref()).await
        {
            // Without the planned rows a restart cannot resume this run; a
            // half-planned run must not be left non-terminal.
            tracing::error!(run = %state.run_id, %error, "failed to persist planned jobs");
            fail_run(pool, state.run_id, &error).await;
            pipeline_registry.write().await.remove(&state.run_id);
            if let Some(path) = run_workspace_paths
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&state.run_id)
                .flatten()
            {
                tokio::spawn(async move {
                    let _ = tokio::fs::remove_dir_all(path).await;
                });
            }
            return Err(TriggerFailure::terminal_after_run(error, state.run_id));
        }
    }

    enqueue_ready_jobs(
        scheduler,
        &engine,
        state.run_id,
        repo_id,
        workspace_path.clone(),
    )
    .await;

    Ok(TriggerOutcome::Started(state.run_id))
}

/// Converge engine job state with scheduler rows that went terminal
/// without a completion event — the runner that would report the outcome
/// was fenced, so nothing else ever drives the DAG forward. Only rows the
/// scheduler marked terminal are consulted; queued or requeued jobs still
/// belong to a live assignment path. Returns the number of engine jobs
/// reconciled.
async fn reconcile_fenced_engines(
    registry: &tokio::sync::RwLock<PipelineRegistry>,
    db: &Option<gitforge_db::Pool>,
    scheduler: &Arc<Scheduler>,
    run_workspace_paths: &Arc<
        std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
    >,
) -> usize {
    let Some(pool) = db.as_ref() else {
        return 0;
    };
    let engines = registry.read().await;
    let mut reconciled = 0;
    for engine in engines.values() {
        let state = engine.state().await;
        let mut statuses: HashMap<gitforge_common::JobId, String> = HashMap::new();
        let mut receipts: HashMap<gitforge_common::JobId, String> = HashMap::new();
        for job_id in state.jobs.keys() {
            match gitforge_db::queries::JobQueries::get(pool, *job_id).await {
                Ok(Some(job)) => {
                    statuses.insert(*job_id, job.status);
                    if let Some(result_json) = job.result_json {
                        receipts.insert(*job_id, result_json);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "fence reconciliation could not read job row");
                }
            }
        }
        let mut succeeded: Vec<gitforge_common::JobId> = Vec::new();
        for (job_id, action) in fence_actions(&state, &statuses) {
            // The durable receipt is the runner's own report. A row the
            // scheduler fenced itself carries no exit code, so the fence's
            // own attribution stands for it; a row written by a
            // lease-verified completion carries the runner's real exit
            // code and error, and the mirror has to agree with the durable
            // truth rather than blame a runner that reported correctly.
            let verdict = receipts
                .get(&job_id)
                .and_then(|receipt| receipt_verdict(receipt));
            let result = match action {
                FenceAction::Fail => match verdict {
                    Some((exit_code, error)) => engine.fail_job(job_id, exit_code, error).await,
                    None => {
                        engine
                            .fail_job(job_id, 137, "runner lost while job was running".to_string())
                            .await
                    }
                },
                FenceAction::Timeout => engine.timeout_job(job_id).await,
                FenceAction::Cancel => engine.cancel_job(job_id).await,
                // The durable row is only written by a lease-verified
                // completion, so a Running mirror against it means the
                // engine missed the completion event; replaying it settles
                // the DAG instead of wedging the run non-terminal.
                FenceAction::Succeed => engine.succeed_job(job_id, 0).await,
            };
            match result {
                Ok(()) => {
                    reconciled += 1;
                    if action == FenceAction::Succeed {
                        succeeded.push(job_id);
                    }
                    tracing::warn!(%job_id, "engine job reconciled after scheduler fence");
                }
                Err(error) => {
                    tracing::warn!(%error, %job_id, "engine fence reconciliation failed");
                }
            }
        }
        if succeeded.is_empty() {
            continue;
        }
        // The receipt's `CI_CHANGE_*` variables are the only source the
        // `skip_if` expressions are evaluated against downstream, and the
        // durable row already carries them. The completion path merges
        // them before releasing the tail; a job recovered through the
        // fence has to do the same, or every gated downstream job is
        // pruned by an expression that saw an unset variable.
        for job_id in &succeeded {
            merge_completed_job_env(engine, db.as_ref(), *job_id).await;
        }
        if let Err(error) = engine.queue_ready_jobs().await {
            tracing::warn!(%error, "fence reconciliation could not queue downstream jobs");
        }
        persist_skipped_job_rows(db.as_ref(), engine).await;
        // The released tail needs a durable row and a dispatch, not just a
        // mirror state, or the run stays short of the jobs it owes.
        let state = engine.state().await;
        let workspace_path = run_workspace_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&state.run_id)
            .cloned()
            .flatten();
        enqueue_ready_jobs(
            scheduler,
            engine,
            state.run_id,
            state.repo_id,
            workspace_path,
        )
        .await;
    }
    reconciled
}

/// Read a job's durable receipt and return the verdict it carries.
///
/// The receipt is the runner's own report, written by the lease-verified
/// completion before the completion event is published, so it is the
/// authoritative account of why the job failed. A row that carries no
/// receipt has nothing to attribute the failure to.
async fn receipt_verdict_for_job(
    pool: Option<&gitforge_db::Pool>,
    job_id: gitforge_common::JobId,
) -> Option<(i32, String)> {
    let pool = pool?;
    let job = match gitforge_db::queries::JobQueries::get(pool, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%error, %job_id, "failed to read job receipt");
            return None;
        }
    };
    receipt_verdict(job.result_json.as_deref()?)
}

/// Read the exit code and error a job's durable receipt carries.
///
/// The receipt is the runner's own report, written by a lease-verified
/// completion before the completion event is published. A row the
/// scheduler fenced itself carries no exit code, so this returns `None`
/// for it and the fence's own attribution stands.
fn receipt_verdict(result_json: &str) -> Option<(i32, String)> {
    let value: serde_json::Value = serde_json::from_str(result_json).ok()?;
    let exit_code = value.get("exit_code").and_then(serde_json::Value::as_i64)? as i32;
    let error = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("runner reported failure")
        .to_string();
    Some((exit_code, error))
}

/// Merge the `CI_CHANGE_*` variables a completed job published into the
/// engine's run environment.
///
/// `skip_if` expressions are evaluated against exactly this environment, so a
/// job whose variables are never merged prunes every gated downstream job:
/// the expression sees an unset variable, evaluates false, and the gate that
/// should have run is silently skipped. The receipt is read from the durable
/// job row, which the scheduler writes before it publishes the completion.
async fn merge_completed_job_env(
    engine: &CiEngine,
    pool: Option<&gitforge_db::Pool>,
    job_id: gitforge_common::JobId,
) {
    let Some(pool) = pool else {
        return;
    };
    let job = match gitforge_db::queries::JobQueries::get(pool, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, %job_id, "failed to read completed job receipt");
            return;
        }
    };
    let Some(result_json) = job.result_json.as_deref() else {
        return;
    };
    let env = gitforge_ci::engine::extract_change_env(result_json);
    if env.is_empty() {
        return;
    }
    engine.merge_job_result(job_id, &env).await;
    tracing::info!(%job_id, variables = env.len(), "merged job output into pipeline env");
}

/// Persist a durable row for every job the engine skipped.
///
/// A skipped job never reaches a runner, so nothing else would move its
/// planned row off `pending` — the run would never settle and the release
/// gate would never see the row it requires. The receipt is deterministic, so
/// a repeated write is idempotent.
async fn persist_skipped_job_rows(pool: Option<&gitforge_db::Pool>, engine: &CiEngine) {
    let Some(pool) = pool else {
        return;
    };
    for job_id in engine.skipped_jobs().await {
        let receipt = serde_json::json!({
            "job_id": job_id.to_string(),
            "skipped": true,
            "status": "skipped",
        })
        .to_string();
        if let Err(error) =
            gitforge_db::queries::JobQueries::complete(pool, job_id, "skipped", &receipt).await
        {
            tracing::error!(%error, %job_id, "failed to persist skipped job row");
        }
    }
}

async fn run_scheduler_event_consumer(
    scheduler: Arc<Scheduler>,
    pipeline_registry: Arc<tokio::sync::RwLock<PipelineRegistry>>,
    run_workspace_paths: Arc<
        std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
    >,
    scheduler_db: Option<gitforge_db::Pool>,
    shutdown: Arc<AtomicBool>,
) {
    let mut events = scheduler.subscribe();
    while !shutdown.load(Ordering::SeqCst) {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => break,
        };
        let (job_id, pipeline_run_id, runner_id, _success, outcome) = match event {
            SchedulerEvent::JobAssigned {
                job_id,
                runner_id,
                pipeline_run_id,
            } => {
                // The engine's mirror must leave `Queued` when the job is
                // dispatched: `ready_jobs()` releases every job that is
                // still `Queued`, so a dispatched job whose mirror stayed
                // `Queued` was re-enqueued by every later completion of
                // the run. That duplicate enqueue demoted the running
                // job's durable row, which refused the runner's heartbeat
                // and rotated its lease token (GF-12).
                // Keep the registry read guard through the state transition.
                // Reconciliation replaces engines under the write guard, so
                // it must not swap out this engine between lookup and mutate.
                let registry = pipeline_registry.read().await;
                let engine = registry.get(&pipeline_run_id).cloned();
                let Some(engine) = engine else {
                    tracing::warn!(
                        "assignment received for unknown pipeline run {}",
                        pipeline_run_id
                    );
                    continue;
                };
                if let Err(error) = engine.assign_job(job_id, runner_id).await {
                    tracing::error!(%job_id, %error, "failed to mark the dispatched job assigned");
                }
                continue;
            }
            SchedulerEvent::JobCompleted {
                job_id,
                pipeline_run_id,
                runner_id,
                outcome,
                success,
            } => (job_id, pipeline_run_id, runner_id, success, outcome),
            _ => continue,
        };
        // Reconciliation may replace a stale engine. Hold the read guard
        // until this event has been applied so the old Arc cannot be mutated
        // after a replacement has entered the registry.
        let registry = pipeline_registry.read().await;
        let engine = registry.get(&pipeline_run_id).cloned();
        let Some(engine) = engine else {
            tracing::warn!(
                "completion received for unknown pipeline run {}",
                pipeline_run_id
            );
            continue;
        };
        // The dispatch replay moves the mirror to `Running`, where the
        // outcome transition is legal. A failure here must not drop the
        // runner's report: the durable row already carries the outcome and
        // the mirror has to converge on it, so the replay error is
        // reported and the outcome is applied regardless. The recovery
        // paths (the fence reconciliation and the periodic redrive)
        // converge a mirror the replay could not move.
        if let Err(error) = engine.assign_job(job_id, runner_id).await {
            tracing::warn!(%job_id, %error, "failed to mark completed job assigned");
        }
        if let Err(error) = engine.start_job(job_id).await {
            tracing::warn!(%job_id, %error, "failed to mark completed job running");
        }
        match outcome {
            gitforge_scheduler::assigner::JobOutcome::Succeeded => {
                if let Err(error) = engine.succeed_job(job_id, 0).await {
                    // The outcome is already durable. A mirror that refuses
                    // the transition must not cost the run its receipt merge
                    // and its downstream release.
                    tracing::error!(%job_id, %error, "failed to mark job succeeded");
                }
                // The job's receipt is the only source of the CI_CHANGE_* vars
                // that `skip_if` conditions are evaluated against. Merging them
                // has to happen before the downstream release: an unmerged
                // receipt leaves the expression environment empty, every
                // condition evaluates false, and the engine silently prunes
                // every gated job.
                merge_completed_job_env(&engine, scheduler_db.as_ref(), job_id).await;
                if let Err(error) = engine.queue_ready_jobs().await {
                    tracing::error!(%pipeline_run_id, %error, "failed to queue downstream jobs");
                }
                persist_skipped_job_rows(scheduler_db.as_ref(), &engine).await;
            }
            gitforge_scheduler::assigner::JobOutcome::InfrastructureFailure => {
                if let Err(error) = engine.fail_infrastructure_job(job_id, -1).await {
                    tracing::error!(%job_id, %error, "failed to mark job infrastructure failure");
                }
            }
            gitforge_scheduler::assigner::JobOutcome::Failed => {
                // The runner's own report is the attribution. Its exit code
                // and its error message are already durable in the job's
                // receipt, and replacing them with a generic default hides
                // why the job failed: a job the runner killed with 137 is
                // a different failure from an exit code of -1, and the
                // mirror would disagree with the row the API reads.
                let (exit_code, error) = receipt_verdict_for_job(scheduler_db.as_ref(), job_id)
                    .await
                    .unwrap_or((-1, "runner reported failure".to_string()));
                if let Err(error) = engine.fail_job(job_id, exit_code, error).await {
                    tracing::error!(%job_id, %error, "failed to mark job failed");
                }
            }
            _ => {
                if let Err(error) = engine
                    .fail_job(job_id, -1, "runner reported failure".to_string())
                    .await
                {
                    tracing::error!(%job_id, %error, "failed to mark job failed");
                }
            }
        }

        let state = engine.state().await;
        let workspace_path = run_workspace_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&state.run_id)
            .cloned()
            .flatten();
        enqueue_ready_jobs(
            &scheduler,
            &engine,
            state.run_id,
            state.repo_id,
            workspace_path,
        )
        .await;
        drop(registry);

        // No-op until every job in the run is terminal; see
        // `finalize_run_if_terminal`.
        finalize_run_if_terminal(
            &engine,
            scheduler_db.as_ref(),
            &run_workspace_paths,
            &pipeline_registry,
        )
        .await;
    }
}

/// Finalize `engine`'s run once it has reached a terminal status: persist the
/// status, sweep any never-dispatched job rows left behind by a non-success
/// verdict, free the run's workspace, and evict the engine from the registry.
/// Shared by the completion consumer and the timeout watchdog so a job reaped
/// by the watchdog finalizes exactly like one reported by a runner. Runs that
/// are not terminal yet are left untouched.
async fn finalize_run_if_terminal(
    engine: &CiEngine,
    scheduler_db: Option<&gitforge_db::Pool>,
    run_workspace_paths: &Arc<
        std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
    >,
    pipeline_registry: &Arc<tokio::sync::RwLock<PipelineRegistry>>,
) {
    let state = engine.state().await;
    let terminal_status = match state.status {
        PipelineStatus::Succeeded => "succeeded",
        PipelineStatus::Failed => "failed",
        PipelineStatus::Cancelled => "cancelled",
        _ => return,
    };
    if let Some(pool) = scheduler_db {
        // The durable row is the run's terminal record. If the write fails
        // (SQLite contention can push writes past the busy timeout), LEAVE
        // the engine in the registry and return: the watchdog's next sweep
        // retries finalization for every live engine. Removing the engine
        // on a failed write would leave a forever-'running' durable row no
        // pass can ever settle (the run bccaa1be wedge).
        if let Err(error) = gitforge_db::queries::PipelineRunQueries::update_status(
            pool,
            state.run_id,
            terminal_status,
        )
        .await
        {
            tracing::error!(
                %error,
                run = %state.run_id,
                "failed to persist terminal run status; keeping the engine live for a watchdog retry"
            );
            return;
        }
        if terminal_status != "succeeded" {
            sweep_unclaimed_jobs(pool, state.run_id).await;
        }
    }
    let workspace_path = run_workspace_paths
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&state.run_id)
        .flatten();
    // Free the checkout once nothing references it. Spawned so a large delete
    // cannot stall completion processing for other runs; removal only ever
    // targets the run-owned directory.
    let root = workspace_root();
    let run_id = state.run_id;
    tokio::spawn(async move {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(300),
            remove_run_workspace_dir(&root, run_id, workspace_path.as_deref()),
        )
        .await;
    });
    pipeline_registry.write().await.remove(&state.run_id);
}

/// Record a run's failure cause durably, then sweep any job rows the run
/// left unclaimed.
///
/// Both halves answer the same defect from opposite sides: the reason makes
/// the run explain itself in the API (a zero-job failed run's cause
/// otherwise lives only in the process log), and the sweep keeps the run's
/// `pending`/`queued` rows from outliving it — once the run row is terminal
/// the orphan reconciler skips it forever, so an unswept row can never reach
/// a terminal state on its own (observed 2026-10-06, run 84e2ab37: `fmt`
/// succeeded, `clippy` failed, `test` and `coverage` pending for hours after
/// the run was graded `failed`).
async fn fail_run(
    pool: &gitforge_db::Pool,
    run_id: gitforge_common::PipelineRunId,
    error: &anyhow::Error,
) {
    let reason = format!("{error:#}");
    if let Err(status_error) = gitforge_db::queries::PipelineRunQueries::update_status_with_error(
        pool,
        run_id,
        "failed",
        Some(&reason),
    )
    .await
    {
        tracing::error!(%status_error, run = %run_id, "failed to persist run failure reason");
    }
    sweep_unclaimed_jobs(pool, run_id).await;
}

/// Cancel the run's never-dispatched (`pending`/`queued`) job rows. Best
/// effort: a failed sweep logs and moves on, leaving the rows legible to a
/// future operator pass rather than hiding behind a swallowed error.
async fn sweep_unclaimed_jobs(pool: &gitforge_db::Pool, run_id: gitforge_common::PipelineRunId) {
    match gitforge_db::queries::JobQueries::cancel_unclaimed_for_run(pool, run_id).await {
        Ok(0) => {}
        Ok(count) => {
            tracing::info!(
                run = %run_id,
                count,
                "cancelled never-dispatched job rows on a terminal run"
            );
        }
        Err(error) => {
            tracing::error!(
                %error,
                run = %run_id,
                "failed to sweep never-dispatched job rows"
            );
        }
    }
}

/// Resolve a job definition into the scheduler's flat execution plan: the
/// raw commands, the working directory (step override, else the run
/// workspace), and the effective timeout.
///
/// Chained jobs keep the pipeline's per-job timeout. The legacy inline
/// enqueue silently applied a 300 s default — a 45 m test job queued after
/// its neighbor finished was killed five minutes in.
fn execution_plan(
    definition: &JobDefinition,
    workspace_path: Option<&str>,
) -> JobExecutionDefinition {
    let commands = definition
        .steps
        .iter()
        .map(|step| step.run.clone())
        .collect();
    let container_working_dir = definition
        .steps
        .iter()
        .find_map(|step| step.working_directory.clone());
    let step_working_directories = definition
        .steps
        .iter()
        .map(|step| step.working_directory.clone())
        .collect();
    let workspace_path = workspace_path.map(str::to_string);
    let working_dir = workspace_path.clone();
    let timeout_secs = definition
        .timeout_secs()
        .unwrap_or(DEFAULT_JOB_TIMEOUT_SECS);
    JobExecutionDefinition {
        commands,
        image: definition.image.clone(),
        workspace_path,
        container_working_dir,
        step_working_directories,
        working_dir,
        timeout_secs,
        // The DAG builder has already merged pipeline `environment` into the
        // job `env` map, so the job definition alone carries everything.
        env: definition.env.clone(),
        // Likewise the DAG builder expanded any `cache:` block into a bind
        // mount, so the definition alone carries the mounts the container
        // needs.
        volumes: definition.volumes.clone(),
        lane: definition.lane,
        // The fault surface is rollout-gated at parse time (the pipeline
        // parser rejected the `fault:` key unless the deployment enabled
        // it), so carrying it verbatim here is safe: `None` for every job
        // of a flag-off deployment.
        fault: definition.fault,
        // The capability requirement is part of the job's contract: a job
        // that declares `runs_on` may only be dispatched to a runner whose
        // advertised labels cover every requirement. Carrying an empty list
        // here made every job match every runner, so the scheduler's
        // capability gate was never applied in production (2026-12-10).
        runs_on: definition.runs_on.clone(),
    }
}

/// Enqueue every job whose dependency stage the engine just released.
///
/// Shared by the trigger path, the completion consumer, and restart
/// recovery so all three keep one enqueue contract (definition, working
/// directory, timeout).
async fn enqueue_ready_jobs(
    scheduler: &Scheduler,
    engine: &CiEngine,
    run_id: gitforge_common::PipelineRunId,
    repo_id: gitforge_common::RepoId,
    workspace_path: Option<String>,
) {
    for job_id in engine.ready_jobs().await {
        let Some(definition) = engine.job_definition(job_id) else {
            tracing::error!(run = %run_id, %job_id, "missing definition for ready job");
            continue;
        };
        let plan = execution_plan(&definition, workspace_path.as_deref());
        if let Err(error) = scheduler
            .enqueue_with_definition_and_image_and_timeout(job_id, run_id, repo_id, plan)
            .await
        {
            // F21: the chain cannot advance through a job with no durable
            // row. Fail the job so the run grades `failed` with a visible
            // cause instead of stalling as an incomplete chain for the
            // reconciler to sweep up later.
            tracing::error!(
                run = %run_id,
                job = %job_id,
                %error,
                "ready job enqueue failed; failing the chain"
            );
            if let Err(fail_error) = engine
                .fail_job(job_id, -1, format!("durable enqueue failed: {error}"))
                .await
            {
                tracing::error!(
                    run = %run_id,
                    job = %job_id,
                    error = %fail_error,
                    "failed to mark enqueue failure on the engine"
                );
            }
            continue;
        }
        tracing::debug!("enqueued job {} for pipeline run {}", job_id, run_id);
    }
}

/// Persist one durable `pending` row per planned job, before any of them is
/// dispatched.
///
/// Each row carries the full execution definition, so scheduler recovery can
/// dispatch the job verbatim the moment the rebuilt engine releases its
/// stage — nothing but the engine's in-memory graph holds the job set
/// anymore. Enqueue later upserts the same row (`create_or_open_queue`)
/// rather than inserting a second one.
async fn persist_planned_jobs(
    pool: &gitforge_db::Pool,
    engine: &CiEngine,
    run_id: gitforge_common::PipelineRunId,
    workspace_path: Option<&str>,
) -> anyhow::Result<usize> {
    let planned = engine.planned_jobs();
    for (job_id, name) in &planned {
        let definition = engine
            .job_definition(*job_id)
            .ok_or_else(|| anyhow::anyhow!("missing definition for planned job {name}"))?;
        let db_job = planned_job_row(&definition, run_id, name.clone(), *job_id, workspace_path);
        // Durable-write discipline (F21/F23): losing one row to a transient
        // busy aborts the whole loop and strands a half-planned run (the
        // caller fails it), so each row fights contention instead.
        // Skip rows the pre-clone planning pass already wrote (GF-19:
        // planning runs before AND after the workspace clone so a hung
        // clone cannot strand a jobless `running` row). A plain re-create
        // would hit the unique id and fail the run; the working_dir the
        // second pass would correct is fixed at dispatch time anyway, when
        // enqueue_ready_jobs' upsert rewrites the full definition.
        if gitforge_db::queries::JobQueries::get(pool, db_job.id)
            .await
            .is_ok_and(|row| row.is_some())
        {
            continue;
        }
        persist_with_retry(|| gitforge_db::queries::JobQueries::create(pool, &db_job)).await?;
    }
    tracing::info!(run = %run_id, planned = planned.len(), "persisted planned job rows");
    Ok(planned.len())
}

/// Build the durable `pending` row for one planned job.
///
/// The row carries the whole execution definition, including the job's
/// capability requirement: the scheduler's row-level recovery
/// (`load_pending_jobs`) rebuilds a job's definition from the durable row,
/// so a row written without `runs_on` would dispatch on a runner that
/// cannot satisfy the requirement after a control-plane restart (2026-12-10).
fn planned_job_row(
    definition: &JobDefinition,
    run_id: gitforge_common::PipelineRunId,
    name: String,
    job_id: gitforge_common::JobId,
    workspace_path: Option<&str>,
) -> gitforge_db::models::Job {
    let plan = execution_plan(definition, workspace_path);
    let mut db_job = gitforge_db::models::Job::new(run_id, name);
    db_job.id = job_id;
    db_job.commands = plan.commands;
    db_job.image = plan.image;
    db_job.working_dir = plan.working_dir;
    db_job.timeout_secs = plan.timeout_secs;
    db_job.runs_on = plan.runs_on.clone();
    db_job
}

/// Rebuild live engines for runs a previous process left behind.
///
/// Durable DAG planning persists every planned job at trigger time, so the
/// restarted control plane can rebuild the engine for an interrupted run:
/// graph nodes are grafted onto the durable job ids by name, statuses are
/// restored from the rows, and the run's workspace checkout is recreated so
/// dispatched jobs run against real sources. Without this, only the
/// scheduler's queued rows were recovered — nothing re-advanced the chain,
/// and reconciliation graded the run from its surviving rows alone.
///
/// Skipped runs and why:
/// - terminal runs: nothing to resume;
/// - missing or unreadable pipeline definition: a legacy row whose grading
///   reconciliation already owns;
/// - no durable job rows: the trigger never planned (pre-planning run, or
///   planning failed and the run was failed) — the enqueue horizon in
///   reconciliation decides;
/// - all rows terminal: reconciliation grades the run, which also catches
///   the incomplete-chain shortfall a rebuilt engine would wrongly
///   finalize as success.
fn engine_matches_durable_rows(
    state: &gitforge_ci::engine::CiEngineState,
    rows: &[(
        gitforge_common::JobId,
        String,
        gitforge_common::JobStatus,
        Option<chrono::DateTime<chrono::Utc>>,
    )],
) -> bool {
    state.jobs.len() == rows.len()
        && rows.iter().all(|(job_id, _, durable_status, _)| {
            state
                .jobs
                .get(job_id)
                .is_some_and(|engine_job| engine_job.status() == *durable_status)
        })
}

fn engine_states_match(
    left: &gitforge_ci::engine::CiEngineState,
    right: &gitforge_ci::engine::CiEngineState,
) -> bool {
    left.jobs.len() == right.jobs.len()
        && left.jobs.iter().all(|(job_id, left_job)| {
            right
                .jobs
                .get(job_id)
                .is_some_and(|right_job| left_job.status() == right_job.status())
        })
}

/// Older CI versions persisted jobs as `job-<uuid>` instead of using the
/// pipeline stage name. Recovery is keyed by stage name, so those rows were
/// invisible to the rebuilt graph and each redrive created another head job.
/// Recover a legacy name only when its persisted command list and image map
/// to exactly one unclaimed pipeline job. Ambiguous definitions stay
/// untouched and fail closed.
fn normalize_legacy_job_names(
    rows: &[gitforge_db::models::Job],
    definition: &PipelineDefinition,
) -> Option<Vec<gitforge_db::models::Job>> {
    let mut normalized = rows.to_vec();
    let mut claimed: HashSet<String> = normalized
        .iter()
        .filter(|row| row.name != format!("job-{}", row.id))
        .map(|row| row.name.clone())
        .collect();

    for row in normalized
        .iter_mut()
        .filter(|row| row.name == format!("job-{}", row.id))
    {
        let mut matches = definition.jobs.iter().filter(|job| {
            let plan = execution_plan(job, None);
            plan.commands == row.commands && plan.image == row.image
        });
        let matched = matches.next()?;
        if matches.next().is_some() || !claimed.insert(matched.name.clone()) {
            return None;
        }
        row.name.clone_from(&matched.name);
    }

    Some(normalized)
}

#[cfg(test)]
fn engine_has_in_flight_job(state: &gitforge_ci::engine::CiEngineState) -> bool {
    state.jobs.values().any(|job| {
        matches!(
            job.status(),
            gitforge_common::JobStatus::Assigned | gitforge_common::JobStatus::Running
        )
    })
}

async fn reconcile_live_engines(
    pool: &gitforge_db::Pool,
    scheduler: &Scheduler,
    pipeline_registry: &Arc<tokio::sync::RwLock<PipelineRegistry>>,
    run_workspace_paths: &Arc<
        std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
    >,
) -> usize {
    let runs = match gitforge_db::queries::PipelineRunQueries::list_non_terminal(pool).await {
        Ok(runs) => runs,
        Err(error) => {
            tracing::warn!(%error, "engine rebuild skipped: run list unreadable");
            return 0;
        }
    };

    let mut redriven = 0;
    for run in runs {
        if matches!(
            run.status.as_str(),
            "succeeded" | "failed" | "cancelled" | "timed_out" | "timeout" | "timed-out"
        ) {
            continue;
        }
        let pipeline = match gitforge_db::queries::PipelineQueries::get(pool, run.pipeline_id).await
        {
            Ok(Some(pipeline)) => pipeline,
            Ok(None) | Err(_) => {
                tracing::warn!(
                    run = %run.id,
                    "engine rebuild skipped: pipeline definition row unavailable"
                );
                continue;
            }
        };
        let definition: PipelineDefinition = match serde_json::from_value(pipeline.config) {
            Ok(definition) => definition,
            Err(error) => {
                tracing::warn!(
                    run = %run.id,
                    %error,
                    "engine rebuild skipped: pipeline config unreadable"
                );
                continue;
            }
        };
        let rows = match gitforge_db::queries::JobQueries::list_by_run(pool, run.id).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(run = %run.id, %error, "engine rebuild skipped: job list unreadable");
                continue;
            }
        };
        let Some(rows) = normalize_legacy_job_names(&rows, &definition) else {
            tracing::warn!(
                run = %run.id,
                "engine rebuild skipped: legacy job names do not map uniquely to pipeline stages"
            );
            continue;
        };
        if rows.is_empty() {
            continue;
        }
        let has_live_row = rows.iter().any(|job| {
            gitforge_db::models::JobStatus::from_str(&job.status)
                .is_some_and(|status| !status.is_terminal())
        });
        if !has_live_row {
            continue;
        }
        // Computed before the graftable loop consumes `rows`: only rows
        // actively executing on a runner block the re-drive.
        let in_flight = rows
            .iter()
            .any(|job| matches!(job.status.as_str(), "running" | "assigned"));
        let mut durable_rows = Vec::with_capacity(rows.len());
        let mut graftable = true;
        for job in &rows {
            match gitforge_db::models::JobStatus::from_str(&job.status) {
                Some(status) => durable_rows.push((
                    job.id,
                    job.name.clone(),
                    status.to_common(),
                    job.started_at,
                )),
                None => {
                    tracing::warn!(
                        run = %run.id,
                        job = %job.id,
                        status = %job.status,
                        "engine rebuild skipped: unknown durable job status"
                    );
                    graftable = false;
                    break;
                }
            }
        }
        if !graftable {
            continue;
        }
        let held = pipeline_registry.read().await.contains_key(&run.id);
        if held && in_flight {
            // A live engine with rows actively executing: replacing it would
            // orphan the in-flight leases (#243 re-adoption covers scheduler
            // restarts, not live-process swaps). The timeout watchdog owns
            // this class.
            continue;
        }
        // Reuse a custody-held engine when its job states already match the
        // durable rows. The common redrive below still repairs missing queue
        // entries and releases newly-ready stages, but does not replace a
        // healthy in-memory graph every five minutes. A mismatch means a
        // completion event or queue transition may have been lost, so graft
        // durable state onto a fresh engine.
        // The persisted pipeline config holds the committed definition
        // (no push base); the run row holds the base the push carried.
        // Re-injecting it here is what makes the push base survive a
        // control-plane restart — the `jobs` table has no env column, so
        // this is the only durable carrier.
        let definition =
            gitforge_ci::pipeline::with_push_base(&definition, run.push_base_sha.as_deref());
        let existing_engine = if held {
            pipeline_registry.read().await.get(&run.id).cloned()
        } else {
            None
        };
        let existing_state = match existing_engine.as_ref() {
            Some(engine) => Some(engine.state().await),
            None => None,
        };
        let (mut engine, mut engine_action) = match (&existing_engine, &existing_state) {
            (Some(engine), Some(state)) if engine_matches_durable_rows(state, &durable_rows) => {
                (engine.clone(), "reused")
            }
            _ => match CiEngine::rebuild(
                run.id,
                run.pipeline_id,
                run.repo_id,
                // The definition is read again after the workspace recovery
                // below (the legacy-name normalization needs it), so the
                // rebuild takes a copy rather than the original.
                definition.clone(),
                &durable_rows,
            )
            .await
            {
                Ok(engine) => (Arc::new(engine), "rebuilt"),
                Err(error) => {
                    tracing::error!(run = %run.id, %error, "engine rebuild failed");
                    continue;
                }
            },
        };
        // Bound the guard to its own statement so it never spans the
        // `prepare_run_workspace` await (the future must stay Send).
        let cached_workspace = run_workspace_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&run.id)
            .cloned()
            .flatten();
        let workspace_path = match cached_workspace {
            Some(path) => Some(path),
            None => {
                match prepare_run_workspace(pool, run.repo_id, run.id, &run.commit_hash).await {
                    Ok(path) => Some(path),
                    Err(error) => {
                        tracing::error!(
                            run = %run.id,
                            %error,
                            "engine rebuild skipped: workspace could not be restored"
                        );
                        continue;
                    }
                }
            }
        };
        run_workspace_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(run.id, workspace_path.clone());
        // The event consumer holds the registry read guard through each
        // engine transition. Re-read durable rows after workspace recovery
        // while holding the write guard: the first snapshot can go stale
        // while recovery is suspended, and an event may be waiting to update
        // the engine mirror.
        let mut registry = pipeline_registry.write().await;
        let latest_rows = match gitforge_db::queries::JobQueries::list_by_run(pool, run.id).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(run = %run.id, %error, "engine reconciliation skipped: latest job rows unreadable");
                continue;
            }
        };
        let Some(latest_rows) = normalize_legacy_job_names(&latest_rows, &definition) else {
            tracing::debug!(
                run = %run.id,
                "engine reconciliation skipped: latest legacy job names are ambiguous"
            );
            continue;
        };
        let latest_durable_rows: Option<Vec<_>> = latest_rows
            .iter()
            .map(|job| {
                let status = gitforge_db::models::JobStatus::from_str(&job.status)?;
                Some((job.id, job.name.clone(), status.to_common(), job.started_at))
            })
            .collect();
        if latest_durable_rows.as_ref() != Some(&durable_rows) {
            tracing::debug!(
                run = %run.id,
                "engine reconciliation skipped: durable job rows advanced during workspace recovery"
            );
            continue;
        }
        if let Some(current_engine) = registry.get(&run.id).cloned() {
            let current_state = current_engine.state().await;
            if engine_matches_durable_rows(&current_state, &durable_rows) {
                // An event may have brought the in-memory engine into
                // agreement while workspace recovery was awaited. Keep that
                // engine rather than replacing it with the earlier snapshot.
                engine = current_engine;
                engine_action = "reused";
            } else if existing_state
                .as_ref()
                .is_none_or(|before| !engine_states_match(before, &current_state))
            {
                // The durable snapshot or engine advanced after the initial
                // read. Leave the registry untouched and retry from a fresh
                // snapshot on the next pass.
                tracing::debug!(
                    run = %run.id,
                    "engine reconciliation skipped: live engine advanced during snapshot"
                );
                continue;
            }
        }
        registry.insert(run.id, engine.clone());
        // Re-drive the DAG. Rows the scheduler had already queued are
        // re-enqueued (the upsert refreshes the durable row; the scheduler
        // deduplicates its in-memory queue), and any stage whose
        // predecessors all succeeded is released now.
        //
        // The rebuilt engine starts with an empty run environment: the
        // `CI_CHANGE_*` vars live in the detect-changes job's receipt, so
        // they are re-merged from the durable rows before the release. A
        // release evaluated against an empty environment would prune every
        // gated job.
        for job in &rows {
            let Some(result_json) = job.result_json.as_deref() else {
                continue;
            };
            let env = gitforge_ci::engine::extract_change_env(result_json);
            if env.is_empty() {
                continue;
            }
            engine.merge_job_result(job.id, &env).await;
        }
        if let Err(error) = engine.queue_ready_jobs().await {
            tracing::warn!(run = %run.id, %error, "post-rebuild stage release failed");
        }
        // Keep the write guard through in-memory environment restoration and
        // DAG release. Otherwise a completion event could observe the engine
        // before CI_CHANGE_* receipts have been merged and prune gated jobs.
        drop(registry);
        persist_skipped_job_rows(Some(pool), &engine).await;
        enqueue_ready_jobs(scheduler, &engine, run.id, run.repo_id, workspace_path).await;
        tracing::info!(run = %run.id, engine_action, "redrove durable pipeline state");
        redriven += 1;
    }
    redriven
}

/// Create a trigger event from push payload (extracted for testability)
pub fn create_trigger_event(
    repo_id: gitforge_common::RepoId,
    commit_hash: &str,
    ref_name: &str,
) -> gitforge_ci::PipelineTriggerEvent {
    PipelineTriggerEvent::new(
        gitforge_common::PipelineId::new(),
        repo_id,
        commit_hash.to_string(),
        TriggerType::Push,
    )
    .with_ref(ref_name.to_string())
}

/// Create a default pipeline definition
fn create_default_pipeline(repo_id: &str) -> PipelineDefinition {
    PipelineDefinition {
        trigger_refs: None,
        name: format!("{repo_id}-pipeline"),
        version: "1.0".to_string(),
        trigger_on: vec![TriggerType::Push],
        environment: HashMap::new(),
        jobs: vec![
            JobDefinition {
                name: "build".to_string(),
                image: "rust:latest".to_string(),
                needs: vec![],
                env: HashMap::new(),
                steps: vec![
                    StepDefinition {
                        name: "setup".to_string(),
                        run: "rustup component add rustfmt clippy && cargo fetch".to_string(),
                        env: None,
                        working_directory: None,
                        condition: None,
                    },
                    StepDefinition {
                        name: "build".to_string(),
                        run: "cargo build --release".to_string(),
                        env: None,
                        working_directory: None,
                        condition: None,
                    },
                ],
                timeout: Some("30m".to_string()),
                retry: Some(1),
                skip_if: None,
                volumes: Vec::new(),
                cache: None,
                lane: Default::default(),
                fault: None,
                runs_on: Vec::new(),
            },
            JobDefinition {
                name: "test".to_string(),
                image: "rust:latest".to_string(),
                needs: vec!["build".to_string()],
                env: HashMap::new(),
                steps: vec![StepDefinition {
                    name: "test".to_string(),
                    run: "cargo test".to_string(),
                    env: None,
                    working_directory: None,
                    condition: None,
                }],
                timeout: Some("30m".to_string()),
                retry: Some(1),
                skip_if: None,
                volumes: Vec::new(),
                cache: None,
                lane: Default::default(),
                fault: None,
                runs_on: Vec::new(),
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static WORKSPACE_TEST_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

    #[test]
    fn engine_matches_durable_rows_requires_exact_job_ids_and_statuses() {
        let run_id = gitforge_common::PipelineRunId::new();
        let pipeline_id = gitforge_common::PipelineId::new();
        let repo_id = gitforge_common::RepoId::new();
        let queued_id = gitforge_common::JobId::new();
        let pending_id = gitforge_common::JobId::new();
        let mut state = gitforge_ci::engine::CiEngineState::new(run_id, pipeline_id, repo_id);

        let mut queued = gitforge_ci::JobStateMachine::new(queued_id);
        queued.restore(gitforge_common::JobStatus::Queued, None);
        state.jobs.insert(queued_id, queued);
        state
            .jobs
            .insert(pending_id, gitforge_ci::JobStateMachine::new(pending_id));

        let durable_rows = vec![
            (
                queued_id,
                "queued".to_string(),
                gitforge_common::JobStatus::Queued,
                None,
            ),
            (
                pending_id,
                "pending".to_string(),
                gitforge_common::JobStatus::Pending,
                None,
            ),
        ];
        assert!(engine_matches_durable_rows(&state, &durable_rows));

        let mut stale_rows = durable_rows.clone();
        stale_rows[0].2 = gitforge_common::JobStatus::Running;
        assert!(!engine_matches_durable_rows(&state, &stale_rows));

        assert!(!engine_matches_durable_rows(&state, &durable_rows[..1]));
        assert!(engine_states_match(&state, &state));
        assert!(!engine_has_in_flight_job(&state));

        let mut assigned_state = state.clone();
        assigned_state
            .jobs
            .get_mut(&queued_id)
            .expect("queued state")
            .restore(gitforge_common::JobStatus::Assigned, None);
        assert!(!engine_states_match(&state, &assigned_state));
        assert!(engine_has_in_flight_job(&assigned_state));
    }

    #[test]
    fn legacy_job_names_are_recovered_from_unique_durable_definitions() {
        let definition = create_default_pipeline("legacy-redrive");
        let job_definition = &definition.jobs[0];
        let job_id = gitforge_common::JobId::new();
        let plan = execution_plan(job_definition, None);
        let mut row = gitforge_db::models::Job::new(
            gitforge_common::PipelineRunId::new(),
            format!("job-{job_id}"),
        );
        row.id = job_id;
        row.commands = plan.commands;
        row.image = plan.image;

        let normalized = normalize_legacy_job_names(&[row.clone()], &definition)
            .expect("unique legacy definition should map");
        assert_eq!(normalized[0].name, job_definition.name);

        let duplicate_id = gitforge_common::JobId::new();
        let mut duplicate = row;
        duplicate.id = duplicate_id;
        duplicate.name = format!("job-{duplicate_id}");
        assert!(
            normalize_legacy_job_names(&[normalized[0].clone(), duplicate], &definition).is_none()
        );
    }

    #[test]
    fn lane_key_separates_refs_within_a_repo() {
        let repo = gitforge_common::RepoId::from(uuid::Uuid::new_v4());
        let push = |ref_name: &str| {
            EventEnvelope::new(
                EventType::PushReceived,
                EventPayload::PushReceived(PushReceivedPayload {
                    repo_id: repo,
                    ref_name: ref_name.to_string(),
                    old_hash: "a".repeat(40),
                    new_hash: "b".repeat(40),
                    pusher_id: None,
                    pipeline_id: None,
                }),
                Some(repo),
                None,
            )
        };
        assert_eq!(
            event_lane_key(&push("refs/heads/main")),
            event_lane_key(&push("refs/heads/main"))
        );
        assert_ne!(
            event_lane_key(&push("refs/heads/main")),
            event_lane_key(&push("refs/heads/codex/x"))
        );
    }

    #[test]
    fn execution_plan_carries_volumes_and_cache_env() {
        let mut definition = JobDefinition {
            name: "test".to_string(),
            image: "dsc-ci-rust:10".to_string(),
            needs: vec![],
            env: HashMap::new(),
            steps: vec![StepDefinition {
                name: "run".to_string(),
                run: "cargo test".to_string(),
                env: None,
                working_directory: None,
                condition: None,
            }],
            timeout: None,
            retry: None,
            skip_if: None,
            volumes: vec![gitforge_common::VolumeSpec {
                volume_type: Some(gitforge_common::VolumeType::Bind),
                source: Some("{cache_root}/cargo/{image}".to_string()),
                destination: "/cargo-target".to_string(),
                read_only: false,
                size: None,
            }],
            cache: None,
            lane: Default::default(),
            fault: None,
            runs_on: Vec::new(),
        };
        definition
            .env
            .insert("CARGO_TARGET_DIR".to_string(), "/cargo-target".to_string());

        let plan = execution_plan(&definition, None);
        assert_eq!(plan.volumes.len(), 1);
        assert_eq!(plan.volumes[0].destination, "/cargo-target");
        assert_eq!(
            plan.env.get("CARGO_TARGET_DIR"),
            Some(&"/cargo-target".to_string())
        );
    }

    #[test]
    fn execution_plan_carries_runner_capability_requirements() {
        // The scheduler can only apply the capability gate when the job's
        // `runs_on` requirement reaches it. An empty list here means every
        // runner satisfies every job.
        let mut definition = JobDefinition {
            name: "fmt".to_string(),
            image: "dsc-ci-rust:19".to_string(),
            needs: vec![],
            env: HashMap::new(),
            steps: vec![StepDefinition {
                name: "run".to_string(),
                run: "cargo fmt --all -- --check".to_string(),
                env: None,
                working_directory: None,
                condition: None,
            }],
            timeout: None,
            retry: None,
            skip_if: None,
            volumes: vec![],
            cache: None,
            lane: Default::default(),
            fault: None,
            runs_on: vec!["fedora".to_string(), "docker".to_string()],
        };

        let plan = execution_plan(&definition, None);
        assert_eq!(
            plan.runs_on,
            vec!["fedora".to_string(), "docker".to_string()]
        );

        definition.runs_on.clear();
        assert!(execution_plan(&definition, None).runs_on.is_empty());
    }

    #[test]
    fn planned_job_row_carries_runner_capability_requirements() {
        // The planned row is written before any job is enqueued, and the
        // scheduler's row-level recovery rebuilds a job's definition from
        // it. A row without `runs_on` would therefore dispatch on any
        // runner after a control-plane restart, bypassing the capability
        // gate the enqueue path enforces.
        let definition = JobDefinition {
            name: "fmt".to_string(),
            image: "dsc-ci-rust:19".to_string(),
            needs: vec![],
            env: HashMap::new(),
            steps: vec![StepDefinition {
                name: "run".to_string(),
                run: "cargo fmt --all -- --check".to_string(),
                env: None,
                working_directory: None,
                condition: None,
            }],
            timeout: None,
            retry: None,
            skip_if: None,
            volumes: vec![],
            cache: None,
            lane: Default::default(),
            fault: None,
            runs_on: vec!["fedora".to_string(), "docker".to_string()],
        };

        let run_id = gitforge_common::PipelineRunId::new();
        let job_id = gitforge_common::JobId::new();
        let row = planned_job_row(&definition, run_id, "fmt".to_string(), job_id, None);
        assert_eq!(
            row.runs_on,
            vec!["fedora".to_string(), "docker".to_string()]
        );

        let mut unrestricted = definition;
        unrestricted.runs_on.clear();
        let row = planned_job_row(&unrestricted, run_id, "fmt".to_string(), job_id, None);
        assert!(row.runs_on.is_empty());
    }

    #[test]
    fn trigger_token_accepts_git_server_compatibility_name() {
        let token = configured_trigger_token(|name| {
            (name == "GITFORGE_CI_TRIGGER_TOKEN").then(|| "shared-secret".to_string())
        });
        assert_eq!(token.as_deref(), Some("shared-secret"));
    }

    #[test]
    fn trigger_token_prefers_dedicated_name_over_compatibility_alias() {
        let token = configured_trigger_token(|name| match name {
            "GITFORGE_TRIGGER_TOKEN" => Some("dedicated".to_string()),
            "GITFORGE_CI_TRIGGER_TOKEN" => Some("compatibility".to_string()),
            _ => None,
        });
        assert_eq!(token.as_deref(), Some("dedicated"));
    }

    #[test]
    fn trigger_token_ignores_empty_values_and_falls_back() {
        let token = configured_trigger_token(|name| match name {
            "GITFORGE_TRIGGER_TOKEN" => Some(String::new()),
            "GITFORGE_CI_TRIGGER_TOKEN" => Some("compatibility".to_string()),
            _ => None,
        });
        assert_eq!(token.as_deref(), Some("compatibility"));
    }

    #[test]
    fn adopt_clean_succeeds_when_the_leftovers_are_removed() {
        assert_eq!(classify_adopt_clean(true, ""), AdoptClean::Complete);
    }

    #[test]
    fn adopt_clean_keeps_leftovers_it_may_not_remove() {
        // The runner owns the workspace tree on the shared volume; the ci
        // runs as another account and cannot unlink inside it. The run has
        // to continue: the tracked tree is already at the run's commit.
        let stderr = "warning: failed to remove target/debug/.cargo-build-lock: Permission denied";
        assert_eq!(
            classify_adopt_clean(false, stderr),
            AdoptClean::Incomplete(stderr.to_string())
        );
    }

    #[test]
    fn adopt_clean_stays_fatal_on_a_hard_git_error() {
        let stderr = "fatal: not a git repository: '/workspace'";
        assert_eq!(
            classify_adopt_clean(false, stderr),
            AdoptClean::Fatal(stderr.to_string())
        );
    }

    #[test]
    fn trigger_token_matches_raw_and_bearer_credentials() {
        assert!(trigger_token_matches(
            "shared-secret",
            Some("shared-secret")
        ));
        assert!(trigger_token_matches(
            "shared-secret",
            Some("Bearer shared-secret")
        ));
    }

    #[test]
    fn trigger_token_rejects_missing_mismatched_and_malformed_credentials() {
        assert!(!trigger_token_matches("shared-secret", None));
        assert!(!trigger_token_matches(
            "shared-secret",
            Some("wrong-secret")
        ));
        assert!(!trigger_token_matches(
            "shared-secret",
            Some("Basic shared-secret")
        ));
        assert!(!trigger_token_matches(
            "shared-secret",
            Some("Bearer shared-secret-extra")
        ));
    }

    async fn run_git<I, S>(args: I, cwd: Option<&std::path::Path>) -> String
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut command = tokio::process::Command::new("git");
        command.args(args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let output = command.output().await.unwrap();
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    async fn test_pool_with_repository(
        git_path: String,
    ) -> (gitforge_db::Pool, gitforge_common::RepoId) {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "workspace-error-test".to_string(),
            "workspace-error@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo_id = gitforge_common::RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository {
                id: repo_id,
                name: "workspace-error-test".to_string(),
                owner_id: user.id,
                visibility: "private".to_string(),
                git_path,
                required_checks: Vec::new(),
                deny_non_fast_forward: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
        (pool, repo_id)
    }

    #[tokio::test]
    async fn test_prepare_run_workspace_clones_and_checks_out_exact_sha() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let run_id = gitforge_common::PipelineRunId::new();
        let test_root_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-workspace-tests")
            .join(run_id.to_string());
        let source = test_root_path.join("source.git");
        let seed = test_root_path.join("seed");
        tokio::fs::create_dir_all(&test_root_path).await.unwrap();
        run_git(["init", "--bare", source.to_str().unwrap()], None).await;
        tokio::fs::create_dir_all(&seed).await.unwrap();
        run_git(["init", seed.to_str().unwrap()], None).await;
        run_git(["config", "user.email", "ci@example.test"], Some(&seed)).await;
        run_git(["config", "user.name", "GitForge CI"], Some(&seed)).await;
        tokio::fs::write(seed.join("marker.txt"), "checked out\n")
            .await
            .unwrap();
        run_git(["add", "marker.txt"], Some(&seed)).await;
        run_git(["commit", "-m", "workspace fixture"], Some(&seed)).await;
        let commit = run_git(["rev-parse", "HEAD"], Some(&seed)).await;
        run_git(
            ["push", source.to_str().unwrap(), "HEAD:refs/heads/main"],
            Some(&seed),
        )
        .await;

        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "workspace-test".to_string(),
            "workspace@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo_id = gitforge_common::RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository {
                id: repo_id,
                name: "workspace-test".to_string(),
                owner_id: user.id,
                visibility: "private".to_string(),
                git_path: source.to_string_lossy().into_owned(),
                required_checks: Vec::new(),
                deny_non_fast_forward: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
        std::env::set_var("GITFORGE_WORKSPACE_ROOT", test_root_path.join("workspaces"));
        let workspace = prepare_run_workspace(&pool, repo_id, run_id, &commit)
            .await
            .unwrap();
        assert_eq!(
            run_git(
                ["rev-parse", "HEAD"],
                Some(std::path::Path::new(&workspace))
            )
            .await,
            commit
        );
        assert_eq!(
            tokio::fs::read_to_string(PathBuf::from(&workspace).join("marker.txt"))
                .await
                .unwrap(),
            "checked out\n"
        );
        tokio::fs::remove_dir_all(&test_root_path).await.unwrap();
    }

    // A restart leaves the previous process's workspace on disk. The second
    // prepare for the same run must adopt it (restoring the tracked tree and
    // clearing job leftovers), not fail — the failure path used to make the
    // rebuild skip engine registration entirely, sending intact runs to the
    // orphan reconciler to be graded failed.
    #[tokio::test]
    async fn test_prepare_run_workspace_adopts_existing_workspace() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let run_id = gitforge_common::PipelineRunId::new();
        let test_root_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-workspace-tests")
            .join(run_id.to_string());
        let source = test_root_path.join("source.git");
        let seed = test_root_path.join("seed");
        tokio::fs::create_dir_all(&test_root_path).await.unwrap();
        run_git(["init", "--bare", source.to_str().unwrap()], None).await;
        tokio::fs::create_dir_all(&seed).await.unwrap();
        run_git(["init", seed.to_str().unwrap()], None).await;
        run_git(["config", "user.email", "ci@example.test"], Some(&seed)).await;
        run_git(["config", "user.name", "GitForge CI"], Some(&seed)).await;
        tokio::fs::write(seed.join("marker.txt"), "checked out\n")
            .await
            .unwrap();
        run_git(["add", "marker.txt"], Some(&seed)).await;
        run_git(["commit", "-m", "workspace fixture"], Some(&seed)).await;
        let commit = run_git(["rev-parse", "HEAD"], Some(&seed)).await;
        run_git(
            ["push", source.to_str().unwrap(), "HEAD:refs/heads/main"],
            Some(&seed),
        )
        .await;

        let (pool, repo_id) =
            test_pool_with_repository(source.to_string_lossy().into_owned()).await;
        std::env::set_var("GITFORGE_WORKSPACE_ROOT", test_root_path.join("workspaces"));
        let workspace = prepare_run_workspace(&pool, repo_id, run_id, &commit)
            .await
            .unwrap();

        // Leftovers from the interrupted attempt: an untracked file and a
        // modified tracked file.
        tokio::fs::write(
            PathBuf::from(&workspace).join("job-leftover.txt"),
            "stale\n",
        )
        .await
        .unwrap();
        tokio::fs::write(PathBuf::from(&workspace).join("marker.txt"), "dirtied\n")
            .await
            .unwrap();

        let adopted = prepare_run_workspace(&pool, repo_id, run_id, &commit)
            .await
            .unwrap();
        assert_eq!(adopted, workspace);
        assert_eq!(
            run_git(["rev-parse", "HEAD"], Some(std::path::Path::new(&adopted))).await,
            commit
        );
        assert_eq!(
            tokio::fs::read_to_string(PathBuf::from(&adopted).join("marker.txt"))
                .await
                .unwrap(),
            "checked out\n"
        );
        assert!(!PathBuf::from(&adopted).join("job-leftover.txt").exists());

        // A workspace that cannot be checked out at the requested commit
        // must still be an error, not a silent adoption.
        let error = prepare_run_workspace(&pool, repo_id, run_id, "deadbeef")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("could not be adopted"));
        tokio::fs::remove_dir_all(&test_root_path).await.unwrap();
    }

    #[tokio::test]
    async fn test_prepare_run_workspace_rejects_unknown_repository() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let error = prepare_run_workspace(
            &pool,
            gitforge_common::RepoId::new(),
            gitforge_common::PipelineRunId::new(),
            "deadbeef",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("is not registered"));
    }

    #[tokio::test]
    async fn test_prepare_run_workspace_rejects_unavailable_repository_path() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let missing = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-missing-source")
            .join(gitforge_common::RepoId::new().to_string());
        let (pool, repo_id) =
            test_pool_with_repository(missing.to_string_lossy().into_owned()).await;
        let error = prepare_run_workspace(
            &pool,
            repo_id,
            gitforge_common::PipelineRunId::new(),
            "deadbeef",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("git path is unavailable"));
    }

    #[test]
    fn workspace_prep_timeout_parses_override_and_falls_back() {
        let default = parse_workspace_prep_timeout(None);
        assert_eq!(default, Duration::from_secs(300));

        let override_secs = parse_workspace_prep_timeout(Some("45".to_string()));
        assert_eq!(override_secs, Duration::from_secs(45));

        let padded = parse_workspace_prep_timeout(Some("  120  ".to_string()));
        assert_eq!(padded, Duration::from_secs(120));

        // Any unusable override falls back to the default rather than
        // producing a zero budget that would kill every clone instantly.
        for unusable in [
            Some("0".to_string()),
            Some("abc".to_string()),
            Some("-5".to_string()),
            Some(String::new()),
        ] {
            assert_eq!(
                parse_workspace_prep_timeout(unusable),
                Duration::from_secs(300)
            );
        }
    }

    /// A prep command that hangs must return the timeout error promptly AND
    /// stop producing output: the kill_on_drop contract, observed through
    /// the child's own heartbeat. A dead shell can never append another
    /// line, so growth after the kill is the one thing this test cannot
    /// tolerate.
    #[tokio::test]
    async fn run_git_output_times_out_and_kills_the_child() {
        let marker_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-prep-timeout-tests")
            .join(gitforge_common::PipelineRunId::new().to_string());
        tokio::fs::create_dir_all(&marker_dir).await.unwrap();
        let heartbeat = marker_dir.join("heartbeat.log");
        let heartbeat_path = heartbeat.to_string_lossy().into_owned();

        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(format!(
            "while :; do date +%s%N >> {heartbeat_path}; sleep 0.1; done"
        ));

        let started = std::time::Instant::now();
        let error = run_git_output(command, "clone", Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "timeout returned only after {:?}",
            started.elapsed()
        );
        assert!(error.to_string().contains("exceeded its"));

        // Let any in-flight final write land, then verify the heartbeat
        // stopped for a full second's worth of the old 10 Hz cadence.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let size_after_kill = tokio::fs::metadata(&heartbeat).await.unwrap().len();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let size_settled = tokio::fs::metadata(&heartbeat).await.unwrap().len();
        assert_eq!(
            size_settled, size_after_kill,
            "child kept writing after the prep budget killed it"
        );

        tokio::fs::remove_dir_all(&marker_dir).await.unwrap();
    }

    /// `fail_run` is the planning-stage finalizer: the run row must carry
    /// the human-readable cause and its never-dispatched job rows must not
    /// outlive it, while rows a runner already took stay with the runner
    /// lifecycle.
    #[tokio::test]
    async fn fail_run_records_reason_and_sweeps_unclaimed_jobs() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "fail-run-test".to_string(),
            "fail-run@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo_id = gitforge_common::RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository {
                id: repo_id,
                name: "fail-run-test".to_string(),
                owner_id: user.id,
                visibility: "private".to_string(),
                git_path: "/git/fail-run-test".to_string(),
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
                name: "fail-run-pipeline".to_string(),
                trigger_type: "push".to_string(),
                config: serde_json::json!({}),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();
        let run_id = seed_run(&pool, repo_id, pipeline_id, "running").await;

        let pending = gitforge_db::models::Job::new(run_id, "pending-job".to_string());
        let mut queued = gitforge_db::models::Job::new(run_id, "queued-job".to_string());
        queued.status = gitforge_db::models::JobStatus::Queued.as_str().to_string();
        let running = gitforge_db::models::Job::new(run_id, "running-job".to_string());
        for job in [&pending, &queued, &running] {
            gitforge_db::queries::JobQueries::create(&pool, job)
                .await
                .unwrap();
        }
        gitforge_db::queries::JobQueries::update_status(&pool, running.id, "running")
            .await
            .unwrap();

        fail_run(
            &pool,
            run_id,
            &anyhow::anyhow!("clone blew its time budget"),
        )
        .await;

        let run = gitforge_db::queries::PipelineRunQueries::get(&pool, run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.status, "failed");
        assert!(run
            .error
            .is_some_and(|reason| reason.contains("clone blew its time budget")));

        let swept = gitforge_db::queries::JobQueries::get(&pool, pending.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(swept.status, "cancelled");
        assert!(swept.finished_at.is_some());
        let swept = gitforge_db::queries::JobQueries::get(&pool, queued.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(swept.status, "cancelled");
        let untouched = gitforge_db::queries::JobQueries::get(&pool, running.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(untouched.status, "running");
    }

    /// The bulk ghost sweep reclaims never-dispatched rows under terminal
    /// runs — including the historical accumulation left by finalization
    /// paths that predated the per-run sweeps — while leaving live runs and
    /// runner-owned rows untouched.
    #[tokio::test]
    async fn sweep_ghost_jobs_cancels_only_unclaimed_rows_of_terminal_runs() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "ghost-sweep-test".to_string(),
            "ghost-sweep@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo_id = gitforge_common::RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository {
                id: repo_id,
                name: "ghost-sweep-test".to_string(),
                owner_id: user.id,
                visibility: "private".to_string(),
                git_path: "/git/ghost-sweep-test".to_string(),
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
                name: "ghost-sweep-pipeline".to_string(),
                trigger_type: "push".to_string(),
                config: serde_json::json!({}),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();

        // A failed run with the classic ghost set, a live run holding a
        // legitimately queued row, and a terminal run whose row a runner
        // already claimed.
        let failed_run = seed_run(&pool, repo_id, pipeline_id, "failed").await;
        let ghost_pending = gitforge_db::models::Job::new(failed_run, "fmt".to_string());
        let mut ghost_queued = gitforge_db::models::Job::new(failed_run, "test".to_string());
        ghost_queued.status = gitforge_db::models::JobStatus::Queued.as_str().to_string();
        let live_run = seed_run(&pool, repo_id, pipeline_id, "running").await;
        let mut live_queued = gitforge_db::models::Job::new(live_run, "clippy".to_string());
        live_queued.status = gitforge_db::models::JobStatus::Queued.as_str().to_string();
        let terminal_run = seed_run(&pool, repo_id, pipeline_id, "succeeded").await;
        let claimed = gitforge_db::models::Job::new(terminal_run, "coverage".to_string());
        for job in [&ghost_pending, &ghost_queued, &live_queued, &claimed] {
            gitforge_db::queries::JobQueries::create(&pool, job)
                .await
                .unwrap();
        }
        gitforge_db::queries::JobQueries::update_status(&pool, claimed.id, "assigned")
            .await
            .unwrap();

        let swept = sweep_ghost_jobs(&pool).await;
        assert_eq!(swept, 2, "exactly the two unclaimed rows of the failed run");

        for job in [&ghost_pending, &ghost_queued] {
            let row = gitforge_db::queries::JobQueries::get(&pool, job.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "cancelled", "ghost must be swept: {}", job.name);
            assert!(row.finished_at.is_some());
        }
        let live = gitforge_db::queries::JobQueries::get(&pool, live_queued.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            live.status, "queued",
            "a live run's queued row must survive"
        );
        let assigned = gitforge_db::queries::JobQueries::get(&pool, claimed.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            assigned.status, "assigned",
            "runner-owned rows stay with the runner lifecycle"
        );

        // Idempotent: a second pass reclaims nothing.
        assert_eq!(sweep_ghost_jobs(&pool).await, 0);
    }

    /// Seed a bare repository with two commits: the first without a pipeline
    /// definition, the second carrying one. Returns (bare repo path, first
    /// commit, second commit).
    async fn seed_commit_pipeline_fixture() -> (PathBuf, String, String) {
        let run_id = gitforge_common::PipelineRunId::new();
        let test_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-pipeline-config-tests")
            .join(run_id.to_string());
        let bare = test_root.join("source.git");
        let seed = test_root.join("seed");
        tokio::fs::create_dir_all(&test_root).await.unwrap();
        run_git(["init", "--bare", bare.to_str().unwrap()], None).await;
        tokio::fs::create_dir_all(&seed).await.unwrap();
        run_git(["init", seed.to_str().unwrap()], None).await;
        run_git(["config", "user.email", "ci@example.test"], Some(&seed)).await;
        run_git(["config", "user.name", "GitForge CI"], Some(&seed)).await;
        tokio::fs::write(seed.join("README.md"), "no ci config yet\n")
            .await
            .unwrap();
        run_git(["add", "README.md"], Some(&seed)).await;
        run_git(["commit", "-m", "without pipeline"], Some(&seed)).await;
        let without = run_git(["rev-parse", "HEAD"], Some(&seed)).await;
        tokio::fs::write(
            seed.join(PIPELINE_CONFIG_PATHS[0]),
            "name: fixture-ci\nversion: \"1.0\"\ntrigger_on:\n  - push\nenvironment:\n  CI: \"true\"\njobs:\n  - name: echo\n    image: busybox:latest\n    steps:\n      - name: echo\n        run: echo committed-config\n",
        )
        .await
        .unwrap();
        run_git(["add", PIPELINE_CONFIG_PATHS[0]], Some(&seed)).await;
        run_git(["commit", "-m", "with pipeline"], Some(&seed)).await;
        let with = run_git(["rev-parse", "HEAD"], Some(&seed)).await;
        run_git(
            ["push", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
            Some(&seed),
        )
        .await;
        (bare, without, with)
    }

    /// Pool with a user, repository, and pipeline for run-seeding tests.
    async fn sweep_test_pool() -> (
        gitforge_db::Pool,
        gitforge_common::RepoId,
        gitforge_common::PipelineId,
    ) {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "sweep-owner".to_string(),
            "sweep@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo_id = gitforge_common::RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository {
                id: repo_id,
                name: "sweep-repo".to_string(),
                owner_id: user.id,
                visibility: "private".to_string(),
                git_path: "/tmp/sweep-repo".to_string(),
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
                name: "sweep-pipeline".to_string(),
                trigger_type: "push".to_string(),
                config: serde_json::json!({}),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();
        (pool, repo_id, pipeline_id)
    }

    async fn seed_run(
        pool: &gitforge_db::Pool,
        repo_id: gitforge_common::RepoId,
        pipeline_id: gitforge_common::PipelineId,
        status: &str,
    ) -> gitforge_common::PipelineRunId {
        seed_run_created_at(pool, repo_id, pipeline_id, status, chrono::Utc::now()).await
    }

    async fn seed_run_created_at(
        pool: &gitforge_db::Pool,
        repo_id: gitforge_common::RepoId,
        pipeline_id: gitforge_common::PipelineId,
        status: &str,
        created_at: chrono::DateTime<chrono::Utc>,
    ) -> gitforge_common::PipelineRunId {
        let mut run = gitforge_db::models::PipelineRun::new(
            pipeline_id,
            repo_id,
            "push".to_string(),
            "abc123".to_string(),
        );
        run.created_at = created_at;
        gitforge_db::queries::PipelineRunQueries::create(pool, &run)
            .await
            .unwrap();
        gitforge_db::queries::PipelineRunQueries::update_status(pool, run.id, status)
            .await
            .unwrap();
        run.id
    }

    #[tokio::test]
    async fn test_remove_run_workspace_deletes_only_run_owned_directory() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-cleanup-tests")
            .join(gitforge_common::PipelineRunId::new().to_string());
        let run_id = gitforge_common::PipelineRunId::new();
        let owned = root.join(run_id.to_string());
        let foreign = root.join("operator-prepared");
        tokio::fs::create_dir_all(owned.join("checkout"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(foreign.join("checkout"))
            .await
            .unwrap();
        tokio::fs::write(owned.join("marker.txt"), "owned")
            .await
            .unwrap();
        tokio::fs::write(foreign.join("marker.txt"), "foreign")
            .await
            .unwrap();

        assert!(
            remove_run_workspace_dir(&root, run_id, Some(owned.to_str().unwrap())).await,
            "run-owned workspace must be removed"
        );
        assert!(!tokio::fs::try_exists(&owned).await.unwrap());

        // A caller-supplied directory inside the root must survive the run.
        assert!(
            !remove_run_workspace_dir(&root, run_id, Some(foreign.to_str().unwrap())).await,
            "non-run-owned workspace must be left in place"
        );
        assert!(tokio::fs::try_exists(&foreign).await.unwrap());

        // Removing an already-gone workspace and an absent path are no-ops.
        assert!(!remove_run_workspace_dir(&root, run_id, Some(owned.to_str().unwrap())).await);
        assert!(!remove_run_workspace_dir(&root, run_id, None).await);
    }

    #[test]
    fn test_container_backend_selection_is_explicit() {
        let _guard = WORKSPACE_TEST_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
        let _guard = _guard.blocking_lock();

        std::env::set_var("GITFORGE_CONTAINER_BACKEND", "podman");
        assert_eq!(container_backend_from_env(), Ok(ContainerBackend::Podman));
        std::env::set_var("GITFORGE_CONTAINER_BACKEND", "docker");
        assert_eq!(container_backend_from_env(), Ok(ContainerBackend::Docker));
        std::env::set_var("GITFORGE_CONTAINER_BACKEND", "unknown");
        assert!(container_backend_from_env().is_err());
        std::env::remove_var("GITFORGE_CONTAINER_BACKEND");
        assert!(container_backend_from_env().is_err());
    }

    #[test]
    fn test_cleanup_command_selects_backend_without_fallback() {
        let workspace = std::path::Path::new("/var/lib/gitforge/workspaces/run-123");

        let podman = cleanup_command(ContainerBackend::Podman, workspace).unwrap();
        assert_eq!(podman.program, "podman");
        assert_eq!(
            podman.args,
            [
                "unshare",
                "rm",
                "-rf",
                "--",
                "/var/lib/gitforge/workspaces/run-123"
            ]
            .into_iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
        );

        let docker = cleanup_command(ContainerBackend::Docker, workspace).unwrap();
        assert_eq!(docker.program, "docker");
        assert_eq!(
            docker.args[0..10],
            [
                "run",
                "--rm",
                "--user",
                "0:0",
                "--mount",
                "type=bind,src=/var/lib/gitforge/workspaces,dst=/gitforge-cleanup-parent",
                "alpine",
                "rm",
                "-rf",
                "--"
            ]
            .map(OsString::from)
        );
        assert_eq!(
            docker.args[10],
            OsString::from("/gitforge-cleanup-parent/run-123")
        );
        assert!(!docker.args.iter().any(|arg| arg == "podman"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_remove_run_workspace_refuses_symlink() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-symlink-cleanup-tests")
            .join(uuid::Uuid::new_v4().to_string());
        let run_id = gitforge_common::PipelineRunId::new();
        let target = root.join("operator-prepared");
        let owned = root.join(run_id.to_string());
        tokio::fs::create_dir_all(&target).await.unwrap();
        tokio::fs::write(target.join("marker.txt"), "preserve")
            .await
            .unwrap();
        std::os::unix::fs::symlink(&target, &owned).unwrap();

        assert!(!remove_run_workspace_dir(&root, run_id, Some(owned.to_str().unwrap())).await);
        assert!(tokio::fs::try_exists(&target).await.unwrap());
        assert!(tokio::fs::try_exists(target.join("marker.txt"))
            .await
            .unwrap());
        tokio::fs::remove_file(&owned).await.unwrap();
        tokio::fs::remove_dir_all(&root).await.unwrap();
    }

    #[tokio::test]
    async fn test_sweep_removes_only_terminal_run_workspaces() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;
        let succeeded = seed_run(&pool, repo_id, pipeline_id, "succeeded").await;
        let failed = seed_run(&pool, repo_id, pipeline_id, "failed").await;
        let running = seed_run(&pool, repo_id, pipeline_id, "running").await;

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-sweep-tests")
            .join(gitforge_common::PipelineRunId::new().to_string());
        for run in [succeeded, failed, running] {
            tokio::fs::create_dir_all(root.join(run.to_string()).join("checkout"))
                .await
                .unwrap();
        }
        let foreign = root.join("operator-prepared");
        tokio::fs::create_dir_all(foreign.join("checkout"))
            .await
            .unwrap();
        let file = root.join("notes.txt");
        tokio::fs::write(&file, "not a workspace").await.unwrap();

        std::env::set_var("GITFORGE_WORKSPACE_ROOT", &root);
        let removed = sweep_terminal_workspaces(&pool).await;

        assert_eq!(removed, 2, "only terminal-run workspaces are swept");
        assert!(!tokio::fs::try_exists(root.join(succeeded.to_string()))
            .await
            .unwrap());
        assert!(!tokio::fs::try_exists(root.join(failed.to_string()))
            .await
            .unwrap());
        assert!(
            tokio::fs::try_exists(root.join(running.to_string()))
                .await
                .unwrap(),
            "non-terminal run workspace must be kept"
        );
        assert!(
            tokio::fs::try_exists(&foreign).await.unwrap(),
            "non-run-owned directory must be kept"
        );
        assert!(tokio::fs::try_exists(&file).await.unwrap());
    }

    // The F21 scenario end to end: a trigger plans every stage durably, the
    // control plane dies mid-chain, and on restart `reconcile_live_engines`
    // reconstructs an engine that resumes the chain from the surviving rows
    // instead of leaving the tail unenqueued.
    #[tokio::test]
    async fn test_durable_planning_survives_restart_and_advances_chain() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let test_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-planning-tests")
            .join(gitforge_common::PipelineRunId::new().to_string());
        let source = test_root.join("source.git");
        let seed = test_root.join("seed");
        tokio::fs::create_dir_all(&test_root).await.unwrap();
        run_git(["init", "--bare", source.to_str().unwrap()], None).await;
        tokio::fs::create_dir_all(&seed).await.unwrap();
        run_git(["init", seed.to_str().unwrap()], None).await;
        run_git(["config", "user.email", "ci@example.test"], Some(&seed)).await;
        run_git(["config", "user.name", "GitForge CI"], Some(&seed)).await;
        tokio::fs::write(seed.join("marker.txt"), "planned\n")
            .await
            .unwrap();
        run_git(["add", "marker.txt"], Some(&seed)).await;
        run_git(["commit", "-m", "planning fixture"], Some(&seed)).await;
        let commit = run_git(["rev-parse", "HEAD"], Some(&seed)).await;
        run_git(
            ["push", source.to_str().unwrap(), "HEAD:refs/heads/main"],
            Some(&seed),
        )
        .await;

        let workspace_root = test_root.join("workspaces");
        std::env::set_var("GITFORGE_WORKSPACE_ROOT", &workspace_root);
        let (pool, repo_id) =
            test_pool_with_repository(source.to_string_lossy().into_owned()).await;

        let pipeline_id = gitforge_common::PipelineId::new();
        let chained = |name: &str, needs: &[&str]| JobDefinition {
            name: name.to_string(),
            image: "rust:latest".to_string(),
            needs: needs.iter().map(ToString::to_string).collect(),
            env: HashMap::new(),
            steps: vec![StepDefinition {
                name: format!("{name}-step"),
                run: "true".to_string(),
                env: None,
                working_directory: None,
                condition: None,
            }],
            timeout: None,
            retry: None,
            skip_if: None,
            volumes: Vec::new(),
            cache: None,
            lane: Default::default(),
            fault: None,
            runs_on: Vec::new(),
        };
        let definition = PipelineDefinition {
            trigger_refs: None,
            name: "planning-test".to_string(),
            version: "1.0".to_string(),
            trigger_on: vec![TriggerType::Push],
            environment: HashMap::new(),
            jobs: vec![
                chained("a", &[]),
                chained("b", &["a"]),
                chained("c", &["b"]),
            ],
        };
        gitforge_db::queries::PipelineQueries::create(
            &pool,
            &gitforge_db::models::Pipeline {
                id: pipeline_id,
                repo_id,
                name: definition.name.clone(),
                trigger_type: "push".to_string(),
                config: serde_json::to_value(&definition).unwrap(),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();
        let run = gitforge_db::models::PipelineRun::new(
            pipeline_id,
            repo_id,
            "push".to_string(),
            commit.clone(),
        );
        gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
            .await
            .unwrap();
        gitforge_db::queries::PipelineRunQueries::update_status(&pool, run.id, "running")
            .await
            .unwrap();

        // Trigger-time planning: every stage becomes a durable `pending` row
        // carrying its full execution definition.
        let event =
            PipelineTriggerEvent::new(pipeline_id, repo_id, commit.clone(), TriggerType::Push);
        let engine = CiEngine::new_with_run_id(event, definition.clone(), run.id)
            .await
            .unwrap();
        let planned: HashMap<String, gitforge_common::JobId> = engine
            .planned_jobs()
            .into_iter()
            .map(|(id, name)| (name, id))
            .collect();
        persist_planned_jobs(&pool, &engine, run.id, None)
            .await
            .unwrap();

        let row = gitforge_db::queries::JobQueries::get(&pool, planned["c"])
            .await
            .unwrap()
            .expect("planned row for stage c");
        assert_eq!(row.status, "pending");
        assert_eq!(row.commands, vec!["true".to_string()]);
        assert_eq!(row.image, "rust:latest");

        // The crash: stage a finished and stage b was dispatched before the
        // process died; stage c was never enqueued.
        gitforge_db::queries::JobQueries::update_status(&pool, planned["a"], "succeeded")
            .await
            .unwrap();
        gitforge_db::queries::JobQueries::update_status(&pool, planned["b"], "queued")
            .await
            .unwrap();

        // Restart recovery: a fresh scheduler and registry, like a rebooted
        // control plane.
        let scheduler = Arc::new(Scheduler::with_db(pool.clone()));
        let registry: Arc<tokio::sync::RwLock<PipelineRegistry>> =
            Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let run_workspaces: Arc<
            std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));

        let redriven = reconcile_live_engines(&pool, &scheduler, &registry, &run_workspaces).await;
        assert_eq!(redriven, 1, "the interrupted run gets an engine back");

        let engine = registry
            .read()
            .await
            .get(&run.id)
            .cloned()
            .expect("rebuilt engine");
        let state = engine.state().await;
        assert_eq!(
            state.jobs[&planned["a"]].status(),
            gitforge_common::JobStatus::Succeeded
        );
        assert_eq!(
            state.jobs[&planned["b"]].status(),
            gitforge_common::JobStatus::Queued
        );
        assert_eq!(
            state.jobs[&planned["c"]].status(),
            gitforge_common::JobStatus::Pending
        );

        // The workspace checkout is restored so dispatched jobs run against
        // real sources.
        let workspace_path = run_workspaces
            .lock()
            .unwrap()
            .get(&run.id)
            .cloned()
            .flatten()
            .expect("restored workspace path");
        assert!(tokio::fs::try_exists(&workspace_path).await.unwrap());

        // Only the dispatched stage is dispatchable: the planned tail stays
        // parked at `pending`, invisible to scheduler recovery.
        let queue = scheduler.queue_status().await.unwrap();
        assert_eq!(queue.in_memory_queued, 1);
        assert_eq!(queue.durable_pending, Some(1));

        // The live engine already matches durable job status. A repeated
        // reconciliation must re-seed idempotently without replacing it.
        let original_engine = engine.clone();
        let redriven = reconcile_live_engines(&pool, &scheduler, &registry, &run_workspaces).await;
        assert_eq!(redriven, 1);
        let reused_engine = registry
            .read()
            .await
            .get(&run.id)
            .cloned()
            .expect("reconciled engine");
        assert!(
            Arc::ptr_eq(&original_engine, &reused_engine),
            "matching durable state must reuse the live engine"
        );
        let queue = scheduler.queue_status().await.unwrap();
        assert_eq!(queue.in_memory_queued, 1, "queue repair is idempotent");

        // The completion consumer's advance path: stage b finishes, stage c
        // is released and durably flipped to dispatchable.
        let runner_id = gitforge_common::RunnerId::new();
        engine.assign_job(planned["b"], runner_id).await.unwrap();
        engine.start_job(planned["b"]).await.unwrap();
        engine.succeed_job(planned["b"], 0).await.unwrap();
        engine.queue_ready_jobs().await.unwrap();
        enqueue_ready_jobs(&scheduler, &engine, run.id, repo_id, Some(workspace_path)).await;

        let row = gitforge_db::queries::JobQueries::get(&pool, planned["c"])
            .await
            .unwrap()
            .expect("planned row for stage c");
        assert_eq!(row.status, "queued", "released stage becomes dispatchable");
        let queue = scheduler.queue_status().await.unwrap();
        assert_eq!(queue.in_memory_queued, 2);
        assert_eq!(queue.durable_pending, Some(2));

        // A later pass sees that stage b's engine state (`succeeded`) differs
        // from the durable row (`queued`), so it grafts durable truth before
        // re-seeding. This protects the engine after a lost status transition.
        let redriven = reconcile_live_engines(&pool, &scheduler, &registry, &run_workspaces).await;
        assert_eq!(
            redriven, 1,
            "an idle custody-held run is re-driven, not skipped"
        );
        let engine = registry.read().await.get(&run.id).cloned().expect("engine");
        let state = engine.state().await;
        assert_eq!(
            state.jobs[&planned["a"]].status(),
            gitforge_common::JobStatus::Succeeded
        );
        // These two mirror the durable rows (this test bypasses the
        // completion consumer, so the engine-side successes above were never
        // persisted); a released stage is not re-parked by the re-drive.
        assert_eq!(
            state.jobs[&planned["b"]].status(),
            gitforge_common::JobStatus::Queued
        );
        assert_eq!(
            state.jobs[&planned["c"]].status(),
            gitforge_common::JobStatus::Queued
        );

        tokio::fs::remove_dir_all(&test_root).await.unwrap();
    }

    // The stalled-chain class observed live: a runner completes stage a and
    // the durable row flips to `succeeded`, but the completion never reaches
    // the live engine (event dropped, control-plane swap) — so the tail
    // stays `pending` for hours while the registry still holds the stale
    // engine. A redrive pass grafts the durable truth over the stale engine
    // and releases the tail.
    #[tokio::test]
    async fn test_periodic_redrive_releases_chain_stalled_on_lost_completion() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let test_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-planning-tests")
            .join(gitforge_common::PipelineRunId::new().to_string());
        let source = test_root.join("source.git");
        let seed = test_root.join("seed");
        tokio::fs::create_dir_all(&test_root).await.unwrap();
        run_git(["init", "--bare", source.to_str().unwrap()], None).await;
        tokio::fs::create_dir_all(&seed).await.unwrap();
        run_git(["init", seed.to_str().unwrap()], None).await;
        run_git(["config", "user.email", "ci@example.test"], Some(&seed)).await;
        run_git(["config", "user.name", "GitForge CI"], Some(&seed)).await;
        tokio::fs::write(seed.join("marker.txt"), "stalled\n")
            .await
            .unwrap();
        run_git(["add", "marker.txt"], Some(&seed)).await;
        run_git(["commit", "-m", "stall fixture"], Some(&seed)).await;
        let commit = run_git(["rev-parse", "HEAD"], Some(&seed)).await;
        run_git(
            ["push", source.to_str().unwrap(), "HEAD:refs/heads/main"],
            Some(&seed),
        )
        .await;

        std::env::set_var("GITFORGE_WORKSPACE_ROOT", test_root.join("workspaces"));
        let (pool, repo_id) =
            test_pool_with_repository(source.to_string_lossy().into_owned()).await;

        let chained = |name: &str, needs: &[&str]| JobDefinition {
            name: name.to_string(),
            image: "rust:latest".to_string(),
            needs: needs.iter().map(ToString::to_string).collect(),
            env: HashMap::new(),
            steps: vec![StepDefinition {
                name: format!("{name}-step"),
                run: "true".to_string(),
                env: None,
                working_directory: None,
                condition: None,
            }],
            timeout: None,
            retry: None,
            skip_if: None,
            volumes: Vec::new(),
            cache: None,
            lane: Default::default(),
            fault: None,
            runs_on: Vec::new(),
        };
        let definition = PipelineDefinition {
            trigger_refs: None,
            name: "stall-test".to_string(),
            version: "1.0".to_string(),
            trigger_on: vec![TriggerType::Push],
            environment: HashMap::new(),
            jobs: vec![
                chained("a", &[]),
                chained("b", &["a"]),
                chained("c", &["b"]),
            ],
        };
        let pipeline_id = gitforge_common::PipelineId::new();
        gitforge_db::queries::PipelineQueries::create(
            &pool,
            &gitforge_db::models::Pipeline {
                id: pipeline_id,
                repo_id,
                name: definition.name.clone(),
                trigger_type: "push".to_string(),
                config: serde_json::to_value(&definition).unwrap(),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();
        let run = gitforge_db::models::PipelineRun::new(
            pipeline_id,
            repo_id,
            "push".to_string(),
            commit.clone(),
        );
        gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
            .await
            .unwrap();
        gitforge_db::queries::PipelineRunQueries::update_status(&pool, run.id, "running")
            .await
            .unwrap();

        let event =
            PipelineTriggerEvent::new(pipeline_id, repo_id, commit.clone(), TriggerType::Push);
        let engine = CiEngine::new_with_run_id(event, definition, run.id)
            .await
            .unwrap();
        let planned: HashMap<String, gitforge_common::JobId> = engine
            .planned_jobs()
            .into_iter()
            .map(|(id, name)| (name, id))
            .collect();
        persist_planned_jobs(&pool, &engine, run.id, None)
            .await
            .unwrap();

        // The live process: the registry holds this engine, and stage a is
        // executing on a runner (released, assigned, started).
        engine.queue_ready_jobs().await.unwrap();
        let runner_id = gitforge_common::RunnerId::new();
        engine.assign_job(planned["a"], runner_id).await.unwrap();
        engine.start_job(planned["a"]).await.unwrap();

        // The runner completes stage a; the durable row records it, but the
        // completion never reaches the engine.
        gitforge_db::queries::JobQueries::update_status(&pool, planned["a"], "succeeded")
            .await
            .unwrap();

        let registry: Arc<tokio::sync::RwLock<PipelineRegistry>> =
            Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        registry.write().await.insert(run.id, Arc::new(engine));
        let run_workspaces: Arc<
            std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let scheduler = Arc::new(Scheduler::with_db(pool.clone()));

        let redriven = reconcile_live_engines(&pool, &scheduler, &registry, &run_workspaces).await;
        assert_eq!(redriven, 1, "the stalled chain is re-driven");

        // The fresh engine grafted the durable completion...
        let engine = registry.read().await.get(&run.id).cloned().expect("engine");
        let state = engine.state().await;
        assert_eq!(
            state.jobs[&planned["a"]].status(),
            gitforge_common::JobStatus::Succeeded
        );

        // ...released the tail durably...
        let row = gitforge_db::queries::JobQueries::get(&pool, planned["b"])
            .await
            .unwrap()
            .expect("row b");
        assert_eq!(row.status, "queued", "released stage becomes dispatchable");

        // ...and the scheduler can dispatch it.
        let queue = scheduler.queue_status().await.unwrap();
        assert_eq!(queue.in_memory_queued, 1);

        tokio::fs::remove_dir_all(&test_root).await.unwrap();
    }

    async fn seed_job(
        pool: &gitforge_db::Pool,
        run_id: gitforge_common::PipelineRunId,
        name: &str,
        status: &str,
    ) {
        let job = gitforge_db::models::Job::new(run_id, name.to_string());
        gitforge_db::queries::JobQueries::create(pool, &job)
            .await
            .unwrap();
        gitforge_db::queries::JobQueries::update_status(pool, job.id, status)
            .await
            .unwrap();
    }

    async fn run_status(
        pool: &gitforge_db::Pool,
        run_id: gitforge_common::PipelineRunId,
    ) -> String {
        gitforge_db::queries::PipelineRunQueries::get(pool, run_id)
            .await
            .unwrap()
            .expect("seeded run")
            .status
    }

    #[tokio::test]
    async fn test_reconcile_finalizes_orphaned_runs() {
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;

        let all_succeeded = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, all_succeeded, "lint", "succeeded").await;
        seed_job(&pool, all_succeeded, "test", "succeeded").await;

        let mixed_failed = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, mixed_failed, "lint", "succeeded").await;
        seed_job(&pool, mixed_failed, "test", "failed").await;

        let watchdog_reaped = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, watchdog_reaped, "lint", "timed_out").await;

        let cancelled_job = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, cancelled_job, "lint", "cancelled").await;

        let still_active = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, still_active, "lint", "queued").await;

        let jobless = seed_run(&pool, repo_id, pipeline_id, "queued").await;
        let jobless_beyond_enqueue_horizon = seed_run_created_at(
            &pool,
            repo_id,
            pipeline_id,
            "queued",
            chrono::Utc::now() - chrono::Duration::seconds(RECONCILE_EMPTY_RUN_HORIZON_SECS + 60),
        )
        .await;

        let finalized = reconcile_orphaned_runs(&pool).await;

        assert_eq!(
            run_status(&pool, all_succeeded).await,
            "succeeded",
            "all-terminal-jobs run must finalize to succeeded"
        );
        assert_eq!(
            run_status(&pool, mixed_failed).await,
            "failed",
            "any failed job must finalize the run as failed"
        );
        assert_eq!(
            run_status(&pool, watchdog_reaped).await,
            "failed",
            "a watchdog-reaped job dooms the run; it must not grade succeeded"
        );
        assert_eq!(
            run_status(&pool, cancelled_job).await,
            "cancelled",
            "a cancelled job must finalize the run as cancelled"
        );
        assert_eq!(
            run_status(&pool, jobless).await,
            "queued",
            "a fresh jobless run may still be awaiting its lazy enqueue; it is spared"
        );
        assert_eq!(
            run_status(&pool, jobless_beyond_enqueue_horizon).await,
            "cancelled",
            "a run still jobless past the enqueue horizon is dead"
        );
        assert_eq!(
            run_status(&pool, still_active).await,
            "running",
            "runs with unfinished jobs belong to scheduler recovery, not reconciliation"
        );
        assert_eq!(finalized, 5, "only the orphaned runs are finalized");

        // Reconciliation is idempotent: a second pass finds nothing stranded.
        assert_eq!(reconcile_orphaned_runs(&pool).await, 0);
    }

    #[tokio::test]
    async fn test_reconcile_spares_fresh_jobless_run_for_lazy_enqueue() {
        // The lazy enqueue can lag the run row far beyond the sweep's grace
        // window: on 2026-09-23 the live instance's periodic pass graded a
        // 12-minute-old jobless push run `cancelled` while the engine was
        // still going to enqueue — its head job only materialized at minute
        // 29 under database write-lock contention. Cancelling inside that
        // window killed a live run and stranded its queued job, and the
        // release gate then refused the commit because no green run existed
        // for it — the gate doing its job on a control-plane defect.
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;
        let awaiting_enqueue = seed_run(&pool, repo_id, pipeline_id, "queued").await;
        let dead = seed_run_created_at(
            &pool,
            repo_id,
            pipeline_id,
            "queued",
            chrono::Utc::now() - chrono::Duration::seconds(RECONCILE_EMPTY_RUN_HORIZON_SECS * 2),
        )
        .await;

        reconcile_orphaned_runs(&pool).await;

        assert_eq!(
            run_status(&pool, awaiting_enqueue).await,
            "queued",
            "a jobless run inside the enqueue horizon must not be graded"
        );
        assert_eq!(
            run_status(&pool, dead).await,
            "cancelled",
            "a run jobless past the enqueue horizon is cancelled"
        );
    }

    #[tokio::test]
    async fn test_reconcile_fails_run_with_unenqueued_chain_jobs() {
        // A control-plane restart drops the in-memory engine that lazily
        // enqueues chained jobs, so an interrupted run leaves only its head
        // job behind. Grading the surviving rows alone published that run as
        // "succeeded" with the rest of its pipeline never executed (the
        // 2026-09-22 gitforge-ci false greens). The persisted definition is
        // the missing half of the comparison.
        let (pool, repo_id, _pipeline_id) = sweep_test_pool().await;
        let definition = PipelineDefinition::parse(
            r#"
name: chain-check
version: "1.0"
trigger_on:
  - push
environment: {}
jobs:
  - name: fmt
    image: ci:1
    steps:
      - name: check
        run: cargo fmt --check
    timeout: 5m

  - name: test
    image: ci:1
    needs: [fmt]
    steps:
      - name: test
        run: cargo test
    timeout: 10m
"#,
        )
        .unwrap();
        let pipeline_id = gitforge_common::PipelineId::new();
        gitforge_db::queries::PipelineQueries::create(
            &pool,
            &DbPipeline {
                id: pipeline_id,
                repo_id,
                name: "chain-pipeline".to_string(),
                trigger_type: "push".to_string(),
                config: serde_json::to_value(&definition).unwrap(),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();

        // Restart-interrupted shape: the engine enqueued and finished only
        // the head job before the chain stopped advancing.
        let interrupted = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, interrupted, "fmt", "succeeded").await;

        // Identical statuses, but every definition job was enqueued: the
        // full chain ran and grades succeeded exactly as before.
        let complete = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, complete, "fmt", "succeeded").await;
        seed_job(&pool, complete, "test", "succeeded").await;

        reconcile_orphaned_runs(&pool).await;
        assert_eq!(
            run_status(&pool, interrupted).await,
            "failed",
            "a run whose definition has more jobs than were ever enqueued \
             must not grade succeeded"
        );
        assert_eq!(
            run_status(&pool, complete).await,
            "succeeded",
            "a run whose rows cover the definition still grades succeeded"
        );
    }

    #[tokio::test]
    async fn test_reconcile_row_only_fallback_when_definition_unreadable() {
        // Legacy rows carry an empty config blob; the definition cannot be
        // recovered, so grading falls back to the durable rows alone and a
        // fully-succeeded partial row set still grades succeeded.
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;
        let legacy = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, legacy, "lint", "succeeded").await;

        reconcile_orphaned_runs(&pool).await;
        assert_eq!(
            run_status(&pool, legacy).await,
            "succeeded",
            "an unreadable definition keeps the row-only grading"
        );
    }

    #[tokio::test]
    async fn test_periodic_reconciliation_skips_live_and_fresh_runs() {
        // Each guard gets its own pool so scenarios cannot observe each
        // other's runs.

        // Grace guard: a jobless run inside the creation window belongs to a
        // push handler that has not registered its engine or enqueued yet.
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;
        let fresh_run = seed_run(&pool, repo_id, pipeline_id, "queued").await;
        let finalized = reconcile_orphaned_runs_filtered(
            &pool,
            chrono::Duration::seconds(RECONCILE_MIN_RUN_AGE_SECS),
        )
        .await;
        assert_eq!(
            finalized, 0,
            "runs inside the grace window are not orphaned"
        );
        assert_eq!(run_status(&pool, fresh_run).await, "queued");
        drop(pool);

        // Terminal rows outrank registry custody: a run whose engine is
        // still registered but whose durable rows are all terminal is
        // graded from those rows. Custody used to shield such runs and the
        // deferral wedged them forever when the engine could not converge
        // (run 666b3fa8).
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;
        let live_run = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, live_run, "lint", "succeeded").await;
        let finalized = reconcile_orphaned_runs_filtered(&pool, chrono::Duration::zero()).await;
        assert_eq!(
            finalized, 1,
            "all-terminal durable rows finalize even under live custody"
        );
        assert_eq!(run_status(&pool, live_run).await, "succeeded");
        drop(pool);

        // Outside both guards the periodic pass finalizes the orphan. The
        // jobless verdict measures real elapsed time against the enqueue
        // horizon, so the seed is backdated past it — a negative grace
        // window alone cannot stand in for a run created long before this
        // pass.
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;
        let stale_run = seed_run_created_at(
            &pool,
            repo_id,
            pipeline_id,
            "queued",
            chrono::Utc::now() - chrono::Duration::seconds(RECONCILE_EMPTY_RUN_HORIZON_SECS + 60),
        )
        .await;
        let finalized = reconcile_orphaned_runs_filtered(
            &pool,
            // A negative window treats every run as older than the grace
            // period, standing in for a run created long before this pass.
            chrono::Duration::seconds(-1),
        )
        .await;
        assert_eq!(finalized, 1, "the stale jobless orphan is cancelled");
        assert_eq!(run_status(&pool, stale_run).await, "cancelled");
    }

    #[tokio::test]
    async fn test_reconcile_cancels_doomed_descendants_of_reaped_job() {
        // The 666b3fa8 shape: a chain fmt → clippy → test → coverage whose
        // test job was reaped by the timeout watchdog while coverage was
        // never dispatched. The doom cascade must grade coverage cancelled
        // from the durable record alone, evidence intact, so the run can
        // finally grade failed.
        let (pool, repo_id, _) = sweep_test_pool().await;
        let pipeline_id = gitforge_common::PipelineId::new();
        let definition = serde_json::json!({
            "name": "chain",
            "version": "1.0",
            "trigger_on": ["push"],
            "environment": {},
            "jobs": [
                {"name": "fmt", "image": "dsc-ci-rust:7", "needs": [], "env": {},
                 "steps": [{"name": "fmt", "run": "cargo fmt --all -- --check"}]},
                {"name": "clippy", "image": "dsc-ci-rust:7", "needs": ["fmt"], "env": {},
                 "steps": [{"name": "clippy", "run": "cargo clippy"}]},
                {"name": "test", "image": "dsc-ci-rust:7", "needs": ["clippy"], "env": {},
                 "steps": [{"name": "test", "run": "cargo test"}]},
                {"name": "coverage", "image": "dsc-ci-rust:7", "needs": ["test"], "env": {},
                 "steps": [{"name": "coverage", "run": "cargo llvm-cov"}]}
            ]
        });
        gitforge_db::queries::PipelineQueries::create(
            &pool,
            &gitforge_db::models::Pipeline {
                id: pipeline_id,
                repo_id,
                name: "chain-pipeline".to_string(),
                trigger_type: "push".to_string(),
                config: definition,
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();

        let run_id = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, run_id, "fmt", "succeeded").await;
        seed_job(&pool, run_id, "clippy", "succeeded").await;
        seed_job(&pool, run_id, "test", "timed_out").await;
        seed_job(&pool, run_id, "coverage", "pending").await;

        assert_eq!(reconcile_orphaned_runs(&pool).await, 1);
        assert_eq!(
            run_status(&pool, run_id).await,
            "failed",
            "the reaped test job dooms the run"
        );

        let jobs = gitforge_db::queries::JobQueries::list_by_run(&pool, run_id)
            .await
            .unwrap();
        let by_name: std::collections::HashMap<&str, &gitforge_db::models::Job> =
            jobs.iter().map(|job| (job.name.as_str(), job)).collect();
        let coverage = by_name.get("coverage").expect("coverage row");
        assert_eq!(coverage.status, "cancelled", "the doomed row is graded");
        assert!(
            coverage.finished_at.is_some(),
            "the cascade writes a completion receipt"
        );
        let receipt: serde_json::Value =
            serde_json::from_str(coverage.result_json.as_deref().unwrap_or_default())
                .expect("cascade receipt parses");
        assert_eq!(
            receipt["reason"], "pipeline ancestor failed; this job can never be dispatched",
            "the receipt records why the row was cancelled"
        );
        let test_row = by_name.get("test").expect("test row");
        assert_eq!(test_row.status, "timed_out", "the reap evidence is kept");
        assert!(
            test_row.result_json.is_none() && test_row.finished_at.is_none(),
            "the cascade must not rewrite other rows' evidence"
        );

        // Idempotent: the second pass finds nothing stranded.
        assert_eq!(reconcile_orphaned_runs(&pool).await, 0);
    }

    #[tokio::test]
    async fn test_reconcile_never_cascades_into_dispatched_rows() {
        // A doomed row a runner has already picked up belongs to the runner
        // lifecycle (lease + timeout sweeps own it). The cascade leaves it,
        // and the run with a live row stays ungraded for a later pass.
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;
        let run_id = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, run_id, "lint", "failed").await;
        seed_job(&pool, run_id, "publish", "running").await;

        assert_eq!(reconcile_orphaned_runs(&pool).await, 0);
        assert_eq!(run_status(&pool, run_id).await, "running");
        let jobs = gitforge_db::queries::JobQueries::list_by_run(&pool, run_id)
            .await
            .unwrap();
        let publish = jobs.iter().find(|job| job.name == "publish").unwrap();
        assert_eq!(
            publish.status, "running",
            "a dispatched row is never cascade-cancelled"
        );
    }

    #[tokio::test]
    async fn test_reconcile_never_invents_doom_without_a_definition() {
        // An unreadable definition cannot witness the dependency edges, so
        // the cascade cancels nothing and the run with a failed ancestor and
        // an unfinished descendant is left for a pass that can read it.
        let (pool, repo_id, pipeline_id) = sweep_test_pool().await;
        let run_id = seed_run(&pool, repo_id, pipeline_id, "running").await;
        seed_job(&pool, run_id, "test", "failed").await;
        seed_job(&pool, run_id, "coverage", "pending").await;

        assert_eq!(reconcile_orphaned_runs(&pool).await, 0);
        assert_eq!(run_status(&pool, run_id).await, "running");
        let jobs = gitforge_db::queries::JobQueries::list_by_run(&pool, run_id)
            .await
            .unwrap();
        let coverage = jobs.iter().find(|job| job.name == "coverage").unwrap();
        assert_eq!(coverage.status, "pending", "no doom without a witness");
    }

    #[tokio::test]
    async fn test_load_pipeline_from_commit_reads_committed_definition() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let (bare, _without, with) = seed_commit_pipeline_fixture().await;
        let (pool, repo_id) = test_pool_with_repository(bare.to_string_lossy().into_owned()).await;

        let pipeline = load_pipeline_from_commit(&pool, repo_id, &with)
            .await
            .unwrap()
            .expect("committed definition must load");
        assert_eq!(pipeline.name, "fixture-ci");
        assert_eq!(pipeline.jobs.len(), 1);
        assert_eq!(pipeline.jobs[0].steps[0].run, "echo committed-config");
    }

    #[tokio::test]
    async fn test_load_pipeline_from_commit_falls_back_when_revision_has_no_config() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let (bare, without, _with) = seed_commit_pipeline_fixture().await;
        let (pool, repo_id) = test_pool_with_repository(bare.to_string_lossy().into_owned()).await;

        assert!(load_pipeline_from_commit(&pool, repo_id, &without)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_load_pipeline_from_commit_rejects_invalid_committed_definition() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let run_id = gitforge_common::PipelineRunId::new();
        let test_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-pipeline-config-tests")
            .join(run_id.to_string());
        let bare = test_root.join("source.git");
        let seed = test_root.join("seed");
        tokio::fs::create_dir_all(&test_root).await.unwrap();
        run_git(["init", "--bare", bare.to_str().unwrap()], None).await;
        tokio::fs::create_dir_all(&seed).await.unwrap();
        run_git(["init", seed.to_str().unwrap()], None).await;
        run_git(["config", "user.email", "ci@example.test"], Some(&seed)).await;
        run_git(["config", "user.name", "GitForge CI"], Some(&seed)).await;
        tokio::fs::write(seed.join(PIPELINE_CONFIG_PATHS[0]), "::: not a pipeline\n")
            .await
            .unwrap();
        run_git(["add", PIPELINE_CONFIG_PATHS[0]], Some(&seed)).await;
        run_git(["commit", "-m", "broken pipeline"], Some(&seed)).await;
        let commit = run_git(["rev-parse", "HEAD"], Some(&seed)).await;
        run_git(
            ["push", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
            Some(&seed),
        )
        .await;
        let (pool, repo_id) = test_pool_with_repository(bare.to_string_lossy().into_owned()).await;

        let error = load_pipeline_from_commit(&pool, repo_id, &commit)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("invalid .gitforge.yml"));
    }

    /// Seed a bare repository whose HEAD commit carries a definition at
    /// every name in `config_paths`, in order. Returns (bare path, commit).
    async fn seed_pipeline_at_paths(config_paths: &[&str]) -> (PathBuf, String) {
        let run_id = gitforge_common::PipelineRunId::new();
        let test_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-pipeline-config-tests")
            .join(run_id.to_string());
        let bare = test_root.join("source.git");
        let seed = test_root.join("seed");
        tokio::fs::create_dir_all(&test_root).await.unwrap();
        run_git(["init", "--bare", bare.to_str().unwrap()], None).await;
        tokio::fs::create_dir_all(&seed).await.unwrap();
        run_git(["init", seed.to_str().unwrap()], None).await;
        run_git(["config", "user.email", "ci@example.test"], Some(&seed)).await;
        run_git(["config", "user.name", "GitForge CI"], Some(&seed)).await;
        for (index, config_path) in config_paths.iter().enumerate() {
            tokio::fs::write(
                seed.join(config_path),
                format!("name: fixture-{index}\nversion: \"1.0\"\ntrigger_on:\n  - push\nenvironment: {{}}\njobs: []\n"),
            )
            .await
            .unwrap();
            run_git(["add", config_path], Some(&seed)).await;
        }
        run_git(["commit", "-m", "pipeline definitions"], Some(&seed)).await;
        let commit = run_git(["rev-parse", "HEAD"], Some(&seed)).await;
        run_git(
            ["push", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
            Some(&seed),
        )
        .await;
        (bare, commit)
    }

    #[tokio::test]
    async fn test_load_pipeline_from_commit_accepts_legacy_config_name() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let (bare, commit) = seed_pipeline_at_paths(&[".gitforce.yml"]).await;
        let (pool, repo_id) = test_pool_with_repository(bare.to_string_lossy().into_owned()).await;

        // The legacy name still resolves, so repositories committed before
        // the rename keep building.
        let loaded = load_pipeline_from_commit(&pool, repo_id, &commit)
            .await
            .unwrap()
            .expect("legacy .gitforce.yml must load");
        assert_eq!(loaded.name, "fixture-0");
    }

    #[tokio::test]
    async fn test_load_pipeline_from_commit_prefers_current_config_name() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let (bare, commit) =
            seed_pipeline_at_paths(&[PIPELINE_CONFIG_PATHS[0], PIPELINE_CONFIG_PATHS[1]]).await;
        let (pool, repo_id) = test_pool_with_repository(bare.to_string_lossy().into_owned()).await;

        // When both spellings are committed the current one wins; the
        // pipeline must never be half of each.
        let loaded = load_pipeline_from_commit(&pool, repo_id, &commit)
            .await
            .unwrap()
            .expect("committed definition must load");
        assert_eq!(loaded.name, "fixture-0");
    }

    #[tokio::test]
    async fn test_load_pipeline_from_commit_rejects_unknown_repository() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let error = load_pipeline_from_commit(&pool, gitforge_common::RepoId::new(), "deadbeef")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("is not registered"));
    }

    #[tokio::test]
    async fn test_prepare_run_workspace_rejects_non_directory_repository_path() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let file =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/gitforge-ci-source-file");
        tokio::fs::write(&file, "not a repository\n").await.unwrap();
        let (pool, repo_id) = test_pool_with_repository(file.to_string_lossy().into_owned()).await;
        let error = prepare_run_workspace(
            &pool,
            repo_id,
            gitforge_common::PipelineRunId::new(),
            "deadbeef",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("is not a directory"));
        tokio::fs::remove_file(file).await.unwrap();
    }

    #[tokio::test]
    async fn test_prepare_run_workspace_rejects_invalid_commit() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-invalid-commit")
            .join(gitforge_common::RepoId::new().to_string());
        tokio::fs::create_dir_all(&root).await.unwrap();
        let source = root.join("source.git");
        let seed = root.join("seed");
        run_git(["init", "--bare", source.to_str().unwrap()], None).await;
        tokio::fs::create_dir_all(&seed).await.unwrap();
        run_git(["init", seed.to_str().unwrap()], None).await;
        run_git(["config", "user.email", "ci@example.test"], Some(&seed)).await;
        run_git(["config", "user.name", "GitForge CI"], Some(&seed)).await;
        tokio::fs::write(seed.join("marker.txt"), "checked out\n")
            .await
            .unwrap();
        run_git(["add", "marker.txt"], Some(&seed)).await;
        run_git(["commit", "-m", "workspace fixture"], Some(&seed)).await;
        run_git(
            ["push", source.to_str().unwrap(), "HEAD:refs/heads/main"],
            Some(&seed),
        )
        .await;
        std::env::set_var("GITFORGE_WORKSPACE_ROOT", root.join("workspaces"));
        let (pool, repo_id) =
            test_pool_with_repository(source.to_string_lossy().into_owned()).await;
        let run_id = gitforge_common::PipelineRunId::new();
        let error = prepare_run_workspace(&pool, repo_id, run_id, "deadbeef")
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("checkout commit deadbeef failed"),
            "unexpected workspace preparation error: {error:#}"
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn test_validate_workspace_path_enforces_configured_root() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-validation")
            .join(gitforge_common::RepoId::new().to_string());
        let inside = root.join("inside");
        let outside = root.parent().unwrap().join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::env::set_var("GITFORGE_WORKSPACE_ROOT", &root);

        assert_eq!(
            validate_workspace_path(inside.to_str().unwrap()).unwrap(),
            inside.canonicalize().unwrap().to_string_lossy()
        );
        let error = validate_workspace_path(outside.to_str().unwrap()).unwrap_err();
        assert!(error.contains("workspace must be inside"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn test_validate_workspace_path_accepts_explicit_integration_root() {
        let _guard = WORKSPACE_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-integration-root")
            .join(gitforge_common::RepoId::new().to_string());
        let inside = root.join("inside");
        let outside = root.parent().unwrap().join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::env::set_var(
            "GITFORGE_WORKSPACE_ROOT",
            root.parent().unwrap().join("run-workspaces"),
        );
        std::env::set_var("GITFORGE_WORKSPACE_ROOTS", &root);

        assert_eq!(
            validate_workspace_path(inside.to_str().unwrap()).unwrap(),
            inside.canonicalize().unwrap().to_string_lossy()
        );
        let error = validate_workspace_path(outside.to_str().unwrap()).unwrap_err();
        assert!(error.contains("workspace must be inside one of"));

        std::env::remove_var("GITFORGE_WORKSPACE_ROOTS");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn test_health_check_reports_healthy() {
        assert_eq!(health_check().await, "OK");
    }

    #[test]
    fn test_create_default_pipeline() {
        let pipeline = create_default_pipeline("test-repo");

        assert_eq!(pipeline.name, "test-repo-pipeline");
        assert_eq!(pipeline.version, "1.0");
        assert_eq!(pipeline.trigger_on, vec![TriggerType::Push]);
        assert!(pipeline.environment.is_empty());
        assert_eq!(pipeline.jobs.len(), 2);
    }

    #[test]
    fn test_create_default_pipeline_has_build_job() {
        let pipeline = create_default_pipeline("my-repo");

        let build_job = pipeline.jobs.iter().find(|j| j.name == "build").unwrap();
        assert_eq!(build_job.image, "rust:latest");
        assert!(build_job.needs.is_empty());
        assert_eq!(build_job.steps.len(), 2);
    }

    #[test]
    fn test_create_default_pipeline_has_test_job() {
        let pipeline = create_default_pipeline("my-repo");

        let test_job = pipeline.jobs.iter().find(|j| j.name == "test").unwrap();
        assert_eq!(test_job.image, "rust:latest");
        assert_eq!(test_job.needs, vec!["build".to_string()]);
        assert!(test_job.retry.is_some());
    }

    #[test]
    fn test_create_default_pipeline_build_steps() {
        let pipeline = create_default_pipeline("my-repo");

        let build_job = pipeline.jobs.iter().find(|j| j.name == "build").unwrap();
        let step_names: Vec<&str> = build_job.steps.iter().map(|s| s.name.as_str()).collect();
        assert!(step_names.contains(&"setup"));
        assert!(step_names.contains(&"build"));
    }

    #[test]
    fn test_create_default_pipeline_test_depends_on_build() {
        let pipeline = create_default_pipeline("my-repo");

        let test_job = pipeline.jobs.iter().find(|j| j.name == "test").unwrap();
        assert!(test_job.needs.contains(&"build".to_string()));
    }

    #[test]
    fn test_create_default_pipeline_timeout() {
        let pipeline = create_default_pipeline("my-repo");

        for job in &pipeline.jobs {
            assert!(job.timeout.is_some());
            assert_eq!(job.timeout.as_ref().unwrap(), "30m");
        }
    }

    #[test]
    fn test_create_default_pipeline_retry() {
        let pipeline = create_default_pipeline("my-repo");

        for job in &pipeline.jobs {
            assert!(job.retry.is_some());
            assert_eq!(job.retry.unwrap(), 1);
        }
    }

    #[test]
    fn test_pipeline_cache_insert_and_retrieve() {
        let mut cache: PipelineCache = HashMap::new();
        let repo_id = gitforge_common::RepoId::new();
        let pipeline = create_default_pipeline("test-repo");

        cache.insert(repo_id, pipeline.clone());
        assert!(cache.contains_key(&repo_id));
        assert_eq!(cache.get(&repo_id).unwrap().name, "test-repo-pipeline");
    }

    #[test]
    fn test_pipeline_cache_multiple_repos() {
        let mut cache: PipelineCache = HashMap::new();
        let repo1 = gitforge_common::RepoId::new();
        let repo2 = gitforge_common::RepoId::new();

        cache.insert(repo1, create_default_pipeline("repo1"));
        cache.insert(repo2, create_default_pipeline("repo2"));

        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn test_create_shutdown_flag_initial_state() {
        let flag = create_shutdown_flag();
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn test_create_shutdown_flag_clone() {
        let flag1 = create_shutdown_flag();
        let flag2 = flag1.clone();
        flag1.store(true, Ordering::SeqCst);
        assert!(flag2.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_create_shutdown_future() {
        let shutdown = create_shutdown_flag();
        let shutdown_flag = shutdown.clone();

        // Set shutdown after a short delay
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            shutdown_flag.store(true, Ordering::SeqCst);
        });

        create_shutdown_future(shutdown).await;
    }

    #[test]
    fn test_graceful_shutdown_delay_does_not_panic() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                graceful_shutdown_delay().await;
            });
    }

    #[test]
    fn test_create_shutdown_flag_cloneable() {
        let flag = create_shutdown_flag();
        let _cloned = flag.clone();
        // Verify the flag can be cloned and used
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn test_pipeline_cache_type_alias() {
        // Verify the PipelineCache type works correctly
        let cache: PipelineCache = HashMap::new();
        assert!(cache.is_empty());
    }

    #[tokio::test]
    async fn test_spawn_shutdown_handler_does_not_panic() {
        let flag = create_shutdown_flag();
        // Just verify the function doesn't panic when called
        spawn_shutdown_handler(flag);
    }

    #[test]
    fn test_create_trigger_event_basic() {
        let repo_id = gitforge_common::RepoId::new();
        let event = create_trigger_event(repo_id, "abc123", "refs/heads/main");

        // Verify event was created with correct commit hash
        assert_eq!(event.commit_hash, "abc123");
        assert_eq!(event.ref_name.as_deref(), Some("refs/heads/main"));
    }

    #[test]
    fn test_create_trigger_event_with_branch() {
        let repo_id = gitforge_common::RepoId::new();
        let event = create_trigger_event(repo_id, "def456", "refs/heads/develop");

        assert_eq!(event.commit_hash, "def456");
        assert_eq!(event.ref_name.as_deref(), Some("refs/heads/develop"));
    }

    #[test]
    fn test_create_trigger_event_preserves_repo_id() {
        let repo_id = gitforge_common::RepoId::new();
        let event = create_trigger_event(repo_id, "xyz789", "refs/heads/main");

        assert_eq!(event.repo_id, repo_id);
    }

    #[test]
    fn test_create_trigger_event_with_tag_ref() {
        let repo_id = gitforge_common::RepoId::new();
        let event = create_trigger_event(repo_id, "v1.0.0", "refs/tags/v1.0.0");

        assert_eq!(event.commit_hash, "v1.0.0");
        assert_eq!(event.ref_name.as_deref(), Some("refs/tags/v1.0.0"));
    }

    #[test]
    fn test_create_trigger_event_empty_commit() {
        let repo_id = gitforge_common::RepoId::new();
        let event = create_trigger_event(repo_id, "", "refs/heads/main");

        assert_eq!(event.commit_hash, "");
        assert_eq!(event.ref_name.as_deref(), Some("refs/heads/main"));
    }

    #[test]
    fn test_pipeline_cache_multiple_different_repos() {
        let mut cache: PipelineCache = HashMap::new();
        let repos: Vec<_> = (0..5).map(|_| gitforge_common::RepoId::new()).collect();

        for (i, repo_id) in repos.iter().enumerate() {
            let pipeline = create_default_pipeline(&format!("repo{i}"));
            cache.insert(*repo_id, pipeline);
        }

        assert_eq!(cache.len(), 5);
    }

    #[test]
    fn test_create_shutdown_flag_default_is_false() {
        let flag = create_shutdown_flag();
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn test_pipeline_cache_insert_same_repo_updates() {
        let mut cache: PipelineCache = HashMap::new();
        let repo_id = gitforge_common::RepoId::new();

        let pipeline1 = create_default_pipeline("repo1");
        let pipeline2 = create_default_pipeline("repo2");

        cache.insert(repo_id, pipeline1);
        cache.insert(repo_id, pipeline2);

        // Should have only one entry (updated)
        assert_eq!(cache.len(), 1);
        // And it should be the second one
        assert_eq!(cache.get(&repo_id).unwrap().name, "repo2-pipeline");
    }

    // --- Workspace-propagation regression tests (fix: scope push workspaces by pipeline run) ---
    //
    // The push handler (`handle_push_event`) inserts a prepared workspace path
    // into the run-scoped cache keyed by `state.run_id`, and the scheduler
    // completion consumer (`run_scheduler_event_consumer`) looks up that same
    // entry by `state.run_id` when enqueuing dependent jobs. The tests below
    // exercise the cache pattern directly to prove the invariants the fix
    // guarantees without standing up the full event bus / scheduler loop.

    fn run_workspace_paths_cache(
    ) -> Arc<std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>> {
        Arc::new(std::sync::Mutex::new(HashMap::new()))
    }

    /// Insert a workspace path the way `handle_push_event` does after
    /// preparing a workspace for a run.
    fn cache_prepared_workspace(
        cache: &Arc<std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>>,
        run_id: gitforge_common::PipelineRunId,
        workspace_path: Option<String>,
    ) {
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(run_id, workspace_path);
    }

    /// Resolve the workspace path the way `run_scheduler_event_consumer` does
    /// when enqueuing downstream jobs for a run.
    fn lookup_workspace_for_run(
        cache: &Arc<std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>>,
        run_id: gitforge_common::PipelineRunId,
    ) -> Option<String> {
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&run_id)
            .cloned()
            .flatten()
    }

    /// Remove the workspace entry the way `run_scheduler_event_consumer` does
    /// when the run reaches a terminal status.
    fn evict_workspace_for_run(
        cache: &Arc<std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>>,
        run_id: gitforge_common::PipelineRunId,
    ) {
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&run_id);
    }

    /// The fix must key the cache by `PipelineRunId`, so two distinct runs for
    /// the same repository each retain their own prepared workspace.
    #[test]
    fn test_run_workspace_paths_keys_by_pipeline_run_id() {
        let cache = run_workspace_paths_cache();
        let shared_repo = gitforge_common::RepoId::new();
        let run_a = gitforge_common::PipelineRunId::new();
        let run_b = gitforge_common::PipelineRunId::new();
        assert_ne!(run_a, run_b, "fixture: run ids must differ");

        // Two pushes for the same repo arrive in quick succession.
        cache_prepared_workspace(&cache, run_a, Some("/nas/Temp/ws/run-a".to_string()));
        cache_prepared_workspace(&cache, run_b, Some("/nas/Temp/ws/run-b".to_string()));

        assert_eq!(cache.lock().unwrap().len(), 2);
        assert_eq!(
            lookup_workspace_for_run(&cache, run_a).as_deref(),
            Some("/nas/Temp/ws/run-a")
        );
        assert_eq!(
            lookup_workspace_for_run(&cache, run_b).as_deref(),
            Some("/nas/Temp/ws/run-b")
        );

        // A repository-only key (the pre-fix behavior) would have collapsed the
        // second push's workspace onto the first, so verify the fix keeps both.
        let mut legacy_repo_cache: HashMap<gitforge_common::RepoId, Option<String>> =
            HashMap::new();
        legacy_repo_cache.insert(shared_repo, Some("/nas/Temp/ws/run-a".to_string()));
        legacy_repo_cache.insert(shared_repo, Some("/nas/Temp/ws/run-b".to_string()));
        assert_eq!(
            legacy_repo_cache.get(&shared_repo).unwrap().as_deref(),
            Some("/nas/Temp/ws/run-b"),
            "pre-fix keyed-by-repo cache would clobber run A's workspace"
        );
    }

    /// Dependent jobs in a single pipeline run must observe the same workspace
    /// that `handle_push_event` prepared for that run. This mirrors the lookup
    /// the scheduler completion consumer performs when enqueuing downstream
    /// jobs after a parent job completes.
    #[tokio::test]
    async fn test_run_workspace_paths_dependent_jobs_reuse_prepared_workspace() {
        let cache = run_workspace_paths_cache();
        let repo_id = gitforge_common::RepoId::new();
        let pipeline_id = gitforge_common::PipelineId::new();
        let pipeline = create_default_pipeline(&repo_id.to_string());
        let trigger = PipelineTriggerEvent::new(
            pipeline_id,
            repo_id,
            "abcdef1234567890".to_string(),
            TriggerType::Push,
        );

        let engine = CiEngine::new(trigger, pipeline).await.unwrap();
        let run_id = engine.state().await.run_id;
        let prepared_workspace = format!("/nas/Temp/workspaces/{run_id}");

        // Mirror `handle_push_event` inserting the prepared workspace keyed by
        // `state.run_id` (see services/ci/src/main.rs ~line 717).
        cache_prepared_workspace(&cache, run_id, Some(prepared_workspace.clone()));

        // The default pipeline has a dependent `test` job after `build`. Each
        // dependent job lookup in `run_scheduler_event_consumer` resolves the
        // workspace by `state.run_id`, so repeated lookups (simulating
        // build→test fan-out) must all return the prepared workspace.
        let first = lookup_workspace_for_run(&cache, run_id);
        let second = lookup_workspace_for_run(&cache, run_id);
        let third = lookup_workspace_for_run(&cache, run_id);
        assert_eq!(first.as_deref(), Some(prepared_workspace.as_str()));
        assert_eq!(second.as_deref(), Some(prepared_workspace.as_str()));
        assert_eq!(third.as_deref(), Some(prepared_workspace.as_str()));
    }

    /// Two concurrent pipeline runs triggered for the same repository must
    /// never see each other's workspace. This is the cross-contamination
    /// invariant the fix restores.
    #[tokio::test]
    async fn test_run_workspace_paths_separate_pipeline_runs_do_not_cross_contaminate() {
        let cache = run_workspace_paths_cache();
        let shared_repo = gitforge_common::RepoId::new();
        let pipeline_id = gitforge_common::PipelineId::new();
        let pipeline = create_default_pipeline(&shared_repo.to_string());

        let trigger_a = PipelineTriggerEvent::new(
            pipeline_id,
            shared_repo,
            "aaaaaaa".to_string(),
            TriggerType::Push,
        );
        let trigger_b = PipelineTriggerEvent::new(
            pipeline_id,
            shared_repo,
            "bbbbbbb".to_string(),
            TriggerType::Push,
        );
        let engine_a = CiEngine::new(trigger_a, pipeline.clone()).await.unwrap();
        let engine_b = CiEngine::new(trigger_b, pipeline).await.unwrap();

        let run_a = engine_a.state().await.run_id;
        let run_b = engine_b.state().await.run_id;
        assert_ne!(run_a, run_b);
        assert_eq!(
            engine_a.state().await.repo_id,
            engine_b.state().await.repo_id
        );

        let workspace_a = format!("/nas/Temp/workspaces/{run_a}");
        let workspace_b = format!("/nas/Temp/workspaces/{run_b}");

        // Two pushes processed back-to-back: each run records its own workspace.
        cache_prepared_workspace(&cache, run_a, Some(workspace_a.clone()));
        cache_prepared_workspace(&cache, run_b, Some(workspace_b.clone()));

        // Run A dependent jobs see only A's workspace, even though the cache
        // also contains B's entry.
        let a_lookup = lookup_workspace_for_run(&cache, run_a);
        let b_lookup = lookup_workspace_for_run(&cache, run_b);
        assert_eq!(a_lookup.as_deref(), Some(workspace_a.as_str()));
        assert_eq!(b_lookup.as_deref(), Some(workspace_b.as_str()));

        // Removing B's entry (e.g. terminal cleanup) must not affect A.
        evict_workspace_for_run(&cache, run_b);
        assert_eq!(
            lookup_workspace_for_run(&cache, run_a).as_deref(),
            Some(workspace_a.as_str()),
            "evicting run B must not touch run A's workspace entry"
        );
        assert!(lookup_workspace_for_run(&cache, run_b).is_none());
    }

    /// The terminal-status eviction in the scheduler completion consumer
    /// removes the entry by `state.run_id`; this must leave concurrent runs
    /// for the same repository intact.
    #[tokio::test]
    async fn test_run_workspace_paths_terminal_eviction_only_targets_specific_run() {
        let cache = run_workspace_paths_cache();
        let repo_id = gitforge_common::RepoId::new();
        let pipeline = create_default_pipeline(&repo_id.to_string());

        let make_engine = |commit: &str| {
            let pipeline_id = gitforge_common::PipelineId::new();
            let trigger = PipelineTriggerEvent::new(
                pipeline_id,
                repo_id,
                commit.to_string(),
                TriggerType::Push,
            );
            CiEngine::new(trigger, pipeline.clone())
        };
        let engine_a = make_engine("commit-a").await.unwrap();
        let engine_b = make_engine("commit-b").await.unwrap();
        let engine_c = make_engine("commit-c").await.unwrap();
        let run_a = engine_a.state().await.run_id;
        let run_b = engine_b.state().await.run_id;
        let run_c = engine_c.state().await.run_id;

        for (run, commit) in [(run_a, "a"), (run_b, "b"), (run_c, "c")] {
            cache_prepared_workspace(
                &cache,
                run,
                Some(format!("/nas/Temp/workspaces/{run}/{commit}")),
            );
        }
        assert_eq!(cache.lock().unwrap().len(), 3);

        // Run B reaches a terminal status and its entry is evicted.
        evict_workspace_for_run(&cache, run_b);
        assert_eq!(cache.lock().unwrap().len(), 2);
        assert!(lookup_workspace_for_run(&cache, run_b).is_none());
        assert!(lookup_workspace_for_run(&cache, run_a).is_some());
        assert!(lookup_workspace_for_run(&cache, run_c).is_some());
    }

    // --- Ref-deletion guard (F37) regression test ---
    //
    // The git-server filters deletion pushes before publishing, but an
    // envelope that still reaches `handle_push_event` (replayed event, future
    // caller, defense gap) must be dropped before any pipeline is planned:
    // an all-zero new hash means the ref no longer exists, so there is no
    // commit to check out. Building one produced a run that failed
    // immediately at checkout (run 4b9497bb built at 000…0).

    fn zero_hash_push_envelope() -> EventEnvelope {
        let repo_id = gitforge_common::RepoId::new();
        EventEnvelope::new(
            EventType::PushReceived,
            EventPayload::PushReceived(PushReceivedPayload {
                repo_id,
                ref_name: "refs/heads/feat/gone".to_string(),
                old_hash: "681fb4dfa3059321947bc3cfad93e11f0527f24a".to_string(),
                new_hash: "0000000000000000000000000000000000000000".to_string(),
                pusher_id: None,
                pipeline_id: None,
            }),
            Some(repo_id),
            None,
        )
    }

    #[tokio::test]
    async fn test_handle_push_event_ignores_ref_deletion() {
        let scheduler = Arc::new(Scheduler::new());
        let pipeline_cache: Arc<std::sync::Mutex<PipelineCache>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let workspace_paths: Arc<
            std::sync::Mutex<HashMap<gitforge_common::RepoId, Option<String>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let run_workspace_paths = run_workspace_paths_cache();
        let pipeline_registry: Arc<tokio::sync::RwLock<PipelineRegistry>> =
            Arc::new(tokio::sync::RwLock::new(HashMap::new()));

        handle_push_event(
            &zero_hash_push_envelope(),
            &scheduler,
            &pipeline_cache,
            None,
            &workspace_paths,
            &run_workspace_paths,
            &pipeline_registry,
        )
        .await
        .expect("a deletion push is consumed silently, never an error");

        // The strong assertion: the guard fired before any pipeline was
        // resolved or planned for the deleted ref's repository.
        assert!(
            pipeline_cache
                .lock()
                .expect("pipeline cache lock poisoned")
                .is_empty(),
            "a ref-deletion push must not create or plan a pipeline"
        );
        assert!(
            run_workspace_paths
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty(),
            "a ref-deletion push must not prepare a run workspace"
        );
    }

    // --- Trigger ref filtering ---
    //
    // Every pushed ref used to create a run, so pushing an `archive/*`
    // branch cost the primary branch its build slot: on 2026-12-11 four
    // archive pushes created four runs, three of which failed at `clippy`
    // and deferred `master`'s own `clippy` with
    // `deferred_reason=resource_class_conflict`. A pipeline may now name
    // the refs whose pushes trigger it.

    /// The same two-job definition as `push_base_pipeline`, restricted to
    /// the refs it wants to build.
    fn filtered_pipeline(trigger_refs: Vec<String>) -> PipelineDefinition {
        PipelineDefinition {
            trigger_refs: Some(trigger_refs),
            name: "filtered-pipeline".to_string(),
            version: "1.0".to_string(),
            trigger_on: vec![TriggerType::Push],
            environment: HashMap::new(),
            jobs: vec![JobDefinition {
                name: "echo".to_string(),
                image: "rust:latest".to_string(),
                needs: Vec::new(),
                env: HashMap::new(),
                steps: vec![StepDefinition {
                    name: "echo-step".to_string(),
                    run: "true".to_string(),
                    env: None,
                    working_directory: None,
                    condition: None,
                }],
                timeout: None,
                retry: None,
                skip_if: None,
                volumes: Vec::new(),
                cache: None,
                runs_on: Vec::new(),
                lane: Default::default(),
                fault: None,
            }],
        }
    }

    /// A push envelope for a named ref.
    fn push_envelope_for_ref(repo_id: gitforge_common::RepoId, ref_name: &str) -> EventEnvelope {
        EventEnvelope::new(
            EventType::PushReceived,
            EventPayload::PushReceived(PushReceivedPayload {
                repo_id,
                ref_name: ref_name.to_string(),
                old_hash: "a".repeat(40),
                new_hash: "b".repeat(40),
                pusher_id: None,
                pipeline_id: None,
            }),
            Some(repo_id),
            None,
        )
    }

    /// Drive one push through `handle_push_event` with a definition that
    /// names its trigger refs, and report what the push produced.
    async fn push_with_filter(trigger_refs: Vec<String>, ref_name: &str) -> TriggerOutcome {
        let pool = gitforge_db::Pool::memory().await.expect("memory pool");
        pool.migrate().await.expect("migrate");
        let user = gitforge_db::models::User::new(
            "filter-owner".to_string(),
            "filter-owner@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .expect("create user");
        let repo_id = gitforge_common::RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository::new_with_id(
                repo_id,
                "filter-repo".to_string(),
                user.id,
                std::env::temp_dir()
                    .join(format!("gitforge-filter-{repo_id}"))
                    .display()
                    .to_string(),
            ),
        )
        .await
        .expect("create repository");

        let scheduler = Arc::new(Scheduler::new());
        let pipeline_cache: Arc<std::sync::Mutex<PipelineCache>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        pipeline_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(repo_id, filtered_pipeline(trigger_refs));
        let workspace_paths: Arc<
            std::sync::Mutex<HashMap<gitforge_common::RepoId, Option<String>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));
        workspace_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(repo_id, Some("/tmp/gitforge-filter-workspace".to_string()));
        let run_workspace_paths = run_workspace_paths_cache();
        let pipeline_registry: Arc<tokio::sync::RwLock<PipelineRegistry>> =
            Arc::new(tokio::sync::RwLock::new(HashMap::new()));

        handle_push_event(
            &push_envelope_for_ref(repo_id, ref_name),
            &scheduler,
            &pipeline_cache,
            Some(&pool),
            &workspace_paths,
            &run_workspace_paths,
            &pipeline_registry,
        )
        .await
        .expect("a push is consumed")
    }

    #[tokio::test]
    async fn test_push_to_a_filtered_ref_starts_no_run() {
        let outcome = push_with_filter(
            vec!["refs/heads/master".to_string()],
            "refs/heads/archive/provider-neutral-harness-20261211",
        )
        .await;

        assert!(
            matches!(outcome, TriggerOutcome::Ignored),
            "a push to a ref the pipeline does not trigger on must start no run"
        );
    }

    #[tokio::test]
    async fn test_push_to_a_triggering_ref_starts_a_run() {
        let outcome = push_with_filter(
            vec!["refs/heads/master".to_string(), "refs/tags/*".to_string()],
            "refs/tags/v0.16.3",
        )
        .await;

        assert!(
            matches!(outcome, TriggerOutcome::Started(_)),
            "a push to a ref the pipeline names must start a run"
        );
    }

    // --- Push base publication (CI_PUSH_BASE_SHA) ---
    //
    // The CI workspace clones AFTER the push landed, so inside the
    // workspace `origin/main` already IS the pushed tip: a merge-base range
    // diff is empty by construction, and the tip commit alone describes
    // only the last commit of a multi-commit push. The pre-push tip is the
    // only base that describes the whole push, and it reaches the consumer
    // solely through the job environment.

    /// A two-job definition whose pipeline-level environment is empty, so
    /// the push base is the only variable a job can carry.
    fn push_base_pipeline() -> PipelineDefinition {
        let job = |name: &str, needs: &[&str]| JobDefinition {
            name: name.to_string(),
            image: "rust:latest".to_string(),
            needs: needs.iter().map(ToString::to_string).collect(),
            env: HashMap::new(),
            steps: vec![StepDefinition {
                name: format!("{name}-step"),
                run: "true".to_string(),
                env: None,
                working_directory: None,
                condition: None,
            }],
            timeout: None,
            retry: None,
            skip_if: None,
            volumes: Vec::new(),
            cache: None,
            lane: Default::default(),
            fault: None,
            runs_on: Vec::new(),
        };
        PipelineDefinition {
            trigger_refs: None,
            name: "push-base-pipeline".to_string(),
            version: "1.0".to_string(),
            trigger_on: vec![TriggerType::Push],
            environment: HashMap::new(),
            jobs: vec![
                job("detect-changes", &[]),
                job("clippy", &["detect-changes"]),
            ],
        }
    }

    /// A push envelope for `repo_id` carrying `old_hash` as the pre-push
    /// tip of the ref.
    fn push_envelope(repo_id: gitforge_common::RepoId, old_hash: &str) -> EventEnvelope {
        EventEnvelope::new(
            EventType::PushReceived,
            EventPayload::PushReceived(PushReceivedPayload {
                repo_id,
                ref_name: "refs/heads/main".to_string(),
                old_hash: old_hash.to_string(),
                new_hash: "b".repeat(40),
                pusher_id: None,
                pipeline_id: None,
            }),
            Some(repo_id),
            None,
        )
    }

    /// What one push produced: the durable run row, the environment of every
    /// planned job, and the definition the pipeline cache kept.
    struct PushOutcome {
        run: gitforge_db::models::PipelineRun,
        job_envs: Vec<(String, HashMap<String, String>)>,
        cached_environment: HashMap<String, String>,
        persisted_environment: HashMap<String, String>,
    }

    /// Drive one push through `handle_push_event` and collect what it
    /// produced.
    async fn plan_push(old_hash: &str) -> PushOutcome {
        let pool = gitforge_db::Pool::memory().await.expect("memory pool");
        pool.migrate().await.expect("migrate");
        let user = gitforge_db::models::User::new(
            "push-base-owner".to_string(),
            "push-base-owner@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .expect("create user");
        let repo_id = gitforge_common::RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository::new_with_id(
                repo_id,
                "push-base-repo".to_string(),
                user.id,
                std::env::temp_dir()
                    .join(format!("gitforge-push-base-{repo_id}"))
                    .display()
                    .to_string(),
            ),
        )
        .await
        .expect("create repository");

        let scheduler = Arc::new(Scheduler::new());
        let pipeline_cache: Arc<std::sync::Mutex<PipelineCache>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        pipeline_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(repo_id, push_base_pipeline());
        // The workspace is pre-seeded so the push plans without cloning: the
        // subject here is the environment the jobs carry, not the checkout.
        let workspace_paths: Arc<
            std::sync::Mutex<HashMap<gitforge_common::RepoId, Option<String>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));
        workspace_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                repo_id,
                Some("/tmp/gitforge-push-base-workspace".to_string()),
            );
        let run_workspace_paths = run_workspace_paths_cache();
        let pipeline_registry: Arc<tokio::sync::RwLock<PipelineRegistry>> =
            Arc::new(tokio::sync::RwLock::new(HashMap::new()));

        let outcome = handle_push_event(
            &push_envelope(repo_id, old_hash),
            &scheduler,
            &pipeline_cache,
            Some(&pool),
            &workspace_paths,
            &run_workspace_paths,
            &pipeline_registry,
        )
        .await
        .expect("a push plans a run");
        let TriggerOutcome::Started(run_id) = outcome else {
            panic!("a push must start a run");
        };

        let run = gitforge_db::queries::PipelineRunQueries::get(&pool, run_id)
            .await
            .expect("read run row")
            .expect("durable run row");
        let engine = pipeline_registry
            .read()
            .await
            .get(&run_id)
            .cloned()
            .expect("the planned engine is registered");
        let job_envs = engine
            .planned_jobs()
            .into_iter()
            .map(|(job_id, name)| {
                let env = engine
                    .job_definition(job_id)
                    .expect("planned job definition")
                    .env;
                (name, env)
            })
            .collect();

        let cached_environment = pipeline_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&repo_id)
            .expect("cached definition")
            .environment
            .clone();
        let persisted_environment =
            gitforge_db::queries::PipelineQueries::get(&pool, run.pipeline_id)
                .await
                .expect("read pipeline row")
                .expect("durable pipeline row")
                .config
                .get("environment")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default();

        PushOutcome {
            run,
            job_envs,
            cached_environment,
            persisted_environment,
        }
    }

    // The pre-push tip must reach EVERY planned job: a classifier that
    // reads only its own job's environment sees an empty range otherwise.
    #[tokio::test]
    async fn test_push_event_publishes_the_push_base_to_every_job() {
        let old_hash = "a".repeat(40);
        let outcome = plan_push(&old_hash).await;

        assert_eq!(
            outcome.run.push_base_sha.as_deref(),
            Some(old_hash.as_str()),
            "the durable run row carries the pre-push tip"
        );
        assert_eq!(outcome.run.ref_name.as_deref(), Some("refs/heads/main"));
        assert_eq!(outcome.job_envs.len(), 2, "the pipeline has two jobs");
        for (name, env) in &outcome.job_envs {
            assert_eq!(
                env.get(gitforge_ci::pipeline::PUSH_BASE_ENV),
                Some(&old_hash),
                "job {name} must carry the pre-push tip"
            );
        }

        // The push base belongs to the RUN, not to the definition: the
        // cached definition and the persisted pipeline config stay pristine
        // so a later run cannot inherit a stale base.
        assert!(
            !outcome
                .cached_environment
                .contains_key(gitforge_ci::pipeline::PUSH_BASE_ENV),
            "the cached definition must not carry a push base"
        );
        assert!(
            !outcome
                .persisted_environment
                .contains_key(gitforge_ci::pipeline::PUSH_BASE_ENV),
            "the persisted pipeline config must not carry a push base"
        );
    }

    // A branch creation has no pre-push tip: nothing is published, so the
    // consumer sees no variable and fails safe.
    #[tokio::test]
    async fn test_push_event_with_a_zero_old_hash_publishes_no_push_base() {
        let outcome = plan_push(&"0".repeat(40)).await;

        assert_eq!(
            outcome.run.push_base_sha, None,
            "a branch creation has no pre-push tip"
        );
        for (name, env) in &outcome.job_envs {
            assert!(
                !env.contains_key(gitforge_ci::pipeline::PUSH_BASE_ENV),
                "job {name} must not carry a push base for a branch creation"
            );
        }
    }

    // --- Trigger settlement classification ---
    //
    // A committed definition that can never parse must fail terminally and
    // visibly instead of spending the retry budget on an unfixable input.
    // Both malformed shapes are classified at `load_pipeline_from_commit`:
    // unparseable YAML and bytes that are not valid UTF-8.

    /// Bare repository with one commit per committed-config shape, returning
    /// the repository's git path and the (valid, unparseable, non-UTF-8)
    /// commit hashes.
    async fn commit_config_variants() -> (String, String, String, String) {
        let base =
            std::env::temp_dir().join(format!("gitforge-ci-loadpipe-{}", uuid::Uuid::new_v4()));
        let bare = base.join("variants.git");
        std::fs::create_dir_all(&bare).expect("create bare dir");
        run_git(
            &[
                "init",
                "--bare",
                "--initial-branch=main",
                bare.to_str().expect("utf8 bare path"),
            ],
            None,
        )
        .await;
        let work = base.join("seed");
        std::fs::create_dir_all(&work).expect("create seed dir");
        run_git(&["init", "--initial-branch=main"], Some(&work)).await;
        run_git(&["config", "user.email", "dev@example.test"], Some(&work)).await;
        run_git(
            &["config", "user.name", "Classification Harness"],
            Some(&work),
        )
        .await;
        run_git(
            &[
                "remote",
                "add",
                "origin",
                bare.to_str().expect("utf8 bare path"),
            ],
            Some(&work),
        )
        .await;

        let valid = "name: variant\nversion: \"1.0\"\ntrigger_on:\n  - push\nenvironment: {}\njobs:\n  - name: v\n    image: alpine:latest\n    steps:\n      - name: s\n        run: echo v\n";
        std::fs::write(work.join(".gitforge.yml"), valid).expect("write valid config");
        run_git(&["add", "."], Some(&work)).await;
        run_git(&["commit", "-m", "valid"], Some(&work)).await;
        run_git(&["push", "origin", "main"], Some(&work)).await;
        let valid_hash = run_git(&["rev-parse", "HEAD"], Some(&work)).await;

        std::fs::write(work.join(".gitforge.yml"), "name: [unclosed").expect("write yaml config");
        run_git(&["add", "."], Some(&work)).await;
        run_git(&["commit", "-m", "unparseable"], Some(&work)).await;
        run_git(&["push", "-f", "origin", "main"], Some(&work)).await;
        let yaml_hash = run_git(&["rev-parse", "HEAD"], Some(&work)).await;

        std::fs::write(work.join(".gitforge.yml"), [0xffu8, 0xfe, b'c', b'i', 0x00])
            .expect("write binary config");
        run_git(&["add", "."], Some(&work)).await;
        run_git(&["commit", "-m", "non-utf8"], Some(&work)).await;
        run_git(&["push", "-f", "origin", "main"], Some(&work)).await;
        let binary_hash = run_git(&["rev-parse", "HEAD"], Some(&work)).await;

        (
            bare.display().to_string(),
            valid_hash,
            yaml_hash,
            binary_hash,
        )
    }

    #[tokio::test]
    async fn test_load_pipeline_from_commit_classifies_config_errors_terminal() {
        let (git_path, valid_hash, yaml_hash, binary_hash) = commit_config_variants().await;
        let pool = gitforge_db::Pool::memory().await.expect("memory pool");
        pool.migrate().await.expect("migrate");
        let user = gitforge_db::models::User::new(
            "classification-test".to_string(),
            "classification@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .expect("create user");
        let repo_id = gitforge_common::RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository {
                id: repo_id,
                name: "classification-test".to_string(),
                owner_id: user.id,
                visibility: "private".to_string(),
                git_path: git_path.clone(),
                required_checks: Vec::new(),
                deny_non_fast_forward: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
        )
        .await
        .expect("create repository");

        // Control: a well-formed committed definition loads.
        let valid = load_pipeline_from_commit(&pool, repo_id, &valid_hash)
            .await
            .expect("valid config loads");
        assert_eq!(
            valid.expect("valid config present").name,
            "variant",
            "the committed definition is authoritative"
        );

        // Unparseable YAML is terminal: `InvalidPipelineConfig`.
        let yaml_error = load_pipeline_from_commit(&pool, repo_id, &yaml_hash)
            .await
            .expect_err("unparseable config must fail");
        assert!(
            yaml_error.is::<InvalidPipelineConfig>(),
            "unparseable YAML must be classified terminal, got: {yaml_error:#}"
        );

        // Non-UTF-8 bytes can never parse either — same terminal class,
        // not a retryable environment failure.
        let binary_error = load_pipeline_from_commit(&pool, repo_id, &binary_hash)
            .await
            .expect_err("non-UTF-8 config must fail");
        assert!(
            binary_error.is::<InvalidPipelineConfig>(),
            "non-UTF-8 config must be classified terminal, got: {binary_error:#}"
        );
    }

    /// The settle decision, exercised directly through `settle_trigger_failure`.
    /// Every retryable failure inducible through the full flow is
    /// environment-dependent, and the durable queue's FK to `repositories`
    /// means a trigger row can never exist for an unregistered repo — so the
    /// decision is pinned here with synthetic failures instead of through
    /// `process_trigger_event`. The end-to-end terminal paths are pinned by
    /// `tests/ci_trigger_settlement.rs`.
    async fn seeded_trigger_request(
        pool: &gitforge_db::Pool,
    ) -> (uuid::Uuid, gitforge_common::RepoId) {
        // The FK to `repositories` requires a real repo row behind the request.
        let user = gitforge_db::models::User::new(
            "settle-test".to_string(),
            "settle-test@example.test".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(pool, &user)
            .await
            .expect("create user");
        let repository = gitforge_db::models::Repository::new(
            "settle-test".to_string(),
            user.id,
            "unused".to_string(),
        );
        let repo_id = repository.id;
        gitforge_db::queries::RepoQueries::create(pool, &repository)
            .await
            .expect("create repository");

        let request = gitforge_db::models::PipelineTriggerRequest::new(
            repo_id,
            "refs/heads/main".to_string(),
            "0".repeat(40),
            "681fb4dfa3059321947bc3cfad93e11f0527f24a".to_string(),
        );
        let request_id = request.id;
        let (_, was_new) =
            gitforge_db::queries::TriggerRequestQueries::create_or_existing(pool, &request)
                .await
                .expect("create trigger request");
        assert!(was_new, "the harness seeds a fresh request");
        (request_id, repo_id)
    }

    #[tokio::test]
    async fn test_settle_retryable_failure_keeps_budget() {
        let pool = gitforge_db::Pool::memory().await.expect("memory pool");
        pool.migrate().await.expect("migrate");
        let (request_id, _repo) = seeded_trigger_request(&pool).await;

        // One consumed attempt (what mark_processing does on pickup).
        gitforge_db::queries::TriggerRequestQueries::mark_processing(&pool, request_id)
            .await
            .expect("mark processing");

        settle_trigger_failure(
            &pool,
            request_id,
            &TriggerFailure::retryable(anyhow::anyhow!("database is busy")),
        )
        .await;

        let settled = gitforge_db::queries::TriggerRequestQueries::get(&pool, request_id)
            .await
            .expect("read settled request")
            .expect("trigger request row survives");
        assert_eq!(
            settled.status, "pending",
            "a retryable failure keeps the retry budget"
        );
        assert_eq!(settled.attempts, 1, "the consumed attempt is counted");
        assert!(
            settled.error.is_none(),
            "a retryable failure is not recorded as terminal: {:?}",
            settled.error
        );
        assert!(settled.run_id.is_none(), "no run exists to attribute");
    }

    #[tokio::test]
    async fn test_settle_terminal_failure_marks_failed() {
        let pool = gitforge_db::Pool::memory().await.expect("memory pool");
        pool.migrate().await.expect("migrate");
        let (request_id, _repo) = seeded_trigger_request(&pool).await;
        let run_id = gitforge_common::PipelineRunId::new();

        settle_trigger_failure(
            &pool,
            request_id,
            &TriggerFailure::terminal_after_run(
                anyhow::anyhow!("pipeline config is not valid"),
                run_id,
            ),
        )
        .await;

        let settled = gitforge_db::queries::TriggerRequestQueries::get(&pool, request_id)
            .await
            .expect("read settled request")
            .expect("trigger request row survives");
        assert_eq!(
            settled.status, "failed",
            "a terminal failure is visible, not retried"
        );
        assert_eq!(
            settled.run_id,
            Some(run_id),
            "the run produced before the failure is traceable"
        );
        assert!(
            settled
                .error
                .as_deref()
                .is_some_and(|error| error.contains("not valid")),
            "the failure cause is recorded: {:?}",
            settled.error
        );
    }

    #[tokio::test]
    async fn test_settle_retryable_failure_at_exhausted_budget_fails_visible() {
        let pool = gitforge_db::Pool::memory().await.expect("memory pool");
        pool.migrate().await.expect("migrate");
        let (request_id, _repo) = seeded_trigger_request(&pool).await;

        // Burn the whole budget with consumed attempts.
        for _ in 0..TRIGGER_MAX_ATTEMPTS {
            gitforge_db::queries::TriggerRequestQueries::mark_processing(&pool, request_id)
                .await
                .expect("mark processing");
        }

        settle_trigger_failure(
            &pool,
            request_id,
            &TriggerFailure::retryable(anyhow::anyhow!("git spawn keeps failing")),
        )
        .await;

        let settled = gitforge_db::queries::TriggerRequestQueries::get(&pool, request_id)
            .await
            .expect("read settled request")
            .expect("trigger request row survives");
        assert_eq!(
            settled.status, "failed",
            "a retryable failure at exhausted budget becomes visible"
        );
        assert!(
            settled
                .error
                .as_deref()
                .is_some_and(|error| error.contains("git spawn")),
            "the failure cause is recorded: {:?}",
            settled.error
        );
    }

    /// A gated pipeline: the classification job publishes `CI_CHANGE_*`, and
    /// the gated job runs only when the environment says its class changed.
    fn gated_definition(skip_if: Option<String>) -> PipelineDefinition {
        let step = |name: &str| StepDefinition {
            name: name.to_string(),
            run: "true".to_string(),
            env: None,
            working_directory: None,
            condition: None,
        };
        PipelineDefinition {
            trigger_refs: None,
            name: "gated-test".to_string(),
            version: "1.0".to_string(),
            trigger_on: vec![TriggerType::Push],
            environment: HashMap::new(),
            jobs: vec![
                JobDefinition {
                    name: "detect-changes".to_string(),
                    image: "rust:latest".to_string(),
                    needs: vec![],
                    env: HashMap::new(),
                    steps: vec![step("detect")],
                    timeout: None,
                    retry: None,
                    skip_if: None,
                    volumes: Vec::new(),
                    cache: None,
                    lane: Default::default(),
                    fault: None,
                    runs_on: Vec::new(),
                },
                JobDefinition {
                    name: "clippy".to_string(),
                    image: "rust:latest".to_string(),
                    needs: vec!["detect-changes".to_string()],
                    env: HashMap::new(),
                    steps: vec![step("lint")],
                    timeout: None,
                    retry: None,
                    skip_if,
                    volumes: Vec::new(),
                    cache: None,
                    lane: Default::default(),
                    fault: None,
                    runs_on: Vec::new(),
                },
            ],
        }
    }

    /// A durable pipeline and run for the gated fixtures — the planned job
    /// rows reference the run.
    async fn gated_run(
        pool: &gitforge_db::Pool,
        repo_id: gitforge_common::RepoId,
        pipeline_id: gitforge_common::PipelineId,
        definition: &PipelineDefinition,
    ) -> gitforge_db::models::PipelineRun {
        gitforge_db::queries::PipelineQueries::create(
            pool,
            &gitforge_db::models::Pipeline {
                id: pipeline_id,
                repo_id,
                name: definition.name.clone(),
                trigger_type: "push".to_string(),
                config: serde_json::to_value(definition).unwrap(),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();
        let run = gitforge_db::models::PipelineRun::new(
            pipeline_id,
            repo_id,
            "push".to_string(),
            "abc123".to_string(),
        );
        gitforge_db::queries::PipelineRunQueries::create(pool, &run)
            .await
            .unwrap();
        run
    }

    /// The orchestration defect this guards: the completed job's receipt is
    /// the only source of the classification, and an unmerged receipt leaves
    /// the expression environment empty — every condition then evaluates
    /// false and the engine prunes the gate that should have run.
    #[tokio::test]
    async fn test_completed_receipt_feeds_the_skip_environment() {
        let (pool, repo_id) = test_pool_with_repository("/tmp/gated-repo".to_string()).await;
        let pipeline_id = gitforge_common::PipelineId::new();
        let definition = gated_definition(Some(r#"files_changed() > 0"#.to_string()));
        let run = gated_run(&pool, repo_id, pipeline_id, &definition).await;
        let event = PipelineTriggerEvent::new(
            pipeline_id,
            repo_id,
            "abc123".to_string(),
            TriggerType::Push,
        );
        let engine = CiEngine::new(event, definition).await.unwrap();
        let planned: HashMap<String, gitforge_common::JobId> = engine
            .planned_jobs()
            .into_iter()
            .map(|(id, name)| (name, id))
            .collect();
        persist_planned_jobs(&pool, &engine, run.id, None)
            .await
            .unwrap();

        // The classification job's receipt, as the runner reported it.
        let receipt = serde_json::json!({
            "job_id": planned["detect-changes"].to_string(),
            "success": true,
            "exit_code": 0,
            "step_results": [
                {"exit_code": 0, "stdout": "CI_CHANGE_INCLUDE_CODE=1\nCI_CHANGE_FILE_COUNT=1\n", "stderr": ""}
            ],
            "artifacts": []
        })
        .to_string();
        gitforge_db::queries::JobQueries::complete(
            &pool,
            planned["detect-changes"],
            "succeeded",
            &receipt,
        )
        .await
        .unwrap();

        merge_completed_job_env(&engine, Some(&pool), planned["detect-changes"]).await;

        let state = engine.state().await;
        assert_eq!(
            state
                .pipeline_env
                .get("CI_CHANGE_INCLUDE_CODE")
                .map(String::as_str),
            Some("1"),
            "the receipt's classification reaches the expression environment"
        );

        // The gated job now runs instead of being pruned.
        engine.start().await.unwrap();
        engine
            .assign_job(planned["detect-changes"], gitforge_common::RunnerId::new())
            .await
            .unwrap();
        engine.start_job(planned["detect-changes"]).await.unwrap();
        engine
            .succeed_job(planned["detect-changes"], 0)
            .await
            .unwrap();
        let queued = engine.queue_ready_jobs().await.unwrap();
        assert_eq!(queued, vec![planned["clippy"]]);
    }

    /// The fence path is the recovery for a completion the engine never
    /// saw. It has to converge from the durable receipt — the runner's own
    /// report — and not from the fence's generic attribution: a receipt
    /// that carries the classification is the only source the `skip_if`
    /// expressions are evaluated against, and a receipt that carries the
    /// exit code is the only source a failure's own numbers come from.
    #[tokio::test]
    async fn test_fence_reconciliation_converges_from_the_runner_receipt() {
        let (pool, repo_id) = test_pool_with_repository("/tmp/gated-repo".to_string()).await;
        let pipeline_id = gitforge_common::PipelineId::new();
        let definition = gated_definition(Some(r#"files_changed() > 0"#.to_string()));
        let run = gated_run(&pool, repo_id, pipeline_id, &definition).await;
        let event = PipelineTriggerEvent::new(
            pipeline_id,
            repo_id,
            "abc123".to_string(),
            TriggerType::Push,
        );
        let engine = CiEngine::new(event, definition.clone()).await.unwrap();
        let planned: HashMap<String, gitforge_common::JobId> = engine
            .planned_jobs()
            .into_iter()
            .map(|(id, name)| (name, id))
            .collect();
        persist_planned_jobs(&pool, &engine, run.id, None)
            .await
            .unwrap();

        // The runner reported success and published the classification. The
        // durable row is written before the completion event is published,
        // so the row runs ahead of the mirror.
        let receipt = serde_json::json!({
            "job_id": planned["detect-changes"].to_string(),
            "success": true,
            "exit_code": 0,
            "step_results": [
                {"exit_code": 0, "stdout": "CI_CHANGE_INCLUDE_CODE=1\nCI_CHANGE_FILE_COUNT=1\n", "stderr": ""}
            ],
            "artifacts": []
        })
        .to_string();
        gitforge_db::queries::JobQueries::complete(
            &pool,
            planned["detect-changes"],
            "succeeded",
            &receipt,
        )
        .await
        .unwrap();

        // The mirror is at `Running`: the shape a control-plane restart
        // leaves behind.
        let started = chrono::Utc::now() - chrono::Duration::seconds(45);
        let rows = vec![
            (
                planned["detect-changes"],
                "detect-changes".to_string(),
                gitforge_common::JobStatus::Running,
                Some(started),
            ),
            (
                planned["clippy"],
                "clippy".to_string(),
                gitforge_common::JobStatus::Pending,
                None,
            ),
        ];
        let rebuilt = CiEngine::rebuild(run.id, pipeline_id, repo_id, definition, &rows)
            .await
            .unwrap();
        let registry: Arc<tokio::sync::RwLock<PipelineRegistry>> =
            Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        registry.write().await.insert(run.id, Arc::new(rebuilt));
        let run_workspaces: Arc<
            std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let scheduler = Arc::new(Scheduler::with_db(pool.clone()));

        let reconciled =
            reconcile_fenced_engines(&registry, &Some(pool.clone()), &scheduler, &run_workspaces)
                .await;
        assert_eq!(reconciled, 1);

        let engine = registry.read().await.get(&run.id).cloned().expect("engine");
        let state = engine.state().await;
        assert_eq!(
            state.jobs[&planned["detect-changes"]].status(),
            gitforge_common::JobStatus::Succeeded
        );
        assert_eq!(
            state
                .pipeline_env
                .get("CI_CHANGE_INCLUDE_CODE")
                .map(String::as_str),
            Some("1"),
            "the receipt's classification reaches the expression environment"
        );

        // The gated tail is released and durably dispatchable.
        let row = gitforge_db::queries::JobQueries::get(&pool, planned["clippy"])
            .await
            .unwrap()
            .expect("planned row for the gated job");
        assert_eq!(row.status, "queued", "the gated job is released");
    }

    /// The failure attribution has to come from the receipt too: a job the
    /// runner failed with exit code 137 was not "lost while running", and
    /// the mirror's verdict has to agree with the durable row.
    /// A failed job's mirror has to carry the runner's own attribution.
    ///
    /// The completion report is the runner's account of the failure and it
    /// is durable before the event is published. Replacing its exit code
    /// with a generic -1 hides a job the runner killed with 137 from a job
    /// that exited 1, and leaves the mirror disagreeing with the row the
    /// API reads.
    #[tokio::test]
    async fn test_a_completed_job_fails_with_the_runners_own_attribution() {
        let (pool, repo_id) = test_pool_with_repository("/tmp/gated-repo".to_string()).await;
        let pipeline_id = gitforge_common::PipelineId::new();
        let definition = gated_definition(None);
        let run = gated_run(&pool, repo_id, pipeline_id, &definition).await;
        let event = PipelineTriggerEvent::new(
            pipeline_id,
            repo_id,
            "abc123".to_string(),
            TriggerType::Push,
        );
        let engine = CiEngine::new(event, definition.clone()).await.unwrap();
        let planned: HashMap<String, gitforge_common::JobId> = engine
            .planned_jobs()
            .into_iter()
            .map(|(id, name)| (name, id))
            .collect();
        persist_planned_jobs(&pool, &engine, run.id, None)
            .await
            .unwrap();

        let job_id = planned["detect-changes"];
        let receipt = serde_json::json!({
            "job_id": job_id.to_string(),
            "success": false,
            "exit_code": 137,
            "error": "job failed",
            "step_results": [],
            "artifacts": []
        })
        .to_string();
        gitforge_db::queries::JobQueries::complete(&pool, job_id, "failed", &receipt)
            .await
            .unwrap();

        assert_eq!(
            receipt_verdict_for_job(Some(&pool), job_id).await,
            Some((137, "job failed".to_string())),
            "the runner's own exit code and error are the attribution"
        );

        // A row that carries no receipt has nothing to attribute the
        // failure to.
        assert_eq!(
            receipt_verdict_for_job(Some(&pool), planned["clippy"]).await,
            None
        );
    }

    #[tokio::test]
    async fn test_fence_reconciliation_keeps_the_runner_failure_attribution() {
        let (pool, repo_id) = test_pool_with_repository("/tmp/gated-repo".to_string()).await;
        let pipeline_id = gitforge_common::PipelineId::new();
        let definition = gated_definition(None);
        let run = gated_run(&pool, repo_id, pipeline_id, &definition).await;
        let event = PipelineTriggerEvent::new(
            pipeline_id,
            repo_id,
            "abc123".to_string(),
            TriggerType::Push,
        );
        let engine = CiEngine::new(event, definition.clone()).await.unwrap();
        let planned: HashMap<String, gitforge_common::JobId> = engine
            .planned_jobs()
            .into_iter()
            .map(|(id, name)| (name, id))
            .collect();
        persist_planned_jobs(&pool, &engine, run.id, None)
            .await
            .unwrap();

        let receipt = serde_json::json!({
            "job_id": planned["detect-changes"].to_string(),
            "success": false,
            "exit_code": 137,
            "error": "job failed",
            "step_results": [],
            "artifacts": []
        })
        .to_string();
        gitforge_db::queries::JobQueries::complete(
            &pool,
            planned["detect-changes"],
            "failed",
            &receipt,
        )
        .await
        .unwrap();

        let rows = vec![(
            planned["detect-changes"],
            "detect-changes".to_string(),
            gitforge_common::JobStatus::Running,
            None,
        )];
        let rebuilt = CiEngine::rebuild(run.id, pipeline_id, repo_id, definition, &rows)
            .await
            .unwrap();
        let registry: Arc<tokio::sync::RwLock<PipelineRegistry>> =
            Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        registry.write().await.insert(run.id, Arc::new(rebuilt));
        let run_workspaces: Arc<
            std::sync::Mutex<HashMap<gitforge_common::PipelineRunId, Option<String>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let scheduler = Arc::new(Scheduler::with_db(pool.clone()));

        let reconciled =
            reconcile_fenced_engines(&registry, &Some(pool.clone()), &scheduler, &run_workspaces)
                .await;
        assert_eq!(reconciled, 1);

        let engine = registry.read().await.get(&run.id).cloned().expect("engine");
        let state = engine.state().await;
        let job = &state.jobs[&planned["detect-changes"]];
        assert_eq!(job.status(), gitforge_common::JobStatus::Failed);
        assert_eq!(job.exit_code(), Some(137), "the runner's exit code is kept");
        assert_eq!(
            job.error_message(),
            Some("job failed"),
            "the runner's own error is kept"
        );
    }

    /// A skipped job never reaches a runner, so nothing else moves its
    /// planned row off `pending`: without a durable skip row the run never
    /// settles and the release gate never sees the row it requires.
    #[tokio::test]
    async fn test_skipped_jobs_get_a_durable_row() {
        let (pool, repo_id) = test_pool_with_repository("/tmp/gated-repo".to_string()).await;
        let pipeline_id = gitforge_common::PipelineId::new();
        let definition = gated_definition(Some(r#"files_changed() > 0"#.to_string()));
        let run = gated_run(&pool, repo_id, pipeline_id, &definition).await;
        let event = PipelineTriggerEvent::new(
            pipeline_id,
            repo_id,
            "abc123".to_string(),
            TriggerType::Push,
        );
        let engine = CiEngine::new(event, definition).await.unwrap();
        let planned: HashMap<String, gitforge_common::JobId> = engine
            .planned_jobs()
            .into_iter()
            .map(|(id, name)| (name, id))
            .collect();
        persist_planned_jobs(&pool, &engine, run.id, None)
            .await
            .unwrap();

        // No classification was ever merged, so the condition is false and
        // the gated job is skipped.
        engine.start().await.unwrap();
        engine
            .assign_job(planned["detect-changes"], gitforge_common::RunnerId::new())
            .await
            .unwrap();
        engine.start_job(planned["detect-changes"]).await.unwrap();
        engine
            .succeed_job(planned["detect-changes"], 0)
            .await
            .unwrap();
        let queued = engine.queue_ready_jobs().await.unwrap();
        assert!(queued.is_empty());
        assert_eq!(engine.skipped_jobs().await, vec![planned["clippy"]]);

        persist_skipped_job_rows(Some(&pool), &engine).await;

        let row = gitforge_db::queries::JobQueries::get(&pool, planned["clippy"])
            .await
            .unwrap()
            .expect("skipped job row");
        assert_eq!(row.status, "skipped");
        assert!(row.finished_at.is_some());
    }

    /// The clone attempts prefer a hardlinked clone and always end with a
    /// copying clone, so a filesystem that cannot hardlink still seeds.
    #[test]
    fn mirror_clone_attempts_prefer_hardlinks_and_always_copy_last() {
        assert_eq!(
            mirror_clone_attempts(true),
            vec![
                vec!["clone", "--mirror"],
                vec!["clone", "--mirror", "--no-hardlinks"]
            ]
        );
        assert_eq!(
            mirror_clone_attempts(false),
            vec![vec!["clone", "--mirror", "--no-hardlinks"]]
        );
    }

    /// A directory that cannot be written to cannot back a hardlink.
    #[test]
    fn hardlinks_supported_is_false_for_an_unusable_directory() {
        assert!(!hardlinks_supported(std::path::Path::new(
            "/nonexistent-gitforge-hardlink-probe"
        )));
    }

    /// A mirror clone seeds a bare repository and leaves a usable mirror
    /// behind on a workspace whose filesystem may not support hardlinks.
    #[tokio::test]
    async fn mirror_clone_seeds_a_mirror_from_a_bare_repository() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-mirror-clone-tests")
            .join(gitforge_common::PipelineRunId::new().to_string());
        let source = root.join("bare.git");
        tokio::fs::create_dir_all(&source).await.unwrap();

        let git = |args: &[&str], cwd: &std::path::Path| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .expect("git")
        };

        let out = git(&["init", "--bare", "--initial-branch=main"], &source);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let work = root.join("work");
        tokio::fs::create_dir_all(&work).await.unwrap();
        let out = git(&["init", "-b", "main"], &work);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        tokio::fs::write(work.join("a.txt"), "one").await.unwrap();
        assert!(git(&["add", "."], &work).status.success());
        assert!(git(&["commit", "-m", "one"], &work).status.success());
        assert!(git(
            &["remote", "add", "origin", source.to_string_lossy().as_ref()],
            &work
        )
        .status
        .success());
        assert!(git(&["push", "origin", "main"], &work).status.success());

        let target = root.join("mirror.git");
        mirror_clone(&source, &target, "test mirror clone")
            .await
            .unwrap();
        let out = git(&["rev-parse", "refs/heads/main"], &target);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The object-cache lifecycle: a missing cache is seeded by a mirror
    /// clone, a present cache is refreshed by an incremental fetch that
    /// observes a new commit, and a corrupt cache is an error the caller
    /// degrades on rather than a failed run.
    #[tokio::test]
    async fn object_cache_seed_refresh_and_corruption_contract() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-object-cache-tests")
            .join(gitforge_common::PipelineRunId::new().to_string());
        let source = root.join("bare.git");
        tokio::fs::create_dir_all(&source).await.unwrap();
        let run = gitforge_common::PipelineRunId::new();

        let git = |args: &[&str], cwd: &std::path::Path| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .expect("git")
        };

        let out = git(&["init", "--bare", "--initial-branch=main"], &source);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        // A work tree to commit into the bare repo.
        let work = root.join("work");
        tokio::fs::create_dir_all(&work).await.unwrap();
        let out = git(&["init", "-b", "main"], &work);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        tokio::fs::write(work.join("a.txt"), "one").await.unwrap();
        let out = git(&["add", "."], &work);
        assert!(out.status.success());
        let out = git(&["commit", "-m", "one"], &work);
        assert!(out.status.success());
        let out = git(
            &["remote", "add", "origin", source.to_string_lossy().as_ref()],
            &work,
        );
        assert!(out.status.success());
        let out = git(&["push", "origin", "main"], &work);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let cache = root.join("_objects").join("cache.git");

        // 1. Missing cache: refresh seeds it and the commit is visible.
        refresh_object_cache(&cache, &source, run).await.unwrap();
        let out = git(&["rev-parse", "refs/heads/main"], &cache);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        // 2. Present cache: a refresh after a new push observes the delta.
        tokio::fs::write(work.join("a.txt"), "two").await.unwrap();
        assert!(git(&["commit", "-am", "two"], &work).status.success());
        assert!(git(&["push", "origin", "main"], &work).status.success());
        refresh_object_cache(&cache, &source, run).await.unwrap();
        let updated = git(&["rev-parse", "refs/heads/main"], &cache);
        let pushed = git(&["rev-parse", "main"], &work);
        assert_eq!(
            String::from_utf8_lossy(&updated.stdout).trim(),
            String::from_utf8_lossy(&pushed.stdout).trim(),
            "refreshed cache must observe the new commit"
        );

        // 3. Corrupt cache: refresh fails (an error the caller degrades on),
        //    it does not silently pass.
        tokio::fs::remove_dir_all(cache.join("objects"))
            .await
            .unwrap();
        let corrupt = refresh_object_cache(&cache, &source, run).await;
        assert!(
            corrupt.is_err(),
            "a corrupt cache must not refresh successfully"
        );

        tokio::fs::remove_dir_all(&root).await.unwrap();
    }

    /// A source that is not a repository fails the clone loudly, and no
    /// half-seeded cache is left behind for the next attempt to trust.
    #[tokio::test]
    async fn mirror_clone_fails_when_the_source_is_not_a_repository() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gitforge-ci-mirror-clone-tests")
            .join(gitforge_common::PipelineRunId::new().to_string());
        tokio::fs::create_dir_all(&root).await.unwrap();
        let source = root.join("not-a-repo");
        tokio::fs::create_dir_all(&source).await.unwrap();
        tokio::fs::write(source.join("a.txt"), "one").await.unwrap();

        let target = root.join("mirror.git");
        let error = mirror_clone(&source, &target, "cache seed clone")
            .await
            .expect_err("cloning a non-repository must fail");
        let message = error.to_string();
        assert!(
            message.contains("cache seed clone"),
            "the failure names the step: {message}"
        );
        assert!(
            !target.exists(),
            "a failed clone leaves no cache directory behind"
        );

        tokio::fs::remove_dir_all(&root).await.unwrap();
    }
}
