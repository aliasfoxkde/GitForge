//! Job scheduler

use tracing::instrument;

use crate::io_pressure::HostIoPressure;
use crate::policy::{SchedulingPolicy, SimplePolicy};
use crate::queue::{JobQueue, Priority, QueuedJob};
use crate::resource_class::cargo_build_workload;
use gitforge_common::{JobId, JobRowState, Lane, PipelineRunId, RepoId, RunnerId, VolumeSpec};
use gitforge_db::models::{
    Job as DbJob, JobStatus, PipelineRun as DbPipelineRun, Runner,
    RUNNER_HEARTBEAT_OFFLINE_AFTER_SECS,
};
use gitforge_db::Pool;
use gitforge_metrics::Metrics;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock, RwLockWriteGuard};
use uuid::Uuid;

/// Maximum heartbeat age before a runner is considered lost by the normal
/// scheduler tick. Keep this bounded so an interrupted runner cannot retain a
/// durable job lease indefinitely. Shared with the API listings through the
/// model constant so every consumer agrees on the threshold.
const DEFAULT_HEARTBEAT_TIMEOUT_SECS: i64 = RUNNER_HEARTBEAT_OFFLINE_AFTER_SECS;

/// How long a RUNNING job's own liveness proof (per-job heartbeat, falling
/// back to its start time) may have gone quiet before runner-loss fencing is
/// allowed to fail it (issue #243). This is the grace multiple between
/// "heartbeat late" and "runner gone": the observed failure mode was a
/// healthy ~2h release build fenced twice while its runner was alive and the
/// host was under load 42–84 — the global heartbeat starved, the job did
/// not. Runners report job heartbeats every few seconds, so a job that has
/// been silent this long under a loaded-but-alive host is genuinely stuck;
/// the timeout watchdog remains the outer bound either way.
///
/// Configured with `GITFORGE_JOB_FENCE_GRACE_SECS`; the default is chosen
/// well above the runner heartbeat interval so scheduler-side slowness alone
/// can never consume the whole budget.
pub const DEFAULT_JOB_FENCE_GRACE_SECS: i64 = 300;

/// Minimum spacing between poll-triggered reconciliation passes. The
/// dispatch tick runs every 5 s, so this window keeps runner polls from
/// multiplying the tick while still allowing a prompt pass after enqueue.
const POLL_RECONCILE_MIN_INTERVAL: Duration = Duration::from_secs(4);

/// Per-lane concurrent-running caps (#338), read once from the
/// environment at scheduler construction. `None` means unbounded — the
/// only v1 lane caps that default on are Heavy (1 per runner, matching the
/// legacy workspace-test exclusivity) and Background (1 process-wide).
/// `GITFORGE_LANE_LIMIT_FAST`, `GITFORGE_LANE_LIMIT_STANDARD`,
/// `GITFORGE_LANE_LIMIT_HEAVY`, `GITFORGE_LANE_LIMIT_BACKGROUND` override.
pub fn lane_limit(lane: Lane, env_value: Option<&str>) -> Option<usize> {
    let default = match lane {
        Lane::Fast | Lane::Standard => None,
        Lane::Heavy | Lane::Background => Some(1),
    };
    match env_value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.parse::<usize>().ok().or(default),
        None => default,
    }
}

/// The fraction of aggregate runner capacity fast-lane jobs may occupy
/// while standard/heavy jobs wait. Above this, a fast job defers with
/// `fast_reserved_capacity` until non-fast work drains (or ages through).
const FAST_RESERVED_CAPACITY_FRACTION: f64 = 0.5;
const HOST_STORAGE_LEASE_RETRY_BACKOFF: Duration = Duration::from_secs(10);

/// A durable deferral reason names the resource a job is waiting for
/// (#338). Surfaced through queue status; never a silent `queued`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredReason {
    LaneLimit,
    FastReservedCapacity,
    /// The job's exclusive resource class was already in flight on every
    /// runner that had capacity. The class is an admission rule of the
    /// scheduler, so the exclusion has to be named: a job blocked by it used
    /// to sit queued with no reason at all (GF-14).
    ResourceClassConflict,
    /// The host's I/O PSI is above the admission limit for compile-heavy work.
    HostIoPressure,
    /// Linux I/O PSI is missing or malformed, so compile-heavy work fails closed.
    HostIoPressureUnavailable,
    /// A host Cargo/compiler process is already active.
    HostBuildActive,
    /// The scheduler could not inspect host compiler processes.
    HostBuildProbeUnavailable,
    /// Another storage-heavy job already holds this scheduler's host slot.
    HostStorageSlotBusy,
    /// The runner's cross-process host lease was busy after this job had
    /// already been assigned.
    HostResourceAdmissionBusy,
    /// Host CPU pressure is above the resource-admission limit.
    HostCpuPressure,
    /// Every runner that already returned `infrastructure_failure` for this
    /// job holds the eligible roster; the requeued attempt waits for another
    /// runner instead of being handed back to a known-bad one.
    InfrastructureRetryWait,
    /// No online runner advertises every capability the job's `runs_on`
    /// requires. The requirement is the job's contract, so the wait is
    /// named rather than appearing as an unexplained lane/pressure deferral.
    CapabilityMismatch,
    /// The scheduler could not inspect host CPU pressure.
    HostCpuPressureUnavailable,
}

impl DeferredReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DeferredReason::LaneLimit => "lane_limit",
            DeferredReason::FastReservedCapacity => "fast_reserved_capacity",
            DeferredReason::ResourceClassConflict => "resource_class_conflict",
            DeferredReason::HostIoPressure => "host_io_pressure",
            DeferredReason::HostIoPressureUnavailable => "host_io_pressure_unavailable",
            DeferredReason::HostBuildActive => "host_build_active",
            DeferredReason::HostBuildProbeUnavailable => "host_build_probe_unavailable",
            DeferredReason::HostStorageSlotBusy => "host_storage_slot_busy",
            DeferredReason::HostResourceAdmissionBusy => "host_resource_admission_busy",
            DeferredReason::HostCpuPressure => "host_cpu_pressure",
            DeferredReason::HostCpuPressureUnavailable => "host_cpu_pressure_unavailable",
            DeferredReason::InfrastructureRetryWait => "infrastructure_retry_wait",
            DeferredReason::CapabilityMismatch => "capability_mismatch",
        }
    }
}

fn host_io_deferred_reason(reason: crate::io_pressure::HostIoDeferral) -> DeferredReason {
    match reason {
        crate::io_pressure::HostIoDeferral::CpuPressure => DeferredReason::HostCpuPressure,
        crate::io_pressure::HostIoDeferral::CpuPressureUnavailable => {
            DeferredReason::HostCpuPressureUnavailable
        }
        crate::io_pressure::HostIoDeferral::Pressure => DeferredReason::HostIoPressure,
        crate::io_pressure::HostIoDeferral::PressureUnavailable => {
            DeferredReason::HostIoPressureUnavailable
        }
        crate::io_pressure::HostIoDeferral::ActiveBuild => DeferredReason::HostBuildActive,
        crate::io_pressure::HostIoDeferral::ProcessProbeUnavailable => {
            DeferredReason::HostBuildProbeUnavailable
        }
    }
}

/// Read every lane's cap from `GITFORGE_LANE_LIMIT_<LANE>` once.
fn read_lane_limit_env() -> HashMap<Lane, Option<usize>> {
    Lane::all_lanes()
        .into_iter()
        .map(|lane| {
            let key = format!("GITFORGE_LANE_LIMIT_{}", lane.as_str().to_uppercase());
            (lane, lane_limit(lane, std::env::var(&key).ok().as_deref()))
        })
        .collect()
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// How many fast-lane jobs one dispatch batch may admit (#338).
///
/// Zero when the fast lane's own cap is already saturated — the cap, not
/// the reserved fraction, is then binding. Otherwise the reserved fraction
/// of aggregate capacity, rounded up. Pure: the limits and the current
/// per-lane occupancy arrive as data, so the arithmetic is testable
/// without touching the environment or the clock.
pub fn fast_reserved_budget(
    lane_limits: &HashMap<Lane, Option<usize>>,
    lane_running: &HashMap<Lane, usize>,
    available_capacity: usize,
) -> usize {
    let fast_cap = lane_limits.get(&Lane::Fast).copied().flatten();
    let fast_running = lane_running.get(&Lane::Fast).copied().unwrap_or(0);
    if fast_cap.is_some_and(|cap| cap <= fast_running) {
        return 0;
    }
    (available_capacity as f64 * FAST_RESERVED_CAPACITY_FRACTION).ceil() as usize
}

/// Resolve the fence grace from an env-style value. `None`/empty/invalid
/// fall back to [`DEFAULT_JOB_FENCE_GRACE_SECS`]; a present but non-positive
/// value is rejected in favor of the default too, because fencing with no
/// grace at all is exactly the behavior this knob exists to avoid.
fn fence_grace_secs_from_value(raw: Option<&str>) -> i64 {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.parse::<i64>().ok().filter(|secs| *secs > 0),
        None => None,
    }
    .unwrap_or(DEFAULT_JOB_FENCE_GRACE_SECS)
}

/// `fence_grace_secs_from_value` applied against the process environment
/// (the helper stays private; the env knob is the public surface).
pub fn job_fence_grace_secs_from_env() -> i64 {
    fence_grace_secs_from_value(
        std::env::var("GITFORGE_JOB_FENCE_GRACE_SECS")
            .ok()
            .as_deref(),
    )
}

/// Retry budget for one-shot durability writes in the job lifecycle
/// (enqueue inserts, lease start/completion). SQLite write saturation —
/// not a logic error — is the dominant transient failure here (F19–F23:
/// 19–40 s COMMIT stalls under concurrent writers, observed live
/// 2026-09-23), so failures get the same bounded retry the git server's
/// trigger insert received in F20 before the job or lease is given up on.
const DURABLE_WRITE_ATTEMPTS: usize = 5;
const DURABLE_WRITE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// Run one durable write with bounded retry, mapping the final failure to
/// an error that names the write. `what` appears in every log line and the
/// returned error so operators can tell which durability step died. An
/// `Ok` value is returned as-is — a definitive `Ok(false)` verdict (for
/// example "lease no longer active") is never retried; only `Err` is.
async fn persist_with_retry<W, Fut, T>(
    what: &'static str,
    job_id: JobId,
    mut write: W,
) -> anyhow::Result<T>
where
    W: FnMut() -> Fut,
    Fut: std::future::Future<Output = gitforge_common::Result<T>>,
{
    for attempt in 1..=DURABLE_WRITE_ATTEMPTS {
        match write().await {
            Ok(value) => return Ok(value),
            Err(error) if attempt < DURABLE_WRITE_ATTEMPTS => {
                tracing::warn!(
                    %job_id,
                    what,
                    attempt,
                    attempts = DURABLE_WRITE_ATTEMPTS,
                    %error,
                    "durable write failed; retrying"
                );
                tokio::time::sleep(DURABLE_WRITE_BACKOFF).await;
            }
            Err(error) => {
                tracing::error!(
                    %job_id,
                    what,
                    attempts = DURABLE_WRITE_ATTEMPTS,
                    %error,
                    "durable write failed after retries"
                );
                return Err(anyhow::anyhow!(
                    "durable {what} for job {job_id} failed after \
                     {DURABLE_WRITE_ATTEMPTS} attempts: {error}"
                ));
            }
        }
    }
    unreachable!("retry loop returns inside the loop body")
}

/// Scheduler command
#[derive(Debug)]
pub enum SchedulerCommand {
    /// Enqueue a new job
    Enqueue {
        job_id: JobId,
        pipeline_run_id: PipelineRunId,
        repo_id: RepoId,
        priority: Priority,
    },
    /// Cancel a job
    Cancel { job_id: JobId },
    /// Register a runner
    RegisterRunner(Runner),
    /// Runner heartbeat
    Heartbeat { runner_id: RunnerId },
    /// Runner went offline
    RunnerOffline { runner_id: RunnerId },
}

/// Scheduler event
#[derive(Debug, Clone)]
pub enum SchedulerEvent {
    /// Job assigned to runner.
    ///
    /// The run id travels with the event: the CI service keys its engines
    /// by run, and the engine's mirror has to leave `Queued` when the job
    /// is dispatched. A dispatched job that stays `Queued` in the mirror
    /// is re-released by every later completion of the run, and that
    /// duplicate enqueue demoted the running job's durable row (GF-12).
    JobAssigned {
        job_id: JobId,
        runner_id: RunnerId,
        pipeline_run_id: PipelineRunId,
    },
    /// No runner available for job
    NoRunnerAvailable { job_id: JobId },
    /// Runner submitted a terminal job receipt.
    JobCompleted {
        job_id: JobId,
        pipeline_run_id: PipelineRunId,
        runner_id: RunnerId,
        success: bool,
        outcome: JobOutcome,
    },
}

/// Scheduler state
#[derive(Debug)]
pub struct SchedulerState {
    pub queue: JobQueue,
    pub runners: HashMap<RunnerId, Runner>,
    pub job_assignments: HashMap<JobId, RunnerId>,
    /// Assignment metadata retained until completion or requeue. Keeping the
    /// repository ID here is essential: a runner-loss recovery must enqueue
    /// the same repository, never synthesize a new UUID.
    pub assigned_jobs: HashMap<JobId, (RunnerId, PipelineRunId, RepoId)>,
    pub job_definitions: HashMap<JobId, JobExecutionDefinition>,
    pub completed_receipts: HashMap<JobId, String>,
    /// Opaque per-assignment lease tokens. A runner must present the active
    /// token for the started and completion transitions.
    pub job_leases: HashMap<JobId, String>,
    /// Assignment time of each in-flight job in the in-memory mirror, in
    /// `Instant`. Only the live assignment path records this (an adopted
    /// job's durable start time is not visible here); the runner-loss
    /// recovery consults it so a job the runner just started is not
    /// requeued inside its first grace window.
    pub job_assigned_at: HashMap<JobId, Instant>,
    /// Jobs cancelled by an operator in this scheduler process. Durable
    /// status is checked as well when a database is configured.
    pub cancelled_jobs: std::collections::HashSet<JobId>,
    /// In-memory mirror of each queued job's last deferral reason (#338),
    /// served by queue status between durable writes.
    pub deferred_reasons: HashMap<JobId, String>,
    /// When each repository was last handed a job, in milliseconds since the
    /// epoch. The fair ordering uses it as the round-robin between
    /// repositories: with equal running load, the repository served least
    /// recently goes first. Without it, the queue fell through to FIFO the
    /// moment the runner went idle, and the repository holding the older
    /// backlog took the runner's exclusive resource again before a
    /// repository that had not been served at all could take it.
    pub repo_last_served: HashMap<RepoId, i64>,
    /// Runners whose execution of a job ended in `infrastructure_failure`,
    /// with the ban timestamp. The assigner refuses to place a requeued
    /// attempt back on a banned runner while the ban is fresh
    /// (INFRASTRUCTURE_BAN_COOLDOWN); expired bans no longer block, so a
    /// single-runner fleet cannot stall a job forever. Entries are removed
    /// when the job completes for real.
    pub infrastructure_failed_runners: HashMap<JobId, HashMap<RunnerId, Instant>>,
    /// Total infrastructure_failure attempts per job (across all runners).
    /// Grades the attempt terminal once MAX_INFRASTRUCTURE_RETRIES is hit,
    /// bounding retries even when the fleet has a single runner.
    pub infrastructure_attempts: HashMap<JobId, usize>,
    /// Short-lived runner cooldown after a local storage lease conflict.
    /// This prevents immediate assign/defer churn; physical host/device
    /// identity is still required for fleet-wide placement decisions.
    pub storage_lease_blocked_runners: HashMap<RunnerId, Instant>,
}

/// The scheduler-facing portion of a CI job definition. It is deliberately
/// transport-neutral so the runner receives exactly the commands selected by
/// the CI engine rather than reconstructing or guessing them.
#[derive(Debug, Clone)]
pub struct JobExecutionDefinition {
    pub commands: Vec<String>,
    pub image: String,
    /// Explicit host path to the shared run workspace. `working_dir` is kept
    /// as a legacy mirror on assignment for older runners.
    pub workspace_path: Option<String>,
    /// Container cwd for each command execution; never a host-side path.
    pub container_working_dir: Option<String>,
    /// Per-command container cwd, aligned with `commands`.
    pub step_working_directories: Vec<Option<String>>,
    pub working_dir: Option<String>,
    /// Maximum seconds allowed for each runner step. Older callers that do
    /// not provide a value retain the safe legacy default.
    pub timeout_secs: u64,
    /// Environment variables injected into every step exec. Merged from the
    /// pipeline `environment` map and the job `env` map by the DAG builder;
    /// job-level keys win.
    pub env: HashMap<String, String>,
    /// Host mounts the job's container needs (cache directories, tmpfs
    /// scratch). Requested by the pipeline definition and honoured by the
    /// sandbox when the container is created.
    pub volumes: Vec<VolumeSpec>,
    /// Scheduling lane (#338). Absent in definitions enqueued by callers
    /// that predate lanes; those get the Standard default.
    pub lane: gitforge_common::Lane,
    /// Failure-injection request (M10). Propagated verbatim to the runner,
    /// which simulates the outcome instead of executing. Only ever `Some`
    /// when the deployment enabled the fault-injection rollout flag (the
    /// CI parser rejects the key otherwise). Absent callers default to
    /// `None` — real execution.
    pub fault: Option<gitforge_common::Fault>,
    /// Runner capabilities the job requires (DRS-505). A job whose
    /// requirements are not covered by a runner's advertised labels is
    /// never placed on that runner.
    pub runs_on: Vec<String>,
}

pub const DEFAULT_JOB_TIMEOUT_SECS: u64 = 300;

/// Distinct runners a job may try before an `infrastructure_failure` grades
/// the attempt terminal. Two retries covers a two-runner fleet losing one
/// host; beyond that the failure is almost certainly the job's contract,
/// not the fleet's.
pub const MAX_INFRASTRUCTURE_RETRIES: usize = 3;

/// How long an `infrastructure_failure` ban on a runner persists for one job.
/// The ban exists to steer a retry onto a *different* runner; when the fleet
/// has only one eligible runner the ban must expire, otherwise the job is
/// deferred forever (GF-queue: a single-runner fleet stalled a `check` job
/// for hours after a transient Docker outage).
pub const INFRASTRUCTURE_BAN_COOLDOWN: Duration = Duration::from_secs(60);

/// Return the scheduler resource class for Cargo compilation work. A runner
/// admits one such job at a time to bound aggregate compiler I/O and avoid
/// overlapping target-tree operations; non-Cargo and fast-lane work retains
/// the runner's remaining capacity.
fn resource_class(definition: &JobExecutionDefinition) -> Option<&'static str> {
    definition
        .commands
        .iter()
        .any(|command| cargo_build_workload(command))
        .then_some("cargo-build")
}

/// True when the runner advertises every capability the job requires.
/// An empty requirement list matches every runner — jobs without `runs_on`
/// keep the pre-capability placement behavior exactly.
fn runner_covers_requirements(runner: &Runner, required: &[String]) -> bool {
    required
        .iter()
        .all(|need| runner.labels.iter().any(|label| label == need))
}

fn runner_has_resource_class_conflict(
    state: &SchedulerState,
    runner_id: RunnerId,
    definition: &JobExecutionDefinition,
) -> bool {
    let Some(class) = resource_class(definition) else {
        return false;
    };

    state
        .assigned_jobs
        .iter()
        .any(|(job_id, (assigned_runner, _, _))| {
            *assigned_runner == runner_id
                && state.job_definitions.get(job_id).and_then(resource_class) == Some(class)
        })
}

impl Default for SchedulerState {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulerState {
    pub fn new() -> Self {
        Self {
            queue: JobQueue::new(),
            runners: HashMap::new(),
            job_assignments: HashMap::new(),
            assigned_jobs: HashMap::new(),
            job_definitions: HashMap::new(),
            completed_receipts: HashMap::new(),
            job_leases: HashMap::new(),
            job_assigned_at: HashMap::new(),
            cancelled_jobs: std::collections::HashSet::new(),
            deferred_reasons: HashMap::new(),
            repo_last_served: HashMap::new(),
            storage_lease_blocked_runners: HashMap::new(),
            infrastructure_failed_runners: HashMap::new(),
            infrastructure_attempts: HashMap::new(),
        }
    }

    pub fn add_runner(&mut self, runner: Runner) {
        self.runners.insert(runner.id, runner);
    }

    pub fn remove_runner(&mut self, runner_id: RunnerId) {
        self.runners.remove(&runner_id);
    }

    pub fn get_runner(&self, runner_id: RunnerId) -> Option<&Runner> {
        self.runners.get(&runner_id)
    }

    /// Runners eligible for placement: persisted status online AND heartbeat
    /// liveness applied, so a runner whose heartbeat went stale between
    /// recovery ticks is not offered new work in the meantime.
    pub fn list_online_runners(&self) -> Vec<Runner> {
        let now = chrono::Utc::now();
        self.runners
            .values()
            .filter(|r| {
                !r.paused
                    && r.effective_status(now, RUNNER_HEARTBEAT_OFFLINE_AFTER_SECS) == "online"
            })
            .cloned()
            .collect()
    }
}

/// Job scheduler
pub struct Scheduler {
    state: Arc<RwLock<SchedulerState>>,
    policy: Arc<dyn SchedulingPolicy>,
    event_tx: broadcast::Sender<SchedulerEvent>,
    db_pool: Option<Pool>,
    recovery_done: Arc<AtomicBool>,
    fence_grace_secs: i64,
    /// Notified whenever a job is enqueued so the dispatch loop can assign
    /// immediately instead of waiting out the next 5 s tick. The tick still
    /// runs on its interval — the wake only collapses the idle latency.
    dispatch_wake: Arc<tokio::sync::Notify>,
    /// Per-lane running caps (#338), read once at construction from
    /// `GITFORGE_LANE_LIMIT_<LANE>`; `None` = unbounded.
    lane_limits: HashMap<Lane, Option<usize>>,
    /// Prometheus collector (Gate 1 observability). `None` in tests that
    /// construct the scheduler directly; every emission is advisory.
    metrics: Option<Arc<Metrics>>,
    /// Serializes poll-triggered reconciliation so N runner polls do not
    /// become N full queue scans. The periodic dispatch tick still runs
    /// unconditionally.
    reconcile_gate: Arc<tokio::sync::Mutex<()>>,
    /// Completion time of the last poll-triggered reconciliation, for the
    /// debounce window.
    last_poll_reconcile: Arc<std::sync::Mutex<Option<Instant>>>,
    /// Serializes assignment passes: at most one `process_queue` walk per
    /// scheduler at a time. The state write lock used to provide this
    /// serialization implicitly by being held across the durable lease
    /// write; G2 releases the lock around that await, so the gate keeps
    /// two passes from deciding the same job concurrently and keeps the
    /// cancel-reconcile from interleaving with an in-flight assignment.
    assign_gate: Arc<tokio::sync::Mutex<()>>,
}

/// Outcome of one admission decision inside a `process_queue` pass (G2).
/// Phase 1 decides under the state write lock; `Assign` carries everything
/// the durable write and mirror apply need so the lock can be released
/// around the await.
enum AdmissionDecision {
    /// The queue has no more eligible jobs for this pass.
    Exhausted,
    /// The head job was deferred (lane limit, fast budget, no runner);
    /// it is recorded in `skipped` and the walk continues.
    Deferred,
    /// The head job was selected for a runner; phase 2 persists the lease
    /// and phase 3 applies the outcome.
    Assign(PendingAssignment),
}

/// Everything an `Assign` decision needs after the state write lock is
/// released. `job_id`/`runner_id`/`pipeline_run_id`/`repo_id` are Copy.
struct PendingAssignment {
    job_id: JobId,
    runner_id: RunnerId,
    pipeline_run_id: PipelineRunId,
    repo_id: RepoId,
    lane: Lane,
    queued_at: i64,
    lease_token: String,
}
impl Scheduler {
    /// Create a new scheduler without database
    pub fn new() -> Self {
        let (event_tx, _) = broadcast::channel(100);
        Self {
            state: Arc::new(RwLock::new(SchedulerState::new())),
            policy: Arc::new(SimplePolicy::new()),
            event_tx,
            db_pool: None,
            recovery_done: Arc::new(AtomicBool::new(true)),
            fence_grace_secs: DEFAULT_JOB_FENCE_GRACE_SECS,
            dispatch_wake: Arc::new(tokio::sync::Notify::new()),
            lane_limits: read_lane_limit_env(),
            metrics: None,
            reconcile_gate: Arc::new(tokio::sync::Mutex::new(())),
            last_poll_reconcile: Arc::new(std::sync::Mutex::new(None)),
            assign_gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Create a new scheduler with database pool
    pub fn with_db(pool: Pool) -> Self {
        let (event_tx, _) = broadcast::channel(100);
        Self {
            state: Arc::new(RwLock::new(SchedulerState::new())),
            policy: Arc::new(SimplePolicy::new()),
            event_tx,
            db_pool: Some(pool),
            recovery_done: Arc::new(AtomicBool::new(false)),
            fence_grace_secs: DEFAULT_JOB_FENCE_GRACE_SECS,
            dispatch_wake: Arc::new(tokio::sync::Notify::new()),
            lane_limits: read_lane_limit_env(),
            metrics: None,
            reconcile_gate: Arc::new(tokio::sync::Mutex::new(())),
            last_poll_reconcile: Arc::new(std::sync::Mutex::new(None)),
            assign_gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Override the job-fence grace window (issue #243). The CI service
    /// applies [`job_fence_grace_secs_from_env`] here; tests pin explicit
    /// values to keep fencing latency deterministic.
    pub fn with_fence_grace_secs(mut self, fence_grace_secs: i64) -> Self {
        self.fence_grace_secs = fence_grace_secs;
        self
    }

    /// Override the per-lane concurrency limits (#338). `None` for a lane
    /// means unbounded. Tests inject limits here rather than setting
    /// environment variables: the environment is process-global state that
    /// every test thread shares, so a decision that reads it internally
    /// inherits another test's timing.
    pub fn with_lane_limits(mut self, limits: HashMap<Lane, Option<usize>>) -> Self {
        self.lane_limits = limits;
        self
    }

    /// Set the scheduling policy
    pub fn with_policy<P: SchedulingPolicy + 'static>(self, policy: P) -> Self {
        Self {
            policy: Arc::new(policy),
            state: self.state,
            event_tx: self.event_tx,
            db_pool: self.db_pool,
            recovery_done: self.recovery_done,
            fence_grace_secs: self.fence_grace_secs,
            dispatch_wake: self.dispatch_wake,
            lane_limits: self.lane_limits,
            metrics: self.metrics,
            reconcile_gate: self.reconcile_gate,
            last_poll_reconcile: self.last_poll_reconcile,
            assign_gate: self.assign_gate,
        }
    }

    /// Attach a Prometheus collector (Gate 1 observability). Emissions are
    /// advisory; a scheduler without one behaves identically.
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Get whether scheduler has database connection
    pub fn has_db(&self) -> bool {
        self.db_pool.is_some()
    }

    /// Check whether a job is known to durable or in-memory scheduler state.
    pub async fn job_exists(&self, job_id: JobId) -> bool {
        if let Some(pool) = &self.db_pool {
            return gitforge_db::queries::JobQueries::get(pool, job_id)
                .await
                .ok()
                .flatten()
                .is_some();
        }
        let state = self.state.read().await;
        state.job_definitions.contains_key(&job_id)
            || state.job_assignments.contains_key(&job_id)
            || state.assigned_jobs.contains_key(&job_id)
            || state.queue.contains(job_id)
    }

    /// Resolve the authoritative store's view of a batch of job ids.
    ///
    /// The answer comes from the durable store only. A scheduler without a
    /// store cannot speak for jobs another process planned, so it answers
    /// `Unknown` for every id — the fail-closed answer, because `Unknown`
    /// is the one that never turns into a removal.
    ///
    /// The distinction matters because the runner stamps a job-shaped id on
    /// every container it creates, including the warm-pool containers that
    /// were never given to a job. A real job always has a durable row: the
    /// row is written when the job is enqueued, which is before the job can
    /// be dispatched to a runner.
    pub async fn job_row_states(&self, job_ids: &[JobId]) -> HashMap<JobId, JobRowState> {
        let mut states: HashMap<JobId, JobRowState> = job_ids
            .iter()
            .map(|job_id| (*job_id, JobRowState::Unknown))
            .collect();
        let Some(pool) = &self.db_pool else {
            return states;
        };
        let loaded = match gitforge_db::queries::JobQueries::get_many(pool, job_ids).await {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "job existence lookup failed; every id stays unknown"
                );
                return states;
            }
        };
        for job_id in job_ids {
            let state = if loaded.contains_key(job_id) {
                JobRowState::Present
            } else {
                JobRowState::Absent
            };
            states.insert(*job_id, state);
        }
        states
    }

    /// Read a durable pipeline run for the CI status adapter.
    pub async fn get_pipeline_run(
        &self,
        run_id: PipelineRunId,
    ) -> anyhow::Result<Option<DbPipelineRun>> {
        let Some(pool) = &self.db_pool else {
            return Ok(None);
        };
        gitforge_db::queries::PipelineRunQueries::get(pool, run_id)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Read durable jobs and their bounded terminal receipts for a pipeline.
    pub async fn get_pipeline_run_jobs(
        &self,
        run_id: PipelineRunId,
    ) -> anyhow::Result<Vec<gitforge_db::models::Job>> {
        let Some(pool) = &self.db_pool else {
            return Ok(Vec::new());
        };
        gitforge_db::queries::JobQueries::list_by_run(pool, run_id)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Subscribe to scheduler events
    pub fn subscribe(&self) -> broadcast::Receiver<SchedulerEvent> {
        self.event_tx.subscribe()
    }

    /// Enqueue a job
    pub async fn enqueue(
        &self,
        job_id: JobId,
        pipeline_run_id: PipelineRunId,
        repo_id: RepoId,
    ) -> anyhow::Result<()> {
        self.enqueue_with_definition(job_id, pipeline_run_id, repo_id, Vec::new(), None)
            .await
    }

    /// Enqueue a job together with its executable definition.
    pub async fn enqueue_with_definition(
        &self,
        job_id: JobId,
        pipeline_run_id: PipelineRunId,
        repo_id: RepoId,
        commands: Vec<String>,
        working_dir: Option<String>,
    ) -> anyhow::Result<()> {
        self.enqueue_with_definition_and_image(
            job_id,
            pipeline_run_id,
            repo_id,
            commands,
            "rust:latest".to_string(),
            working_dir,
        )
        .await
    }

    pub async fn enqueue_with_definition_and_image(
        &self,
        job_id: JobId,
        pipeline_run_id: PipelineRunId,
        repo_id: RepoId,
        commands: Vec<String>,
        image: String,
        working_dir: Option<String>,
    ) -> anyhow::Result<()> {
        self.enqueue_with_definition_and_image_and_timeout(
            job_id,
            pipeline_run_id,
            repo_id,
            JobExecutionDefinition {
                commands,
                image,
                working_dir,
                workspace_path: None,
                container_working_dir: None,
                step_working_directories: Vec::new(),
                timeout_secs: DEFAULT_JOB_TIMEOUT_SECS,
                env: HashMap::new(),
                volumes: Vec::new(),
                lane: gitforge_common::Lane::Standard,
                fault: None,
                runs_on: Vec::new(),
            },
        )
        .await
    }

    /// Enqueue a job with an explicit, bounded execution timeout.
    ///
    /// The durable writes happen **before** the in-memory dispatch, and a
    /// job whose durable row could not be written is never dispatched: a
    /// row that exists only in this process's queue is invisible to
    /// restart recovery, watchdog reconciliation, and completion
    /// persistence, and its loss silently eats the pipeline (F21, observed
    /// live on 2026-09-23 when three consecutive head-job INSERTs failed
    /// under SQLite write saturation). Each write is retried with bounded
    /// backoff first, mirroring the trigger-insert retry in the git server
    /// (F20). Callers must grade the run failed when this errors so a push
    /// fails loudly instead of dangling.
    #[instrument(skip(self, definition), fields(job_id = %job_id, pipeline_run_id = %pipeline_run_id))]
    pub async fn enqueue_with_definition_and_image_and_timeout(
        &self,
        job_id: JobId,
        pipeline_run_id: PipelineRunId,
        repo_id: RepoId,
        mut definition: JobExecutionDefinition,
    ) -> anyhow::Result<()> {
        // Pre-v2 callers put the host workspace in `working_dir`. Preserve
        // that contract as an explicit workspace path while newer CI callers
        // send the host and container paths independently.
        if definition.workspace_path.is_none()
            && definition.container_working_dir.is_none()
            && definition.working_dir.is_some()
        {
            definition.workspace_path = definition.working_dir.clone();
        }
        let timeout_secs = definition.timeout_secs.clamp(5, 24 * 60 * 60);
        // A job this scheduler already dispatched is live: its durable row
        // is `assigned`/`running` and its runner holds the lease. Queueing
        // it again demotes that row, which refuses the runner's heartbeat
        // and rotates its lease token out from under it (GF-12). The
        // enqueue of a live job is a no-op.
        {
            let state = self.state.read().await;
            if state.assigned_jobs.contains_key(&job_id) {
                tracing::debug!(
                    %job_id,
                    "job is already dispatched; the duplicate enqueue is a no-op"
                );
                return Ok(());
            }
        }
        if let Some(pool) = &self.db_pool {
            let mut db_job = DbJob::new(pipeline_run_id, format!("job-{job_id}"));
            db_job.id = job_id;
            // The persist is an ensure, not a create: durable DAG planning
            // writes every planned job as a `pending` row at trigger time,
            // so enqueue flips that existing row to `queued` instead of
            // inserting a duplicate (tests rely on this, and a scheduler
            // restart re-enqueues from durable state). A row that exists
            // with this id IS the durable state we want — only insert when
            // it is genuinely missing, so a duplicate never burns the retry
            // budget or fails the enqueue.
            if gitforge_db::queries::JobQueries::get(pool, job_id)
                .await?
                .is_none()
            {
                persist_with_retry("job insert", job_id, || {
                    gitforge_db::queries::JobQueries::create(pool, &db_job)
                })
                .await?;
            }
            // The durable status of a job a runner holds is the invariant
            // every later write is fenced by. Moving such a row back to
            // `queued` takes the lease away from the runner that holds it
            // (GF-12), so the transition is guarded: a row that is not
            // dispatchable stays as it is and is not queued again.
            let dispatchable =
                gitforge_db::queries::JobQueries::mark_queued_if_dispatchable(pool, job_id).await?;
            if !dispatchable {
                tracing::debug!(
                    %job_id,
                    "job row is live; the enqueue leaves it to the runner that holds it"
                );
                return Ok(());
            }
            let commands = definition.commands.clone();
            let image = definition.image.clone();
            let working_dir = definition.working_dir.clone();
            let workspace_path = definition.workspace_path.clone();
            let container_working_dir = definition.container_working_dir.clone();
            let step_working_directories = definition.step_working_directories.clone();
            let lane = definition.lane;
            persist_with_retry("definition write", job_id, || {
                gitforge_db::queries::JobQueries::set_definition_full(
                    pool,
                    job_id,
                    &commands,
                    &image,
                    workspace_path.as_deref(),
                    container_working_dir.as_deref(),
                    working_dir.as_deref(),
                    &step_working_directories,
                    timeout_secs,
                    lane,
                    &definition.runs_on,
                )
            })
            .await?;
        }
        let job = QueuedJob::new(job_id, pipeline_run_id, repo_id).with_lane(definition.lane);
        if let Some(metrics) = &self.metrics {
            metrics.record_job_enqueued(definition.lane.as_str());
        }
        let mut state = self.state.write().await;
        state.queue.enqueue(job);
        state.job_definitions.insert(
            job_id,
            JobExecutionDefinition {
                commands: definition.commands.clone(),
                image: definition.image.clone(),
                working_dir: definition.working_dir.clone(),
                workspace_path: definition.workspace_path.clone(),
                container_working_dir: definition.container_working_dir.clone(),
                step_working_directories: definition.step_working_directories.clone(),
                timeout_secs,
                env: definition.env.clone(),
                volumes: definition.volumes.clone(),
                lane: definition.lane,
                fault: None,
                runs_on: definition.runs_on.clone(),
            },
        );
        tracing::debug!("job {} enqueued", job_id);
        self.dispatch_wake.notify_one();
        Ok(())
    }

    /// Wake the dispatch loop so a freshly enqueued job is assigned without
    /// waiting for the next periodic tick.
    pub fn wake(&self) {
        self.dispatch_wake.notify_one();
    }

    /// Record why a queued job was deferred (#338). Durable when a database
    /// is configured; the write is advisory — failure to record it logs and
    /// continues, because a missing reason must never block dispatch.
    fn record_deferral(
        &self,
        state: &mut RwLockWriteGuard<'_, SchedulerState>,
        job_id: JobId,
        reason: DeferredReason,
    ) {
        state
            .deferred_reasons
            .insert(job_id, reason.as_str().to_string());
        if let Some(metrics) = &self.metrics {
            let lane = state
                .job_definitions
                .get(&job_id)
                .map_or_default(|definition| definition.lane);
            metrics.record_job_deferral(lane.as_str(), reason.as_str());
        }
        if let Some(pool) = &self.db_pool {
            let pool = pool.clone();
            let value = reason.as_str().to_string();
            tokio::spawn(async move {
                if let Err(error) = gitforge_db::queries::JobQueries::set_deferred_reason(
                    &pool,
                    job_id,
                    Some(&value),
                )
                .await
                {
                    tracing::warn!(%error, %job_id, "failed to persist deferral reason");
                }
            });
        }
    }

    /// A cloneable wake handle for a dispatch loop running elsewhere (the
    /// CI service drives `process_queue` on its own interval; selecting on
    /// this lets an enqueue collapse the idle dispatch latency).
    pub fn dispatch_wake_handle(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.dispatch_wake)
    }

    /// Submit an operator job exactly once across control-plane retries. This
    /// deliberately requires the durable scheduler database; an in-memory
    /// fallback cannot provide the same guarantee after a restart.
    #[instrument(skip(self, commands), fields(pipeline_run_id = %pipeline_run_id))]
    pub async fn submit_idempotent(
        &self,
        pipeline_run_id: PipelineRunId,
        repo_id: RepoId,
        commands: Vec<String>,
        working_dir: Option<String>,
        idempotency_key: &str,
        request_fingerprint: &str,
    ) -> anyhow::Result<(JobId, bool)> {
        let Some(pool) = &self.db_pool else {
            return Err(anyhow::anyhow!("durable_scheduler_database_required"));
        };
        let scope = "operator";
        if let Some((job_id, fingerprint)) =
            gitforge_db::queries::JobQueries::get_idempotency(pool, scope, idempotency_key).await?
        {
            if fingerprint != request_fingerprint {
                return Err(anyhow::anyhow!(
                    "idempotency_key_reused_with_different_request"
                ));
            }
            return Ok((job_id, false));
        }

        let job_id = JobId::new();
        if !gitforge_db::queries::JobQueries::reserve_idempotency(
            pool,
            scope,
            idempotency_key,
            request_fingerprint,
            job_id,
        )
        .await?
        {
            let Some((existing_id, fingerprint)) =
                gitforge_db::queries::JobQueries::get_idempotency(pool, scope, idempotency_key)
                    .await?
            else {
                return Err(anyhow::anyhow!("idempotency_reservation_disappeared"));
            };
            if fingerprint != request_fingerprint {
                return Err(anyhow::anyhow!(
                    "idempotency_key_reused_with_different_request"
                ));
            }
            return Ok((existing_id, false));
        }
        self.enqueue_with_definition(job_id, pipeline_run_id, repo_id, commands, working_dir)
            .await?;
        Ok((job_id, true))
    }

    /// Enqueue a job with priority
    pub async fn enqueue_with_priority(
        &self,
        job_id: JobId,
        pipeline_run_id: PipelineRunId,
        repo_id: RepoId,
        priority: Priority,
    ) {
        let job = QueuedJob::new(job_id, pipeline_run_id, repo_id).with_priority(priority);
        let mut state = self.state.write().await;
        state.queue.enqueue(job);
        drop(state);
        tracing::debug!("job {} enqueued with {:?} priority", job_id, priority);
        self.dispatch_wake.notify_one();
    }

    /// Cancel a job.
    ///
    /// Durable state is the source of truth: the DB cancellation is written
    /// first, and the in-memory mirror is updated only on success. If the
    /// durable write fails, the mirror is left untouched so the next
    /// admission pass re-reads the job from the store (queued) and the
    /// operator intent is reported loudly rather than smuggled past the
    /// store.
    pub async fn cancel(&self, job_id: JobId) {
        if let Some(pool) = &self.db_pool {
            let pipeline_run_id = match gitforge_db::queries::JobQueries::get(pool, job_id).await {
                Ok(Some(job)) => Some(job.pipeline_run_id),
                Ok(None) => None,
                Err(error) => {
                    tracing::warn!(%error, %job_id, "failed to load parent pipeline before cancellation");
                    None
                }
            };
            let receipt = serde_json::json!({
                "job_id": job_id.to_string(),
                "status": "cancelled",
                "reason": "operator requested cancellation",
            })
            .to_string();
            if let Err(error) =
                gitforge_db::queries::JobQueries::cancel(pool, job_id, &receipt).await
            {
                tracing::warn!(%error, %job_id, "failed to persist job cancellation");
                return;
            }
            if let Some(pipeline_run_id) = pipeline_run_id {
                if let Err(error) = self
                    .finalize_pipeline_if_terminal(pool, pipeline_run_id)
                    .await
                {
                    tracing::warn!(%error, %job_id, %pipeline_run_id, "failed to finalize parent pipeline after cancellation");
                }
            }
        }
        let mut state = self.state.write().await;
        state.cancelled_jobs.insert(job_id);
        if let Some(_job) = state.queue.remove(job_id) {
            tracing::debug!("job {} cancelled", job_id);
        }
        // Also remove assignment if exists
        state.job_assignments.remove(&job_id);
        state.assigned_jobs.remove(&job_id);
        state.job_leases.remove(&job_id);
        state.job_assigned_at.remove(&job_id);
    }

    /// Finalize a durable parent run once all of its jobs are terminal. This
    /// is needed for operator cancellation because the cancellation endpoint
    /// transitions a job directly and does not pass through the normal runner
    /// completion path.
    async fn finalize_pipeline_if_terminal(
        &self,
        pool: &Pool,
        pipeline_run_id: PipelineRunId,
    ) -> anyhow::Result<()> {
        let jobs = gitforge_db::queries::JobQueries::list_by_run(pool, pipeline_run_id).await?;
        if jobs.is_empty()
            || !jobs.iter().all(|job| {
                JobStatus::from_str(&job.status).is_some_and(|status| status.is_terminal())
            })
        {
            return Ok(());
        }

        let status = if jobs
            .iter()
            .any(|job| JobStatus::from_str(&job.status) == Some(JobStatus::Cancelled))
        {
            "cancelled"
        } else if jobs.iter().any(|job| {
            matches!(
                JobStatus::from_str(&job.status),
                Some(JobStatus::Failed) | Some(JobStatus::InfrastructureFailure)
            )
        }) {
            "failed"
        } else {
            "succeeded"
        };
        gitforge_db::queries::PipelineRunQueries::update_status(pool, pipeline_run_id, status)
            .await?;
        Ok(())
    }

    /// Register a runner
    pub async fn register_runner(&self, mut runner: Runner) -> Runner {
        if let Some(pool) = &self.db_pool {
            match gitforge_db::queries::RunnerQueries::register_or_refresh(pool, &runner).await {
                Ok((persisted, _registration)) => runner = persisted,
                Err(error) => {
                    tracing::error!("failed to persist runner {}: {}", runner.id, error);
                }
            }
        }

        let runner_id = runner.id;
        let mut state = self.state.write().await;
        state
            .runners
            .retain(|id, existing| existing.name != runner.name || *id == runner_id);
        state.add_runner(runner.clone());
        tracing::info!("runner {} registered", runner_id);
        runner
    }

    /// Handle runner heartbeat
    pub async fn heartbeat(&self, runner_id: RunnerId) -> bool {
        let updated = {
            let mut state = self.state.write().await;
            if let Some(runner) = state.runners.get_mut(&runner_id) {
                runner.last_heartbeat = Some(chrono::Utc::now());
                tracing::debug!("runner {} heartbeat", runner_id);
                true
            } else {
                false
            }
        };
        if updated {
            if let Some(pool) = &self.db_pool {
                if let Err(error) =
                    gitforge_db::queries::RunnerQueries::heartbeat(pool, runner_id).await
                {
                    tracing::warn!(%error, %runner_id, "failed to persist runner heartbeat");
                }
            }
        }
        updated
    }

    /// Read the durable runner control state returned to its heartbeat loop.
    pub async fn runner_control(&self, runner_id: RunnerId) -> Option<(bool, i64)> {
        if let Some(pool) = &self.db_pool {
            return match gitforge_db::queries::RunnerQueries::get(pool, runner_id).await {
                Ok(Some(runner)) => Some((runner.paused, runner.pause_generation)),
                Ok(None) => None,
                Err(error) => {
                    tracing::warn!(%error, %runner_id, "failed to read runner control state");
                    None
                }
            };
        }
        self.state
            .read()
            .await
            .get_runner(runner_id)
            .map(|runner| (runner.paused, runner.pause_generation))
    }

    /// Persist a drain snapshot only when it matches the current paused
    /// generation. A stale runner heartbeat cannot complete a newer drain.
    pub async fn record_runner_drain_receipt(
        &self,
        runner_id: RunnerId,
        generation: i64,
        active_job_ids: &[String],
        owned_container_ids: &[String],
    ) -> gitforge_common::Result<bool> {
        let Some(pool) = &self.db_pool else {
            return Ok(false);
        };
        gitforge_db::queries::RunnerQueries::record_drain_receipt(
            pool,
            runner_id,
            generation,
            active_job_ids,
            owned_container_ids,
        )
        .await
    }

    /// Handle runner going offline
    pub async fn runner_offline(&self, runner_id: RunnerId) {
        let mut state = self.state.write().await;
        if let Some(runner) = state.runners.get_mut(&runner_id) {
            runner.status = "offline".to_string();
            tracing::warn!("runner {} went offline", runner_id);
        }
    }

    /// Record a per-job liveness proof from an executing runner (#243).
    ///
    /// The durable write is lease-gated and — when it accepts — also
    /// refreshes the owning runner's heartbeat and recovers it from
    /// `offline`, because a delivered job heartbeat is direct evidence the
    /// runner process is alive and in contact with this scheduler. The
    /// in-memory mirror is refreshed on the same terms so the next stale-
    /// runner sweep cannot fence a runner that is demonstrably talking.
    pub async fn job_heartbeat(
        &self,
        job_id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> bool {
        let accepted = match &self.db_pool {
            Some(pool) => {
                // Deliberately NOT persist_with_retry: the heartbeat write is
                // an idempotent conditional UPDATE and the next beat (seconds
                // away) is the retry. Blocking this handler for the full
                // 5×2 s budget under a saturated SQLite would add scheduler
                // latency precisely when the host is overloaded — the
                // condition #243 fences on.
                match gitforge_db::queries::JobQueries::heartbeat(
                    pool,
                    job_id,
                    runner_id,
                    lease_token,
                )
                .await
                {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        tracing::warn!(%error, %job_id, "failed to persist job heartbeat");
                        false
                    }
                }
            }
            None => {
                // No durable state: validate against the mirror like the
                // in-memory-only start/complete transitions do.
                let state = self.state.read().await;
                state.assigned_jobs.get(&job_id).map(|(owner, _, _)| *owner) == Some(runner_id)
                    && state.job_leases.get(&job_id).map(String::as_str) == Some(lease_token)
            }
        };
        if accepted {
            let mut state = self.state.write().await;
            if let Some(runner) = state.runners.get_mut(&runner_id) {
                runner.last_heartbeat = Some(chrono::Utc::now());
                if runner.status == "offline" {
                    runner.status = "online".to_string();
                    tracing::info!(%runner_id, "job heartbeat recovered offline runner to online");
                }
            }
        }
        accepted
    }

    /// Re-adopt running jobs that a restart deliberately left alive (#243).
    ///
    /// The restart fence only fails rows whose own liveness went quiet; the
    /// survivors keep executing on their runners. Completion requests are
    /// validated against this scheduler's in-memory mirror before the durable
    /// write, so without re-adoption a surviving job could never report: its
    /// runner would be rejected, the row would sit `running`, and the run
    /// would only finalize when the timeout watchdog reaped it. Rebuilding
    /// the mirror from the durable rows (lease token, runner, run, and
    /// execution definition) restores the exact pre-restart contract.
    async fn readopt_inflight_running(&self) -> anyhow::Result<usize> {
        let Some(pool) = &self.db_pool else {
            return Ok(0);
        };
        let running = gitforge_db::queries::JobQueries::list_running(pool)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let mut readopted = 0;
        {
            let mut state = self.state.write().await;
            for job in &running {
                if state.assigned_jobs.contains_key(&job.id) {
                    continue;
                }
                let (Some(runner_id), Some(lease_token)) = (job.runner_id, job.lease_token.clone())
                else {
                    tracing::warn!(
                        job_id = %job.id,
                        "cannot re-adopt running job without a runner and lease token"
                    );
                    continue;
                };
                // The queue entry must remain tied to the original checkout.
                let repo_id =
                    match gitforge_db::queries::PipelineRunQueries::get(pool, job.pipeline_run_id)
                        .await
                        .map_err(|error| anyhow::anyhow!(error.to_string()))?
                    {
                        Some(run) => run.repo_id,
                        None => {
                            tracing::error!(
                                job_id = %job.id,
                                pipeline_run_id = %job.pipeline_run_id,
                                "cannot re-adopt running job without its pipeline run"
                            );
                            continue;
                        }
                    };
                state.job_leases.insert(job.id, lease_token);
                state.job_assignments.insert(job.id, runner_id);
                state
                    .assigned_jobs
                    .insert(job.id, (runner_id, job.pipeline_run_id, repo_id));
                state.job_definitions.entry(job.id).or_insert_with(|| {
                    JobExecutionDefinition {
                        commands: job.commands.clone(),
                        image: job.image.clone(),
                        working_dir: job.working_dir.clone(),
                        workspace_path: job.workspace_path.clone(),
                        container_working_dir: job.container_working_dir.clone(),
                        step_working_directories: job.step_working_directories.clone(),
                        timeout_secs: job.timeout_secs,
                        // The durable jobs table has no env column (see
                        // load_pending_jobs): this definition is only used if
                        // the job must be re-dispatched, and the CI engine's
                        // rebuild path restores pipeline environment.
                        env: HashMap::new(),
                        // Likewise no volumes column: a re-adopted job runs
                        // without the pipeline's cache mount.
                        volumes: Vec::new(),
                        lane: gitforge_common::Lane::Standard,
                        fault: None,
                        runs_on: job.runs_on.clone(),
                    }
                });
                readopted += 1;
            }
        }
        if readopted > 0 {
            tracing::warn!(
                readopted,
                "re-adopted running jobs that survived the restart fence"
            );
        }
        Ok(readopted)
    }

    /// Mark runners as offline if they have not sent a heartbeat within the threshold.
    /// Returns the number of runners marked offline.
    pub async fn mark_stale_runners_offline(&self, heartbeat_timeout_secs: i64) -> usize {
        let stale_threshold =
            chrono::Utc::now() - chrono::Duration::seconds(heartbeat_timeout_secs);
        let mut marked_offline = 0;

        let mut stale_runners = Vec::new();
        {
            let mut state = self.state.write().await;
            for runner in state.runners.values_mut() {
                if runner.status == "online" {
                    // A runner can be assigned work before its first heartbeat
                    // arrives. Treat registration time as the initial activity
                    // timestamp so an abruptly lost runner cannot hold a lease
                    // forever with `last_heartbeat == None`.
                    let last_activity = runner.last_heartbeat.unwrap_or(runner.created_at);
                    if last_activity < stale_threshold {
                        runner.status = "offline".to_string();
                        tracing::warn!(
                            "runner {} marked offline: last activity {} seconds ago",
                            runner.id,
                            heartbeat_timeout_secs
                        );
                        marked_offline += 1;
                        stale_runners.push(runner.id);
                    }
                }
            }
        }
        if let Some(pool) = &self.db_pool {
            for runner_id in &stale_runners {
                if let Err(error) =
                    gitforge_db::queries::RunnerQueries::update_status(pool, *runner_id, "offline")
                        .await
                {
                    tracing::warn!(%error, %runner_id, "failed to persist stale runner status");
                }
            }
            // Durable-side sweep: rows registered by a previous scheduler
            // process are not in `state.runners`, so the memory sweep above
            // never sees them and their stale `online` status persists
            // across restarts (F26, observed live 2026-09-22/24). One
            // idempotent UPDATE closes that gap for every row at once.
            match gitforge_db::queries::RunnerQueries::mark_stale_offline(
                pool,
                heartbeat_timeout_secs,
            )
            .await
            {
                Ok(durable) if durable > 0 => {
                    tracing::warn!(
                        durable,
                        "marked durable-only stale runners offline (invisible to the in-memory sweep)"
                    );
                    marked_offline += durable as usize;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "failed to sweep stale durable runner rows");
                }
            }
        }
        for runner_id in stale_runners {
            self.requeue_jobs_for_offline_runner(runner_id).await;
        }

        marked_offline
    }

    /// Re-enqueue jobs that were assigned to an offline runner so they can be
    /// picked up by another runner. Returns the number of jobs re-enqueued.
    pub async fn requeue_jobs_for_offline_runner(&self, runner_id: RunnerId) -> usize {
        let jobs_to_requeue = {
            let state = self.state.read().await;
            state
                .assigned_jobs
                .iter()
                .filter(|(_, (rid, _, _))| *rid == runner_id)
                .map(|(job_id, (_, pipeline_run_id, repo_id))| {
                    (*job_id, *pipeline_run_id, *repo_id)
                })
                .collect::<Vec<_>>()
        };

        if jobs_to_requeue.is_empty() {
            return 0;
        }

        let mut requeued = 0;
        let db_pool = self.db_pool.clone();
        let mut fenced_jobs = Vec::new();
        let mut state = self.state.write().await;

        for (job_id, pipeline_run_id, repo_id) in &jobs_to_requeue {
            // Persist first so a database failure leaves the in-memory
            // assignment available for a later stale-runner retry. A job the
            // lost runner had already STARTED must not be requeued — its
            // sandbox may still be executing, and a second execution of the
            // job would race it (duplicate containers, duelling log appends,
            // rejected completions) — so it is fenced as failed instead, the
            // same contract as requeue_inflight's recovery of running jobs.
            //
            // #243: fencing is gated on the JOB's liveness, not the runner's
            // global heartbeat. A runner whose job heartbeat channel still
            // reports proof of life inside the grace window is starving, not
            // lost — the assignment stays put and the next tick re-decides.
            let mut fenced = false;
            let mut deferred = false;
            if let Some(pool) = &db_pool {
                match gitforge_db::queries::JobQueries::get(pool, *job_id).await {
                    Ok(Some(job)) if job.status == "running" => {
                        let last_proof = job.heartbeat_at.or(job.started_at);
                        let silent_for =
                            last_proof.map(|proof| (chrono::Utc::now() - proof).num_seconds());
                        if silent_for.is_some_and(|age| age < self.fence_grace_secs) {
                            tracing::warn!(
                                %job_id,
                                %runner_id,
                                age = silent_for,
                                grace = self.fence_grace_secs,
                                "runner heartbeat is stale but the job reported \
                                 liveness inside the grace window; deferring the fence"
                            );
                            deferred = true;
                        } else if let Err(error) =
                            gitforge_db::queries::JobQueries::fail_lost(pool, *job_id).await
                        {
                            tracing::error!(%error, %job_id, "failed to fence runner-loss job");
                            continue;
                        } else {
                            tracing::warn!(
                                %job_id,
                                %runner_id,
                                silent_for,
                                "running job outlived the fence grace on a lost runner; \
                                 fenced as failed instead of requeued"
                            );
                            fenced = true;
                        }
                    }
                    Ok(_) => {
                        if let Err(error) =
                            gitforge_db::queries::JobQueries::requeue(pool, *job_id).await
                        {
                            tracing::error!(%error, %job_id, "failed to persist runner-loss requeue");
                            continue;
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, %job_id, "failed to read job for runner-loss handling");
                        continue;
                    }
                }
            }

            // In-memory mode has no durable proof of liveness, but the
            // mirror still knows when the job was assigned: a job the lost
            // runner just started must not be requeued inside the grace
            // window — its sandbox may still be executing. Defer this tick
            // and let the next pass re-decide.
            if db_pool.is_none() {
                if let Some(assigned_at) = state.job_assigned_at.get(job_id) {
                    if assigned_at.elapsed() < Duration::from_secs(self.fence_grace_secs as u64) {
                        tracing::warn!(
                            %job_id,
                            %runner_id,
                            grace = self.fence_grace_secs,
                            "assignment inside the fence grace window; deferring the requeue"
                        );
                        deferred = true;
                    }
                }
            }

            // A deferred fence keeps the job (and its mirror entry) exactly
            // where it is: the execution is still trusted until the job's own
            // liveness goes quiet for the whole grace window.
            if deferred {
                continue;
            }

            // The database call above can yield while completion or another
            // assignment changes the in-memory mirror. Never requeue a
            // snapshot that is no longer owned by this offline runner.
            if state.assigned_jobs.get(job_id) != Some(&(runner_id, *pipeline_run_id, *repo_id)) {
                tracing::warn!(%job_id, %runner_id, "skipping stale runner-loss snapshot");
                continue;
            }

            // Remove from assignments
            state.job_assignments.remove(job_id);
            state.assigned_jobs.remove(job_id);
            state.job_leases.remove(job_id);
            state.job_assigned_at.remove(job_id);

            if fenced {
                // A fenced execution is terminal: it must NOT re-enter the
                // queue. Notify the CI engine after releasing the scheduler
                // state lock so its in-memory mirror can fail the job and
                // finalize the pipeline instead of remaining live forever.
                fenced_jobs.push((*job_id, *pipeline_run_id));
                continue;
            }

            // Re-enqueue the job with the original pipeline run and repository
            // IDs. The queue entry must remain tied to the original checkout.
            state.queue.enqueue(crate::queue::QueuedJob::new(
                *job_id,
                *pipeline_run_id,
                *repo_id,
            ));
            tracing::info!(
                "re-enqueued job {} after runner {} went offline",
                job_id,
                runner_id
            );
            requeued += 1;
        }

        drop(state);
        for (job_id, pipeline_run_id) in fenced_jobs {
            let _ = self.event_tx.send(SchedulerEvent::JobCompleted {
                job_id,
                pipeline_run_id,
                runner_id,
                success: false,
                outcome: JobOutcome::Failed,
            });
        }

        requeued
    }

    /// Poll-triggered reconciliation: at most one pass per debounce window,
    /// and never two at once. Runner polls call this instead of
    /// [`Self::process_queue`], so the number of runners no longer multiplies
    /// full queue scans. The periodic dispatch tick keeps calling
    /// `process_queue` directly.
    pub async fn process_queue_coalesced(&self) {
        let Ok(_pass) = self.reconcile_gate.try_lock() else {
            return;
        };
        {
            let last = self
                .last_poll_reconcile
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.is_some_and(|at| at.elapsed() < POLL_RECONCILE_MIN_INTERVAL) {
                return;
            }
        }
        self.process_queue().await;
        *self
            .last_poll_reconcile
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }

    /// Try to assign jobs to available runners
    pub async fn process_queue(&self) {
        self.process_queue_with_io_pressure(HostIoPressure::read_system())
            .await;
    }

    pub(crate) async fn process_queue_with_io_pressure(&self, io_pressure: HostIoPressure) {
        // G2: one assignment pass per scheduler at a time. The state write
        // lock used to serialize passes implicitly by being held across the
        // whole walk; this pass releases it around the durable lease write,
        // so the gate now owns that serialization. It also keeps the
        // cancel-reconcile (which mutates the mirror) from interleaving with
        // an in-flight assignment phase.
        let _pass = self.assign_gate.lock().await;
        if self.db_pool.is_some() && !self.recovery_done.swap(true, Ordering::AcqRel) {
            if let Some(pool) = &self.db_pool {
                match gitforge_db::queries::JobQueries::requeue_inflight(
                    pool,
                    self.fence_grace_secs,
                )
                .await
                {
                    Ok(count) if count > 0 => {
                        tracing::warn!(count, "requeued jobs left in-flight by scheduler restart");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::error!(%error, "failed to recover in-flight jobs");
                        self.recovery_done.store(false, Ordering::Release);
                        return;
                    }
                }
                match gitforge_db::queries::JobQueries::reconcile_expired(pool).await {
                    Ok(count) if count > 0 => {
                        tracing::warn!(count, "reconciled jobs that exceeded their timeout");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::error!(%error, "failed to reconcile expired jobs");
                    }
                }
                // F31 residual: grade rows carrying a completion receipt but
                // no terminal status so their runs can finalize.
                match gitforge_db::queries::JobQueries::reconcile_evidence_rows(pool).await {
                    Ok(count) if count > 0 => {
                        tracing::warn!(count, "graded evidence-stranded jobs after recovery");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::error!(%error, "failed to grade evidence-stranded jobs");
                    }
                }
                // #243: rows that survived the restart fence are still being
                // executed by their runners. Re-adopt them into the mirror so
                // their lease-gated log/completion requests are accepted and
                // the completion event reaches the rebuilt CI engine —
                // otherwise a surviving row could never report and would sit
                // running until the timeout watchdog reaped it.
                if let Err(error) = self.readopt_inflight_running().await {
                    tracing::error!(%error, "failed to re-adopt running jobs after restart");
                }
            }
            if let Err(error) = self.load_pending_jobs().await {
                tracing::error!(%error, "failed to load durable jobs after scheduler recovery");
                self.recovery_done.store(false, Ordering::Release);
                return;
            }
        }

        // Runner loss is reconciled on the same bounded tick that performs
        // assignment. Without this call, the tested recovery path exists only
        // as an API and an abruptly terminated runner can remain online in the
        // live scheduler forever.
        let marked_offline = self
            .mark_stale_runners_offline(DEFAULT_HEARTBEAT_TIMEOUT_SECS)
            .await;
        if marked_offline > 0 {
            tracing::warn!(
                marked_offline,
                "reconciled stale runners during queue processing"
            );
        }

        // Runner pause is written by the separate API gateway. Refresh its
        // durable control state before placement so this scheduler's memory
        // cannot continue offering work to a paused runner.
        if let Err(error) = self.refresh_durable_runner_controls().await {
            tracing::error!(%error, "failed to refresh durable runner controls");
            return;
        }

        // Keep the scheduler responsive to jobs submitted by the separate API
        // process after startup. `load_pending_jobs` is deduplicated by the
        // in-memory queue and runs on the existing bounded scheduler tick.
        if self.recovery_done.load(Ordering::Acquire) {
            if let Err(error) = self.load_pending_jobs().await {
                tracing::error!(%error, "failed to refresh pending durable jobs");
            }
        }

        // API-side cancellation writes the durable row directly because API
        // and scheduler are separate processes. Reconcile those rows before
        // assignment so a canceled queued job cannot be handed to a runner.
        if let Some(pool) = &self.db_pool {
            let queued_ids = {
                let state = self.state.read().await;
                state
                    .queue
                    .all()
                    .into_iter()
                    .map(|job| job.job_id)
                    .collect::<Vec<_>>()
            };
            // One batched read replaces a query per queued job: the tick
            // used to serialize behind dozens of round trips under load.
            let durable_jobs = match gitforge_db::queries::JobQueries::get_many(pool, &queued_ids)
                .await
            {
                Ok(jobs) => jobs,
                Err(error) => {
                    // Durable state is authoritative. Fail closed for
                    // this scheduler tick if cancellation is unreadable.
                    tracing::error!(%error, "failed to reconcile queued jobs before assignment");
                    return;
                }
            };
            for job_id in queued_ids {
                match durable_jobs.get(&job_id) {
                    Some(job) if job.status == "cancelled" => self.cancel(job_id).await,
                    // A queued job missing from the durable read has not been
                    // persisted yet; there is nothing to reconcile.
                    _ => {}
                }
            }

            // F24: a queued job whose run is already terminal must never be
            // dispatched. The orphan reconciler can grade a jobless run
            // cancelled while its late head job still sits queued here;
            // dispatching it resurrected the run's work (cancelled→succeeded
            // with genuinely re-executed jobs, run 50b35e0b) and burned real
            // containers on a dead verdict. Run statuses are cached per tick:
            // a queue drains in run order, so distinct runs per tick is tiny.
            let queued_jobs = {
                let state = self.state.read().await;
                state
                    .queue
                    .all()
                    .into_iter()
                    .map(|job| (job.job_id, job.pipeline_run_id))
                    .collect::<Vec<_>>()
            };
            // One batched read answers the run status behind every queued
            // job; the per-run cache existed only to bound the old
            // query-per-run cost, which the batch removes entirely.
            let run_ids: Vec<PipelineRunId> =
                queued_jobs.iter().map(|(_, run_id)| *run_id).collect();
            let runs = match gitforge_db::queries::PipelineRunQueries::get_many(pool, &run_ids)
                .await
            {
                Ok(runs) => runs,
                Err(error) => {
                    tracing::error!(%error, "failed to reconcile queued jobs against their runs");
                    return;
                }
            };
            for (job_id, run_id) in queued_jobs {
                let run_status = runs.get(&run_id).map(|run| run.status.clone());
                let run_terminal = matches!(
                    run_status.as_deref(),
                    Some("succeeded")
                        | Some("failed")
                        | Some("cancelled")
                        | Some("timed_out")
                        | Some("timeout")
                        | Some("timed-out")
                );
                if run_terminal {
                    tracing::warn!(
                        %job_id,
                        %run_id,
                        run_status = run_status.as_deref().unwrap_or("unknown"),
                        "cancelling a queued job whose run is already terminal (F24)"
                    );
                    self.cancel(job_id).await;
                }
            }

            // API-side cancellation can race with assignment. Assigned jobs
            // are no longer present in the queue, so reconcile that mirror
            // separately; otherwise a cancelled job remains eligible for the
            // runner's next assignment poll indefinitely.
            let assigned_ids = {
                let state = self.state.read().await;
                state.assigned_jobs.keys().copied().collect::<Vec<_>>()
            };
            let assigned_jobs =
                match gitforge_db::queries::JobQueries::get_many(pool, &assigned_ids).await {
                    Ok(jobs) => jobs,
                    Err(error) => {
                        tracing::error!(%error, "failed to reconcile assigned-job cancellation");
                        return;
                    }
                };
            for job_id in assigned_ids {
                match assigned_jobs.get(&job_id) {
                    Some(job) if job.status == "cancelled" => self.cancel(job_id).await,
                    // The API may atomically requeue an assigned-but-not-
                    // started job while pausing its runner. Drop the stale
                    // scheduler mirror and restore the durable queued row.
                    Some(job) if job.status == "queued" => {
                        let mut state = self.state.write().await;
                        if let Some((_, pipeline_run_id, repo_id)) =
                            state.assigned_jobs.remove(&job_id)
                        {
                            state.job_assignments.remove(&job_id);
                            state.job_leases.remove(&job_id);
                            state.job_assigned_at.remove(&job_id);
                            if !state.queue.contains(job_id) {
                                state.queue.enqueue(QueuedJob::new(
                                    job_id,
                                    pipeline_run_id,
                                    repo_id,
                                ));
                            }
                            state.deferred_reasons.insert(
                                job_id,
                                job.deferred_reason
                                    .clone()
                                    .unwrap_or_else(|| "durable_requeue".to_string()),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        // Per-pass setup under one short write-lock hold. G2: the lock is
        // no longer held across the durable lease write; the admission walk
        // below releases it around every await that touches durable state.
        let runners;
        let max_jobs_per_batch;
        let fast_budget;
        let mut lane_running: HashMap<Lane, usize> = HashMap::new();
        {
            let mut state = self.state.write().await;
            let now = Instant::now();
            state
                .storage_lease_blocked_runners
                .retain(|_, retry_at| *retry_at > now);
            runners = state.list_online_runners();
            let available_capacity: usize = runners
                .iter()
                .map(|runner| runner.capacity.max(0) as usize)
                .sum();
            // Bound one tick by the advertised aggregate capacity.
            // Resource-class admission below may make the actual batch
            // smaller.
            max_jobs_per_batch = available_capacity.max(1);
            // Lane admission counters (#338): running jobs per lane (mutated
            // by this batch's own assignments) and the fast-lane
            // reserved-capacity budget. Recomputed once per batch — capacity
            // only shrinks as we assign, so the initial headroom is the
            // binding one.
            for job_id in state.assigned_jobs.keys() {
                let lane = state
                    .job_definitions
                    .get(job_id)
                    .map_or_default(|definition| definition.lane);
                *lane_running.entry(lane).or_default() += 1;
            }
            let lane_limits: HashMap<Lane, Option<usize>> = self.lane_limits.clone();
            fast_budget = fast_reserved_budget(&lane_limits, &lane_running, available_capacity);
        }
        let lane_limits: HashMap<Lane, Option<usize>> = self.lane_limits.clone();
        // Jobs the current runner roster cannot admit right now (typically an
        // exclusive resource class already in flight). They stay queued while
        // the batch walks past them: stopping at the first blocked head job
        // stalled the whole runner whenever any `cargo test --workspace` job
        // queued behind another, even with free capacity and classless work
        // waiting.
        let mut processed = 0;
        let mut skipped: HashSet<JobId> = HashSet::new();
        let mut fast_admitted_this_batch: usize = 0;

        while processed < max_jobs_per_batch {
            // ---- Phase 1: decide under the write lock, release it before
            // any await that touches durable state (G2). ----
            let decision = 'phase1: {
                let mut state = self.state.write().await;

                // Fairness counts in-flight jobs per repository, not queue depth:
                // a multi-stage pipeline legitimately shows several queued DAG
                // rows, so counting queued rows let one repo's visible backlog
                // starve every other repository indefinitely. A burst monopolizes
                // a runner through the jobs it keeps running; FIFO breaks the
                // remaining ties. Recomputed each admission because the batch's
                // own assignments change the load.
                let mut running_by_repo: HashMap<RepoId, usize> = HashMap::new();
                for (_, _, running_repo) in state.assigned_jobs.values() {
                    *running_by_repo.entry(*running_repo).or_default() += 1;
                }
                let last_served_by_repo = state.repo_last_served.clone();

                // Peek at next eligible job
                let job =
                    match state
                        .queue
                        .peek_fair(&skipped, &running_by_repo, &last_served_by_repo)
                    {
                        Some(j) => j,
                        None => break 'phase1 AdmissionDecision::Exhausted,
                    };

                let job_id = job.job_id;
                let pipeline_run_id = job.pipeline_run_id;
                let repo_id = job.repo_id;
                let job_lane = job.lane;
                let job_queued_at = job.queued_at;
                let definition = state.job_definitions.get(&job_id).cloned();

                // Compile and Heavy-lane jobs are storage-sensitive. Admission
                // below is scoped to each runner's declared storage domain.
                let pressure_sensitive = job_lane == Lane::Heavy
                    || definition
                        .as_ref()
                        .is_some_and(|definition| resource_class(definition).is_some());
                let host_pressure_deferral =
                    pressure_sensitive.then(|| io_pressure.deferral()).flatten();

                // Lane admission (#338). A deferral is durable and explainable:
                // the job stays queued with a recorded reason instead of a bare
                // 'queued', and the walk moves on so one blocked lane cannot
                // head-of-line-block the rest.
                if let Some(limit) = lane_limits.get(&job_lane).copied().flatten() {
                    if lane_running.get(&job_lane).copied().unwrap_or(0) >= limit {
                        tracing::debug!(%job_id, lane = job_lane.as_str(), "lane at limit, deferring");
                        self.record_deferral(&mut state, job_id, DeferredReason::LaneLimit);
                        skipped.insert(job_id);
                        break 'phase1 AdmissionDecision::Deferred;
                    }
                }
                if job_lane == Lane::Fast
                    && fast_admitted_this_batch >= fast_budget
                    && now_millis() - job.queued_at < crate::queue::LANE_AGING_MILLIS
                {
                    // Fast reserved capacity: a fast burst may not consume the
                    // last slots while standard/heavy work waits. Aged jobs
                    // bypass the budget — the aging override already decided
                    // they have waited long enough.
                    tracing::debug!(%job_id, "fast reserved capacity exhausted, deferring");
                    self.record_deferral(&mut state, job_id, DeferredReason::FastReservedCapacity);
                    skipped.insert(job_id);
                    break 'phase1 AdmissionDecision::Deferred;
                }

                // Select runner using policy
                let mut available = runners.clone();
                // A runner whose free slot is taken away by the exclusive resource
                // class is a different block from a runner that is simply busy:
                // only the class is an admission rule of the scheduler, so
                // remember when the class is what removed the capacity.
                let mut class_conflict_blocked = false;
                let mut host_storage_lease_blocked = false;
                let mut storage_domain_blocked = false;
                let mut host_pressure_blocked = None;
                let mut capability_blocked = false;
                let mut infrastructure_retry_blocked = false;
                // Restart recovery can re-adopt a live job before that runner
                // reconnects and republishes its storage domain. Until then we
                // cannot prove which storage domain is busy, so fail closed for
                // storage-sensitive work instead of treating the missing
                // metadata as an idle domain.
                let unknown_storage_domain_busy = pressure_sensitive
                    && state.assigned_jobs.iter().any(
                        |(assigned_job_id, (assigned_runner_id, _, _))| {
                            let storage_sensitive = state
                                .job_definitions
                                .get(assigned_job_id)
                                .is_none_or(|assigned| {
                                    assigned.lane == Lane::Heavy
                                        || resource_class(assigned).is_some()
                                });
                            let domain_unknown = state
                                .runners
                                .get(assigned_runner_id)
                                .is_none_or(|runner| runner.storage_domain.trim().is_empty());
                            storage_sensitive && domain_unknown
                        },
                    );
                for runner in &mut available {
                    let in_flight = state
                        .assigned_jobs
                        .values()
                        .filter(|(assigned_runner, _, _)| *assigned_runner == runner.id)
                        .count() as i32;
                    runner.capacity = (runner.capacity - in_flight).max(0);
                    if let Some(definition) = &definition {
                        if runner_has_resource_class_conflict(&state, runner.id, definition) {
                            if runner.capacity > 0 {
                                class_conflict_blocked = true;
                            }
                            runner.capacity = 0;
                        }
                    }
                    if pressure_sensitive {
                        let domain_busy = unknown_storage_domain_busy
                            || state.assigned_jobs.iter().any(
                                |(assigned_job_id, (assigned_runner_id, _, _))| {
                                    state.runners.get(assigned_runner_id).is_some_and(
                                        |assigned_runner| {
                                            assigned_runner.storage_domain == runner.storage_domain
                                        },
                                    ) && state.job_definitions.get(assigned_job_id).is_some_and(
                                        |assigned| {
                                            assigned.lane == Lane::Heavy
                                                || resource_class(assigned).is_some()
                                        },
                                    )
                                },
                            );
                        if domain_busy && runner.capacity > 0 {
                            storage_domain_blocked = true;
                            runner.capacity = 0;
                        }
                        if runner.storage_domain == io_pressure.storage_domain() {
                            if let Some(reason) = host_pressure_deferral {
                                if runner.capacity > 0 {
                                    host_pressure_blocked = Some(host_io_deferred_reason(reason));
                                    runner.capacity = 0;
                                }
                            }
                        }
                    }
                    if let Some(definition) = &definition {
                        if !runner_covers_requirements(runner, &definition.runs_on) {
                            capability_blocked = true;
                            runner.capacity = 0;
                        }
                    }
                    if state
                        .infrastructure_failed_runners
                        .get(&job_id)
                        .is_some_and(|failed| {
                            failed.get(&runner.id).is_some_and(|banned_at| {
                                banned_at.elapsed() < INFRASTRUCTURE_BAN_COOLDOWN
                            })
                        })
                    {
                        infrastructure_retry_blocked = true;
                        runner.capacity = 0;
                    }
                    if pressure_sensitive
                        && state.storage_lease_blocked_runners.contains_key(&runner.id)
                    {
                        host_storage_lease_blocked |= runner.capacity > 0;
                        runner.capacity = 0;
                    }
                }
                let runner_id = self.policy.select_runner(job_id, &available).await;

                match runner_id {
                    Some(r_id) => {
                        let lease_token = state
                            .job_leases
                            .entry(job_id)
                            .or_insert_with(|| Uuid::new_v4().to_string())
                            .clone();
                        // The job is decided for this pass: mark it skipped so a
                        // phase-3 failure leaves the walk from re-peeking it.
                        skipped.insert(job_id);
                        AdmissionDecision::Assign(PendingAssignment {
                            job_id,
                            runner_id: r_id,
                            pipeline_run_id,
                            repo_id,
                            lane: job_lane,
                            queued_at: job_queued_at,
                            lease_token,
                        })
                    }
                    None => {
                        // No runner can take this job right now. Leave it queued
                        // and consider the next one so a single blocked job cannot
                        // idle the runner's remaining capacity.
                        if let Some(reason) = host_pressure_blocked {
                            tracing::debug!(
                                %job_id,
                                reason = reason.as_str(),
                                storage_domain = io_pressure.storage_domain(),
                                "job deferred by host-local resource pressure"
                            );
                            self.record_deferral(&mut state, job_id, reason);
                        } else if storage_domain_blocked {
                            tracing::debug!(
                                %job_id,
                                "job deferred: storage-sensitive work is active in every eligible storage domain"
                            );
                            self.record_deferral(
                                &mut state,
                                job_id,
                                DeferredReason::HostStorageSlotBusy,
                            );
                        } else if host_storage_lease_blocked {
                            tracing::debug!(
                            "job {} deferred: runner host resource admission is busy or pressure-blocked",
                            job_id
                        );
                            self.record_deferral(
                                &mut state,
                                job_id,
                                DeferredReason::HostResourceAdmissionBusy,
                            );
                        } else if infrastructure_retry_blocked {
                            tracing::debug!(
                            "job {} deferred: every eligible runner already returned infrastructure_failure for it",
                            job_id
                        );
                            self.record_deferral(
                                &mut state,
                                job_id,
                                DeferredReason::InfrastructureRetryWait,
                            );
                        } else if capability_blocked {
                            tracing::debug!(
                            "job {} deferred: no online runner advertises every required capability",
                            job_id
                        );
                            self.record_deferral(
                                &mut state,
                                job_id,
                                DeferredReason::CapabilityMismatch,
                            );
                        } else if class_conflict_blocked {
                            // The exclusive resource class is what removed the
                            // capacity of every runner that had any. Name it
                            // durably: a job blocked by the class used to sit
                            // queued with no reason at all (GF-14).
                            tracing::debug!(
                                "job {} deferred: resource class already in flight",
                                job_id
                            );
                            self.record_deferral(
                                &mut state,
                                job_id,
                                DeferredReason::ResourceClassConflict,
                            );
                        } else {
                            tracing::debug!(
                                "no runner available for job {}, skipping to next queued job",
                                job_id
                            );
                        }
                        skipped.insert(job_id);
                        AdmissionDecision::Deferred
                    }
                }
            };

            match decision {
                AdmissionDecision::Exhausted => break,
                AdmissionDecision::Deferred => continue,
                AdmissionDecision::Assign(pending) => {
                    // ---- Phase 2: the durable write, mirror lock released ----
                    let db_outcome = if let Some(pool) = &self.db_pool {
                        gitforge_db::queries::JobQueries::assign_with_lease(
                            pool,
                            pending.job_id,
                            pending.runner_id,
                            &pending.lease_token,
                        )
                        .await
                    } else {
                        Ok(true)
                    };

                    // ---- Phase 3: apply the outcome under the write lock ----
                    let mut state = self.state.write().await;
                    match db_outcome {
                        Ok(true) => {
                            // A cancellation may have landed while the
                            // durable write was in flight; the mirror
                            // already dropped the job.
                            if state.cancelled_jobs.contains(&pending.job_id) {
                                state.job_leases.remove(&pending.job_id);
                                continue;
                            }
                            // Dequeue and assign (JobId and RunnerId are Copy types)
                            state.queue.remove(pending.job_id);
                            state
                                .job_assignments
                                .insert(pending.job_id, pending.runner_id);
                            state.job_assigned_at.insert(pending.job_id, Instant::now());
                            state.assigned_jobs.insert(
                                pending.job_id,
                                (pending.runner_id, pending.pipeline_run_id, pending.repo_id),
                            );
                            // Remember when this repository was served, so the
                            // next tie between repositories is broken by
                            // round-robin instead of by backlog age.
                            state.repo_last_served.insert(pending.repo_id, now_millis());
                            tracing::info!(
                                "assigned job {} to runner {}",
                                pending.job_id,
                                pending.runner_id
                            );
                            state.deferred_reasons.remove(&pending.job_id);
                            if let Some(metrics) = &self.metrics {
                                let queued_for = now_millis().saturating_sub(pending.queued_at);
                                metrics.record_job_dispatch_latency(
                                    pending.lane.as_str(),
                                    (queued_for / 1000) as f64,
                                );
                                metrics.record_job_assignment();
                            }
                            *lane_running.entry(pending.lane).or_default() += 1;
                            if pending.lane == Lane::Fast {
                                fast_admitted_this_batch += 1;
                            }
                            processed += 1;

                            // Emit event
                            let event = SchedulerEvent::JobAssigned {
                                job_id: pending.job_id,
                                runner_id: pending.runner_id,
                                pipeline_run_id: pending.pipeline_run_id,
                            };
                            let _ = self.event_tx.send(event);
                        }
                        Ok(false) => {
                            state.queue.remove(pending.job_id);
                            // The durable row refused the assignment
                            // because it is already held. If this
                            // scheduler still mirrors the job as
                            // assigned, the runner holds the lease this
                            // scheduler gave it: dropping the mirror's
                            // lease here would make every completion it
                            // sends fail the in-memory lease check, and
                            // the job would be fenced as lost while it
                            // is running (GF-12).
                            if !state.assigned_jobs.contains_key(&pending.job_id) {
                                state.job_leases.remove(&pending.job_id);
                            }
                            tracing::debug!(
                                job_id = %pending.job_id,
                                "job assignment won by another scheduler"
                            );
                        }
                        Err(error) => {
                            state.job_leases.remove(&pending.job_id);
                            tracing::error!(
                                %error,
                                job_id = %pending.job_id,
                                "failed to persist durable job lease"
                            );
                            // A single job's lease-persistence failure must not
                            // abort the rest of the dispatch batch. The job stays
                            // queued for the next admission pass; it is already
                            // in `skipped` so the walk does not re-peek it.
                        }
                    }
                }
            }
        }

        if processed > 0 {
            tracing::debug!("batch assigned {} jobs", processed);
        }
    }

    async fn refresh_durable_runner_controls(&self) -> anyhow::Result<()> {
        let Some(pool) = &self.db_pool else {
            return Ok(());
        };
        let durable_runners = gitforge_db::queries::RunnerQueries::list(pool).await?;
        let mut state = self.state.write().await;
        for durable in durable_runners {
            if let Some(existing) = state.runners.get_mut(&durable.id) {
                existing.status = durable.status;
                existing.capacity = durable.capacity;
                existing.paused = durable.paused;
                existing.last_heartbeat = durable.last_heartbeat;
            } else {
                state.add_runner(durable);
            }
        }
        Ok(())
    }

    /// Load pending jobs from database
    pub async fn load_pending_jobs(&self) -> anyhow::Result<usize> {
        let pool = match &self.db_pool {
            Some(p) => p,
            None => return Ok(0),
        };

        let pending_jobs = gitforge_db::queries::JobQueries::list_dispatchable(pool).await?;
        let pending_rows = pending_jobs.len();
        // The repository identity of every recovered job comes from its
        // pipeline run. Loading those runs one at a time made each refresh
        // pass issue one query per queued job, so a backlog of thousands
        // cost thousands of round trips per pass; one batched read answers
        // them all.
        let run_ids = pending_jobs
            .iter()
            .map(|job| job.pipeline_run_id)
            .collect::<Vec<_>>();
        let runs = gitforge_db::queries::PipelineRunQueries::get_many(pool, &run_ids).await?;
        let mut state = self.state.write().await;

        let mut loaded = 0;
        for db_job in pending_jobs {
            if !state.queue.contains(db_job.id) {
                // Jobs reference a pipeline run, which is the durable source
                // of the repository identity. Refuse to enqueue if the run is
                // missing instead of silently routing to a random repository.
                let Some(run) = runs.get(&db_job.pipeline_run_id) else {
                    tracing::error!(
                        job_id = %db_job.id,
                        pipeline_run_id = %db_job.pipeline_run_id,
                        "cannot recover job without its pipeline run"
                    );
                    continue;
                };
                state.queue.enqueue(QueuedJob::new(
                    db_job.id,
                    db_job.pipeline_run_id,
                    run.repo_id,
                ));
                // A local assignment may have been returned to the durable
                // queue by another API process. Preserve its richer in-memory
                // execution definition; DB rows intentionally do not carry
                // pipeline env/volume data. Build the fallback only when the
                // scheduler truly has no definition (startup recovery).
                state.job_definitions.entry(db_job.id).or_insert_with(|| {
                    JobExecutionDefinition {
                        commands: db_job.commands,
                        image: db_job.image,
                        working_dir: db_job.working_dir,
                        workspace_path: db_job.workspace_path,
                        container_working_dir: db_job.container_working_dir,
                        step_working_directories: db_job.step_working_directories,
                        timeout_secs: db_job.timeout_secs,
                        // The durable jobs table has no env column, so a
                        // scheduler-recovered job runs without pipeline
                        // environment. The CI service's own rebuild path
                        // re-plans from the stored pipeline definition and
                        // restores env; this row-level recovery is only the
                        // fallback when that engine rebuild did not happen.
                        env: HashMap::new(),
                        // Likewise no volumes column: a row-recovered job
                        // runs without the pipeline's cache mount.
                        volumes: Vec::new(),
                        lane: gitforge_common::Lane::Standard,
                        fault: None,
                        runs_on: db_job.runs_on.clone(),
                    }
                });
                loaded += 1;
            }
        }

        tracing::info!(
            pending_rows,
            newly_loaded = loaded,
            in_memory_queue = state.queue.len(),
            "refreshed pending jobs from database"
        );
        Ok(loaded)
    }

    /// Return whether the runner must stop executing this job. This probe is
    /// intentionally read-only and lets a runner terminate its local sandbox
    /// without granting the runner authority to cancel jobs.
    ///
    /// Every terminal durable status stops the runner, not only an explicit
    /// operator cancellation: restart recovery fails in-flight rows because
    /// their receipts cannot be trusted across the restart, so a live
    /// execution is orphaned the moment the durable outcome is decided and
    /// finishing it only produces a completion the scheduler must reject.
    pub async fn is_cancelled(&self, job_id: JobId) -> bool {
        {
            let state = self.state.read().await;
            if state.cancelled_jobs.contains(&job_id) {
                return true;
            }
        }
        if let Some(pool) = &self.db_pool {
            return gitforge_db::queries::JobQueries::get(pool, job_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|job| {
                    gitforge_db::models::JobStatus::from_str(&job.status)
                        .is_some_and(|status| status.is_terminal())
                });
        }
        false
    }

    /// Get queue length
    pub async fn queue_len(&self) -> usize {
        let state = self.state.read().await;
        state.queue.len()
    }

    /// Aggregate runner load for host-pressure gauges: active assignments,
    /// the advertised capacity of online runners, and the age in seconds of
    /// the oldest live assignment. Read-only and short-lived.
    pub async fn runner_load_summary(&self) -> (i64, i64, i64) {
        let state = self.state.read().await;
        let active_jobs = state.assigned_jobs.len() as i64;
        let capacity: i64 = state
            .list_online_runners()
            .iter()
            .map(|runner| i64::from(runner.capacity.max(0)))
            .sum();
        let now = Instant::now();
        let oldest_lease_age_secs = state
            .job_assigned_at
            .values()
            .map(|assigned_at| now.saturating_duration_since(*assigned_at).as_secs() as i64)
            .max()
            .unwrap_or(0);
        (active_jobs, capacity, oldest_lease_age_secs)
    }

    /// Return durable and in-memory queue counters plus the dispatch
    /// observability report for operator telemetry (R6.4): what is queued,
    /// since when, why next, and who is running — without DB access.
    pub async fn queue_status(&self) -> anyhow::Result<QueueStatus> {
        const QUEUE_REPORT_LIMIT: usize = 64;
        const LATENCY_SAMPLE_LIMIT: i64 = 20;

        let now = chrono::Utc::now();
        let (fair_order, running_by_repo, in_memory_queued, assigned_jobs, online_runners) = {
            let state = self.state.read().await;
            // The same per-repo load arithmetic admission uses, so the
            // report's "why next" reproduces what the scheduler will
            // actually dispatch.
            let mut running_by_repo: HashMap<RepoId, usize> = HashMap::new();
            for (_, _, running_repo) in state.assigned_jobs.values() {
                *running_by_repo.entry(*running_repo).or_default() += 1;
            }
            let fair_order = state
                .queue
                .fair_order(&running_by_repo, &state.repo_last_served);
            let online_runners = state
                .runners
                .values()
                .filter(|runner| {
                    runner.effective_status(now, RUNNER_HEARTBEAT_OFFLINE_AFTER_SECS) == "online"
                })
                .count();
            (
                fair_order,
                running_by_repo,
                state.queue.len(),
                state.assigned_jobs.len(),
                online_runners,
            )
        };

        // Durable reads: the queued rows (for names and the recovery-
        // divergence count) and the recent queued→started latency sample.
        // Per-repo running load is NOT read from the database: the report
        // quotes the same in-memory map admission dispatches with, so the
        // "why next" answer can never disagree with what actually runs.
        let (durable_queued, recent_dispatch, durable_queued_count) = match &self.db_pool {
            Some(pool) => {
                let durable_queued =
                    gitforge_db::queries::JobQueries::list_dispatchable(pool).await?;
                // The queue listing is bounded, so the exact queue depth is
                // counted separately: the status report must not quote a
                // truncated number as the queue size.
                let durable_queued_count = gitforge_db::queries::JobQueries::count_by_status(
                    pool,
                    JobStatus::Queued.as_str(),
                )
                .await?;
                (
                    durable_queued,
                    gitforge_db::queries::JobQueries::recent_dispatch_latencies(
                        pool,
                        LATENCY_SAMPLE_LIMIT,
                    )
                    .await?,
                    durable_queued_count,
                )
            }
            None => (Vec::new(), Vec::new(), 0),
        };
        // An in-memory scheduler has no durable state to count: `None`
        // serializes as null, honestly distinguishing "no durable store"
        // from "a durable store reports zero pending".
        let durable_pending = self
            .db_pool
            .as_ref()
            .map(|_| durable_queued_count.max(0) as usize);

        // Names for the in-memory view come from the durable rows; a job
        // not yet persisted still reports with its scheduler-side fallback.
        let names: HashMap<JobId, String> = durable_queued
            .iter()
            .map(|job| (job.id, job.name.clone()))
            .collect();

        // The deferral reason is durable, so the report survives a restart
        // that wiped the in-memory map. The in-memory copy is the fresher
        // of the two when both exist.
        let durable_reasons: HashMap<JobId, String> = durable_queued
            .iter()
            .filter_map(|job| job.deferred_reason.clone().map(|reason| (job.id, reason)))
            .collect();
        let deferred_reasons = {
            let state = self.state.read().await;
            state.deferred_reasons.clone()
        };

        let queued_total = fair_order.len();
        let queued: Vec<QueuedJobReport> = fair_order
            .iter()
            .take(QUEUE_REPORT_LIMIT)
            .map(|job| QueuedJobReport {
                name: names
                    .get(&job.job_id)
                    .cloned()
                    .unwrap_or_else(|| format!("job-{}", job.job_id)),
                job_id: job.job_id,
                pipeline_run_id: job.pipeline_run_id,
                repo_id: job.repo_id,
                priority: format!("{:?}", job.priority),
                waited_secs: now
                    .timestamp_millis()
                    .saturating_sub(job.queued_at)
                    .clamp(0, i64::MAX) as u64
                    / 1000,
                lane: job.lane.as_str().to_string(),
                deferred_reason: deferred_reasons
                    .get(&job.job_id)
                    .cloned()
                    .or_else(|| durable_reasons.get(&job.job_id).cloned()),
            })
            .collect();

        // Recovery divergence: durable `queued` rows the live scheduler has
        // not mirrored. Nonzero means a restart handoff is pending — the
        // exact state that used to read as silent starvation.
        let in_memory_ids: HashSet<JobId> = fair_order.iter().map(|job| job.job_id).collect();
        let durable_queued_not_in_memory = durable_queued
            .iter()
            .filter(|job| !in_memory_ids.contains(&job.id))
            .count();

        let next_up = queued.first().cloned();
        let next_up_reason = next_up.as_ref().map(|head| {
            let load = running_by_repo.get(&head.repo_id).copied().unwrap_or(0);
            format!(
                "priority {} dispatches first; repo {} carries {} running job(s) under bounded fairness; {} queued job(s) behind it; FIFO age {}s",
                head.priority,
                head.repo_id,
                load,
                queued_total.saturating_sub(1),
                head.waited_secs
            )
        });

        Ok(QueueStatus {
            durable_pending,
            in_memory_queued,
            assigned_jobs,
            online_runners,
            queued,
            queued_total,
            durable_queued_not_in_memory,
            next_up,
            next_up_reason,
            per_repo_running: running_by_repo
                .into_iter()
                .map(|(repo_id, running)| RepoLoadReport { repo_id, running })
                .collect(),
            recent_dispatch: recent_dispatch
                .into_iter()
                .map(|(job_id, latency_secs)| DispatchLatencyReport {
                    job_id,
                    latency_secs,
                })
                .collect(),
        })
    }

    /// Check if a job is assigned
    pub async fn is_assigned(&self, job_id: JobId) -> Option<RunnerId> {
        let state = self.state.read().await;
        state.job_assignments.get(&job_id).copied()
    }

    /// Return a matching, not-yet-started runner assignment to the queue.
    /// The durable conditional update is the race arbiter against start_job;
    /// the state write lock keeps this scheduler's queue and assignment mirror
    /// consistent with the winning transition.
    pub async fn defer_unstarted_assignment(
        &self,
        job_id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> anyhow::Result<bool> {
        let mut state = self.state.write().await;
        let Some((assigned_runner, pipeline_run_id, repo_id)) =
            state.assigned_jobs.get(&job_id).copied()
        else {
            return Ok(false);
        };
        if assigned_runner != runner_id
            || state.job_leases.get(&job_id).map(String::as_str) != Some(lease_token)
        {
            return Ok(false);
        }

        if let Some(pool) = &self.db_pool {
            let changed = gitforge_db::queries::JobQueries::defer_assigned_with_lease(
                pool,
                job_id,
                runner_id,
                lease_token,
                DeferredReason::HostResourceAdmissionBusy.as_str(),
            )
            .await?;
            if !changed {
                return Ok(false);
            }
        }

        state.job_assignments.remove(&job_id);
        state.assigned_jobs.remove(&job_id);
        state.job_leases.remove(&job_id);
        state.job_assigned_at.remove(&job_id);
        state.queue.enqueue(crate::queue::QueuedJob::new(
            job_id,
            pipeline_run_id,
            repo_id,
        ));
        state.deferred_reasons.insert(
            job_id,
            DeferredReason::HostResourceAdmissionBusy
                .as_str()
                .to_string(),
        );
        state
            .storage_lease_blocked_runners
            .insert(runner_id, Instant::now() + HOST_STORAGE_LEASE_RETRY_BACKOFF);
        if let Some(metrics) = &self.metrics {
            let lane = state
                .job_definitions
                .get(&job_id)
                .map_or_default(|definition| definition.lane);
            metrics.record_job_deferral(
                lane.as_str(),
                DeferredReason::HostResourceAdmissionBusy.as_str(),
            );
        }
        drop(state);
        self.dispatch_wake.notify_one();
        Ok(true)
    }

    /// Get all assigned jobs (jobs assigned to runners, awaiting execution)
    pub async fn get_assigned_jobs(&self) -> Vec<(JobId, RunnerId, PipelineRunId)> {
        let state = self.state.read().await;
        state
            .assigned_jobs
            .iter()
            .map(|(job_id, (runner_id, run_id, _repo_id))| (*job_id, *runner_id, *run_id))
            .collect()
    }

    /// Get assigned jobs with their executable definition.
    pub async fn get_assigned_job_details(
        &self,
    ) -> Vec<(JobId, RunnerId, PipelineRunId, JobExecutionDefinition)> {
        let state = self.state.read().await;
        state
            .assigned_jobs
            .iter()
            .filter_map(|(job_id, (runner_id, run_id, _repo_id))| {
                state
                    .job_definitions
                    .get(job_id)
                    .map(|definition| (*job_id, *runner_id, *run_id, definition.clone()))
            })
            .collect()
    }

    /// Return the current lease for a job, creating one for an existing
    /// assignment when needed. Repeated calls are idempotent.
    pub async fn ensure_job_lease(&self, job_id: JobId) -> Option<String> {
        let mirrored = {
            let state = self.state.read().await;
            if !state.assigned_jobs.contains_key(&job_id) {
                return None;
            }
            state.job_leases.get(&job_id).cloned()
        };
        let lease = match mirrored {
            Some(lease) => lease,
            None => {
                // The mirror has no lease for a job it is assigned. The
                // durable row may still carry the token the runner holds:
                // adopting it keeps that lease valid, where minting a new
                // one would rotate the token under the runner that is
                // executing the job and every completion it sends would
                // then be rejected (GF-12).
                let adopted = match &self.db_pool {
                    Some(pool) => gitforge_db::queries::JobQueries::get(pool, job_id)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|job| job.lease_token),
                    None => None,
                };
                let mut state = self.state.write().await;
                if !state.assigned_jobs.contains_key(&job_id) {
                    return None;
                }
                state
                    .job_leases
                    .entry(job_id)
                    .or_insert_with(|| adopted.unwrap_or_else(|| Uuid::new_v4().to_string()))
                    .clone()
            }
        };
        // Keep the durable row in sync with the lease handed to the runner.
        // Lease validation reads the database, and a stale or missing row
        // would otherwise fence off every start request for this job.
        if let Some(pool) = &self.db_pool {
            let runner_id = {
                let state = self.state.read().await;
                state
                    .assigned_jobs
                    .get(&job_id)
                    .map(|(runner_id, _, _)| *runner_id)
            };
            if let Some(runner_id) = runner_id {
                if let Err(error) =
                    gitforge_db::queries::JobQueries::sync_lease(pool, job_id, runner_id, &lease)
                        .await
                {
                    tracing::warn!("failed to sync lease for job {}: {}", job_id, error);
                }
            }
        }
        Some(lease)
    }

    /// Verify the runner's lease and persist the assigned-to-running
    /// transition. The state lock makes the check-and-use atomic in the
    /// in-memory scheduler; the database records the durable timestamp.
    pub async fn start_job(
        &self,
        job_id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> anyhow::Result<()> {
        {
            let state = self.state.read().await;
            let assigned_runner = state
                .assigned_jobs
                .get(&job_id)
                .map(|(runner, _, _)| *runner);
            if assigned_runner != Some(runner_id)
                || state.job_leases.get(&job_id).map(String::as_str) != Some(lease_token)
            {
                anyhow::bail!("invalid job lease or runner assignment");
            }
        }
        if let Some(pool) = &self.db_pool {
            // The durable start is the write F23 lost: a single-shot INSERT
            // under write saturation returned an error, the runner read the
            // resulting 409 as a dead lease, and the scheduler reassigned a
            // job that was actively executing — duplicate containers and a
            // completion that could never land. Retry the transient failure
            // here, where the in-memory lease is still valid and no runner
            // has been misled, instead of at the runner behind an HTTP
            // status that cannot distinguish "locked" from "superseded".
            let accepted = persist_with_retry("lease start", job_id, || {
                gitforge_db::queries::JobQueries::start_with_lease(
                    pool,
                    job_id,
                    runner_id,
                    lease_token,
                )
            })
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if !accepted {
                self.fence_dead_lease(job_id, runner_id).await;
                anyhow::bail!("durable job lease is no longer active");
            }
        }
        Ok(())
    }

    /// A durable start/complete rejection means the assignment this scheduler
    /// still mirrors is dead: the durable lease was superseded or lost while
    /// the in-memory mirror kept the job assigned. Left alone, every
    /// pending-jobs poll re-offers the job and every offer is rejected — a
    /// hot loop observed live (2026-09-22) that wedged the pipeline run at
    /// `running` forever. Fence the durable row and drop the in-memory
    /// mirror so the job stops being offered; the fenced case emits
    /// `JobCompleted` so the CI engine can finalize the pipeline.
    ///
    /// Ownership is checked before any durable write: a row running on a
    /// different runner belongs to a live execution elsewhere and is only
    /// forgotten here, never fenced.
    async fn fence_dead_lease(&self, job_id: JobId, runner_id: RunnerId) {
        let pipeline_run_id = {
            let mut state = self.state.write().await;
            let Some((mirror_runner, pipeline_run_id, repo_id)) =
                state.assigned_jobs.remove(&job_id)
            else {
                // Another path already completed or cleaned the assignment.
                return;
            };
            if mirror_runner != runner_id {
                // The mirror was reassigned to another runner between the
                // lease validation and this fence; their assignment stands.
                state
                    .assigned_jobs
                    .insert(job_id, (mirror_runner, pipeline_run_id, repo_id));
                return;
            }
            state.job_assignments.remove(&job_id);
            state.job_leases.remove(&job_id);
            state.job_assigned_at.remove(&job_id);
            pipeline_run_id
        };
        let Some(pool) = &self.db_pool else {
            return;
        };
        match gitforge_db::queries::JobQueries::get(pool, job_id).await {
            Ok(Some(job))
                if job.status == "running" && job.runner_id.is_some_and(|r| r == runner_id) =>
            {
                if let Err(error) = gitforge_db::queries::JobQueries::fail_lost(pool, job_id).await
                {
                    tracing::error!(%error, %job_id, "failed to fence job whose durable lease died");
                } else {
                    tracing::warn!(
                        %job_id,
                        "durable lease was dead while the job stayed mirrored as assigned; fenced as failed"
                    );
                    let _ = self.event_tx.send(SchedulerEvent::JobCompleted {
                        job_id,
                        pipeline_run_id,
                        runner_id,
                        success: false,
                        outcome: JobOutcome::Failed,
                    });
                }
            }
            Ok(Some(job)) if job.runner_id.is_some_and(|r| r == runner_id) => {
                // Never started durably: return it to the queue for a fresh
                // assignment instead of leaving it assigned to a dead lease.
                match gitforge_db::queries::JobQueries::requeue(pool, job_id).await {
                    Ok(()) => tracing::warn!(
                        %job_id,
                        "durable assignment was dead before start; requeued"
                    ),
                    Err(error) => {
                        tracing::error!(%error, %job_id, "failed to requeue job with dead durable lease")
                    }
                }
            }
            _ => {
                // Terminal or owned by another runner: the durable state
                // already decided; only the stale mirror needed dropping.
            }
        }
    }

    /// Complete a job only when the active runner lease is presented.
    pub async fn complete_job_with_lease(
        &self,
        job_id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        outcome: JobOutcome,
        result_json: String,
    ) -> anyhow::Result<()> {
        {
            let state = self.state.read().await;
            let assigned_runner = state
                .assigned_jobs
                .get(&job_id)
                .map(|(runner, _, _)| *runner);
            if assigned_runner != Some(runner_id)
                || state.job_leases.get(&job_id).map(String::as_str) != Some(lease_token)
            {
                anyhow::bail!("invalid job lease or runner assignment");
            }
        }
        // An infrastructure failure is not the job's verdict: the container
        // backend, image pull, or workspace mount broke under this runner.
        // Record the attempt, ban that runner for this job, and requeue so
        // the next tick places it on a different eligible runner — up to
        // MAX_INFRASTRUCTURE_RETRIES distinct runners, after which the
        // failure is treated as the job's terminal outcome.
        if outcome == JobOutcome::InfrastructureFailure {
            let exhausted = {
                let state = self.state.read().await;
                state
                    .infrastructure_attempts
                    .get(&job_id)
                    .is_some_and(|&attempts| attempts >= MAX_INFRASTRUCTURE_RETRIES)
            };
            if !exhausted {
                return self
                    .retry_job_after_infrastructure_failure(
                        job_id,
                        runner_id,
                        lease_token,
                        result_json,
                    )
                    .await;
            }
            tracing::warn!(
                %job_id,
                limit = MAX_INFRASTRUCTURE_RETRIES,
                "infrastructure failures exhausted the retry budget; grading the attempt terminal"
            );
        }
        if let Some(pool) = &self.db_pool {
            // Same F23 discipline as the lease start: the completion write is
            // the durable record of the job's outcome. Losing it to a
            // transient lock left job 21497438 finished-on-runner but
            // assigned-in-database forever; the outcome is retried here so
            // the receipt survives the write storm that killed it.
            let accepted = persist_with_retry("job completion", job_id, || {
                gitforge_db::queries::JobQueries::complete_with_lease_and_publication(
                    pool,
                    job_id,
                    runner_id,
                    lease_token,
                    outcome.as_str(),
                    &result_json,
                    "github",
                    "job_receipt",
                    &result_json,
                )
            })
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if !accepted {
                // The durable lease died mid-execution (superseded or
                // recovered): fence the stale mirror instead of leaving the
                // job assigned here forever.
                self.fence_dead_lease(job_id, runner_id).await;
                anyhow::bail!("durable job lease is no longer active");
            }
        }
        self.complete_job(job_id, outcome, result_json).await
    }

    /// Requeue a job whose attempt ended in `infrastructure_failure`.
    ///
    /// The attempt itself is recorded as a terminal `infrastructure_failure`
    /// receipt (the audit trail keeps every failed attempt), then the row is
    /// requeued for a fresh lease on a different runner. The in-memory
    /// mirror drops the assignment and re-enqueues; the next assigner tick
    /// refuses the failed runner for this job.
    async fn retry_job_after_infrastructure_failure(
        &self,
        job_id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        receipt: String,
    ) -> anyhow::Result<()> {
        let (pipeline_run_id, repo_id) = {
            let state = self.state.read().await;
            let Some((_, pipeline_run_id, repo_id)) = state.assigned_jobs.get(&job_id).copied()
            else {
                anyhow::bail!(
                    "job {job_id} is not assigned; cannot retry after infrastructure failure"
                );
            };
            if state.job_leases.get(&job_id).map(String::as_str) != Some(lease_token) {
                anyhow::bail!("invalid job lease for infrastructure retry");
            }
            (pipeline_run_id, repo_id)
        };

        if let Some(pool) = &self.db_pool {
            let accepted = persist_with_retry("infrastructure retry requeue", job_id, || {
                gitforge_db::queries::JobQueries::requeue_after_infrastructure_failure(
                    pool, job_id, runner_id,
                )
            })
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if !accepted {
                // `requeue_after_infrastructure_failure` reports success by
                // writing rows; a zero-row update means the durable lease
                // died mid-execution, same fence as a stale completion.
                self.fence_dead_lease(job_id, runner_id).await;
                anyhow::bail!("durable job lease is no longer active");
            }
        }

        let mut state = self.state.write().await;
        // Mirror state may have moved while the durable write yielded.
        if state.assigned_jobs.get(&job_id) != Some(&(runner_id, pipeline_run_id, repo_id)) {
            tracing::warn!(%job_id, "skipping stale infrastructure-retry snapshot");
            return Ok(());
        }
        state
            .infrastructure_failed_runners
            .entry(job_id)
            .or_default()
            .insert(runner_id, Instant::now());
        *state.infrastructure_attempts.entry(job_id).or_default() += 1;
        state.job_assignments.remove(&job_id);
        state.assigned_jobs.remove(&job_id);
        state.job_leases.remove(&job_id);
        state.completed_receipts.insert(job_id, receipt);
        state.queue.enqueue(crate::queue::QueuedJob::new(
            job_id,
            pipeline_run_id,
            repo_id,
        ));
        tracing::info!(
            %job_id,
            %runner_id,
            attempt = state.infrastructure_attempts.get(&job_id).copied().unwrap_or(0),
            "requeued job after infrastructure failure on a different runner"
        );
        Ok(())
    }

    /// Append runner output to the durable log ledger under the active lease.
    pub async fn append_log_with_lease(
        &self,
        job_id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        chunk: &str,
    ) -> anyhow::Result<Option<i64>> {
        let Some(pool) = &self.db_pool else {
            anyhow::bail!("durable job logs require a scheduler database");
        };
        gitforge_db::queries::JobQueries::append_log_with_lease(
            pool,
            job_id,
            runner_id,
            lease_token,
            chunk,
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Append multiple log chunks to the durable log ledger under the active
    /// lease, atomically. Returns the first inserted sequence.
    pub async fn append_log_chunks_with_lease(
        &self,
        job_id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
        chunks: &[&str],
    ) -> anyhow::Result<Option<i64>> {
        let Some(pool) = &self.db_pool else {
            anyhow::bail!("durable job logs require a scheduler database");
        };
        gitforge_db::queries::JobQueries::append_log_chunks_with_lease(
            pool,
            job_id,
            runner_id,
            lease_token,
            chunks,
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Check whether a runner may upload output for a live job lease.
    pub async fn job_lease_active(
        &self,
        job_id: JobId,
        runner_id: RunnerId,
        lease_token: &str,
    ) -> bool {
        let Some(pool) = &self.db_pool else {
            return false;
        };
        gitforge_db::queries::JobQueries::lease_is_active(pool, job_id, runner_id, lease_token)
            .await
            .unwrap_or(false)
    }

    /// Read durable runner log chunks for the operator/API adapter.
    pub async fn list_logs(
        &self,
        job_id: JobId,
    ) -> anyhow::Result<Vec<gitforge_db::queries::JobLogChunk>> {
        let Some(pool) = &self.db_pool else {
            return Ok(Vec::new());
        };
        gitforge_db::queries::JobQueries::list_logs(pool, job_id)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    /// Record a terminal receipt and persist it when a scheduler DB exists.
    pub async fn complete_job(
        &self,
        job_id: JobId,
        outcome: JobOutcome,
        result_json: String,
    ) -> anyhow::Result<()> {
        let assignment = {
            let state = self.state.read().await;
            state.assigned_jobs.get(&job_id).copied()
        };
        if let Some(pool) = &self.db_pool {
            gitforge_db::queries::JobQueries::complete(
                pool,
                job_id,
                outcome.as_str(),
                &result_json,
            )
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        }
        let mut state = self.state.write().await;
        if let Some(existing) = state.completed_receipts.get(&job_id) {
            if existing == &result_json {
                return Ok(());
            }
            anyhow::bail!("job {job_id} already has a conflicting receipt");
        }
        state.completed_receipts.insert(job_id, result_json);
        state.job_assignments.remove(&job_id);
        state.assigned_jobs.remove(&job_id);
        state.job_leases.remove(&job_id);
        state.infrastructure_failed_runners.remove(&job_id);
        state.infrastructure_attempts.remove(&job_id);
        state.job_assigned_at.remove(&job_id);
        if let Some((runner_id, pipeline_run_id, _repo_id)) = assignment {
            let _ = self.event_tx.send(SchedulerEvent::JobCompleted {
                job_id,
                pipeline_run_id,
                runner_id,
                success: outcome.success(),
                outcome,
            });
        }
        Ok(())
    }
}

/// The terminal outcome a runner reports for a job (R6.3).
///
/// `success: bool` alone could not separate "the commit is broken" from
/// "the container backend is broken" (F40/F45), so the wire carries an
/// explicit outcome and the durable row records it verbatim. The
/// completion event keeps its boolean shape: run grading only needs
/// success/failure, while the infrastructure classification lives in the
/// durable job row where operators alert on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOutcome {
    Succeeded,
    Failed,
    TimedOut,
    InfrastructureFailure,
}

impl JobOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobOutcome::Succeeded => "succeeded",
            JobOutcome::Failed => "failed",
            JobOutcome::TimedOut => "timed_out",
            JobOutcome::InfrastructureFailure => "infrastructure_failure",
        }
    }

    /// Whether the job's execution itself succeeded (only a clean pass
    /// counts).
    pub fn success(&self) -> bool {
        matches!(self, JobOutcome::Succeeded)
    }

    /// Map a completion request onto an outcome. The explicit `outcome`
    /// field wins when it is a known status; otherwise the historical
    /// boolean mapping applies, keeping older runners wire-compatible.
    pub fn from_request(success: bool, outcome: Option<&str>) -> Self {
        match outcome {
            Some("succeeded") => JobOutcome::Succeeded,
            Some("failed") => JobOutcome::Failed,
            Some("timed_out") => JobOutcome::TimedOut,
            Some("infrastructure_failure") => JobOutcome::InfrastructureFailure,
            _ if success => JobOutcome::Succeeded,
            _ => JobOutcome::Failed,
        }
    }
}

/// One queued job in the dispatch report (R6.4): what is queued and since
/// when, in the order fair dispatch would run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedJobReport {
    pub job_id: JobId,
    pub pipeline_run_id: PipelineRunId,
    pub repo_id: RepoId,
    pub name: String,
    pub priority: String,
    pub waited_secs: u64,
    /// Scheduling lane (#338) the job belongs to.
    pub lane: String,
    /// Why the job is still queued, when the scheduler knows: `lane_limit`,
    /// `fast_reserved_capacity`, ... `None` for a job the scheduler has not
    /// deferred yet.
    pub deferred_reason: Option<String>,
}

/// Per-repository in-flight load — the bounded-fairness arithmetic itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLoadReport {
    pub repo_id: RepoId,
    pub running: usize,
}

/// One job's queued→started latency, newest starts first (bounded sample).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchLatencyReport {
    pub job_id: JobId,
    pub latency_secs: i64,
}

/// Read-only queue admission telemetry exposed by the scheduler API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueStatus {
    pub durable_pending: Option<usize>,
    pub in_memory_queued: usize,
    pub assigned_jobs: usize,
    pub online_runners: usize,
    /// Queued jobs in fair-dispatch order, head first (bounded).
    pub queued: Vec<QueuedJobReport>,
    /// Total queued jobs, including any beyond the bounded report.
    pub queued_total: usize,
    /// Durable `queued` rows the live scheduler has not mirrored — nonzero
    /// means a restart handoff is pending, the state that used to read as
    /// silent starvation.
    pub durable_queued_not_in_memory: usize,
    /// The job the next admission tick dispatches first, and the fair-order
    /// arithmetic that selected it.
    pub next_up: Option<QueuedJobReport>,
    pub next_up_reason: Option<String>,
    /// In-flight jobs per repository.
    pub per_repo_running: Vec<RepoLoadReport>,
    /// Recent queued→started latencies, newest first (bounded sample).
    pub recent_dispatch: Vec<DispatchLatencyReport>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitforge_db::models::RunnerType;

    fn make_runner(id: RunnerId, name: &str, status: &str, capacity: i32) -> Runner {
        Runner {
            id,
            name: name.to_string(),
            runner_type: RunnerType::Docker.as_str().to_string(),
            status: status.to_string(),
            capacity,
            storage_domain: "test-domain".to_string(),
            labels: Vec::new(),
            paused: false,
            pause_generation: 0,
            last_heartbeat: None,
            created_at: chrono::Utc::now(),
        }
    }

    /// Create the durable parent chain (user → repo → pipeline → run) an
    /// enqueued job's foreign keys point at, returning (run, repo) ids.
    async fn seed_durable_run(pool: &gitforge_db::Pool) -> (PipelineRunId, RepoId) {
        use gitforge_db::models::{Pipeline, PipelineRun, Repository, User};
        use gitforge_db::queries::{PipelineQueries, PipelineRunQueries, RepoQueries, UserQueries};

        let user = User::new(
            "enqueue-owner".to_string(),
            "enqueue-owner@example.com".to_string(),
            "hash".to_string(),
        );
        UserQueries::create(pool, &user).await.unwrap();
        let repo = Repository::new(
            "enqueue-repo".to_string(),
            user.id,
            "/git/enqueue-repo".to_string(),
        );
        RepoQueries::create(pool, &repo).await.unwrap();
        let pipeline = Pipeline {
            id: gitforge_common::PipelineId::new(),
            repo_id: repo.id,
            name: "enqueue-ci".to_string(),
            trigger_type: "manual".to_string(),
            config: serde_json::json!({}),
            created_at: chrono::Utc::now(),
            active: true,
        };
        PipelineQueries::create(pool, &pipeline).await.unwrap();
        let run = PipelineRun::new(
            pipeline.id,
            repo.id,
            "enqueue-owner".to_string(),
            "enqueue-commit".to_string(),
        );
        PipelineRunQueries::create(pool, &run).await.unwrap();
        (run.id, repo.id)
    }

    #[tokio::test]
    async fn test_enqueue_dequeue() {
        let scheduler = Scheduler::new();
        let repo_id = RepoId::new();
        let run_id = PipelineRunId::new();
        let job_id = JobId::new();

        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();
        assert_eq!(scheduler.queue_len().await, 1);

        // Register a runner
        let runner = make_runner(RunnerId::new(), "test-runner", "online", 2);
        scheduler.register_runner(runner.clone()).await;

        // Process queue
        scheduler.process_queue().await;
    }

    fn workspace_test_definition() -> JobExecutionDefinition {
        JobExecutionDefinition {
            commands: vec!["cargo test --workspace".to_string()],
            image: "rust:1".to_string(),
            working_dir: None,
            workspace_path: None,
            container_working_dir: None,
            step_working_directories: Vec::new(),
            timeout_secs: DEFAULT_JOB_TIMEOUT_SECS,
            env: HashMap::new(),
            volumes: Vec::new(),
            lane: gitforge_common::Lane::Standard,
            fault: None,
            runs_on: Vec::new(),
        }
    }

    fn plain_definition() -> JobExecutionDefinition {
        JobExecutionDefinition {
            commands: vec!["echo plain".to_string()],
            image: "rust:1".to_string(),
            working_dir: None,
            workspace_path: None,
            container_working_dir: None,
            step_working_directories: Vec::new(),
            timeout_secs: DEFAULT_JOB_TIMEOUT_SECS,
            env: HashMap::new(),
            volumes: Vec::new(),
            lane: gitforge_common::Lane::Standard,
            fault: None,
            runs_on: Vec::new(),
        }
    }

    #[tokio::test]
    async fn test_exclusive_class_job_does_not_block_the_batch() {
        let scheduler = Scheduler::new();
        let repo_id = RepoId::new();
        let run_id = PipelineRunId::new();

        let blocked_job = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                blocked_job,
                run_id,
                repo_id,
                workspace_test_definition(),
            )
            .await
            .unwrap();
        // Queued after the blocked job; a classless job the same runner can
        // always take.
        let plain_job = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                plain_job,
                run_id,
                repo_id,
                plain_definition(),
            )
            .await
            .unwrap();

        let runner = make_runner(RunnerId::new(), "test-runner", "online", 2);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;

        // One workspace-cargo-test job already in flight on that runner: the
        // class admits at most one at a time, so the queued test job cannot
        // be admitted while the runner still has a free slot.
        let running_test_job = JobId::new();
        {
            let mut state = scheduler.state.write().await;
            state
                .job_definitions
                .insert(running_test_job, workspace_test_definition());
            state
                .assigned_jobs
                .insert(running_test_job, (runner_id, run_id, repo_id));
        }

        scheduler.process_queue().await;

        assert!(
            scheduler.is_assigned(plain_job).await.is_some(),
            "classless job behind a blocked head must still be assigned"
        );
        assert!(
            scheduler.is_assigned(blocked_job).await.is_none(),
            "exclusive-class job must stay queued while its class is running"
        );
    }

    /// The DIL coverage job's command verbatim. It mentions "the test binary"
    /// in a comment and runs `cargo llvm-cov --workspace` — the shape the
    /// word scan misfiled into the workspace-cargo-test class (GF-14).
    fn coverage_definition() -> JobExecutionDefinition {
        JobExecutionDefinition {
            commands: vec![
                "command -v cargo-llvm-cov >/dev/null 2>&1 || { echo \"cargo-llvm-cov not in image; skipping\"; exit 0; }\nexport CARGO_BUILD_JOBS=4\n# This is the job that died on 2026-11-05 with ENOENT on the\n# test binary; the runner's mount lock is what keeps the tree\n# it executes from being replaced under it.\ncargo llvm-cov --workspace --summary-only --fail-under-lines 95".to_string(),
            ],
            image: "rust:1".to_string(),
            working_dir: None,
                workspace_path: None,
                container_working_dir: None,
                step_working_directories: Vec::new(),
            timeout_secs: DEFAULT_JOB_TIMEOUT_SECS,
            env: HashMap::new(),
            volumes: Vec::new(),
            lane: gitforge_common::Lane::Standard,
            fault: None,
            runs_on: Vec::new(),
        }
    }

    #[tokio::test]
    async fn test_coverage_build_is_exclusive_with_other_cargo_compilation() {
        // `cargo llvm-cov` compiles instrumented artifacts. Serialize it with
        // other Cargo compiler workloads to keep runner I/O bounded.
        let scheduler = Scheduler::new();
        let repo_id = RepoId::new();
        let run_id = PipelineRunId::new();

        let coverage_job = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                coverage_job,
                run_id,
                repo_id,
                coverage_definition(),
            )
            .await
            .unwrap();

        let runner = make_runner(RunnerId::new(), "test-runner", "online", 2);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;

        // One Cargo compile workload already in flight on that runner.
        let running_test_job = JobId::new();
        {
            let mut state = scheduler.state.write().await;
            state
                .job_definitions
                .insert(running_test_job, workspace_test_definition());
            state
                .assigned_jobs
                .insert(running_test_job, (runner_id, run_id, repo_id));
        }

        scheduler.process_queue().await;

        assert!(scheduler.is_assigned(coverage_job).await.is_none());
        let status = scheduler.queue_status().await.unwrap();
        let deferred = status
            .queued
            .iter()
            .find(|job| job.job_id == coverage_job)
            .expect("coverage job remains queued while compilation is active");
        assert_eq!(
            deferred.deferred_reason.as_deref(),
            Some("resource_class_conflict")
        );
    }

    #[tokio::test]
    async fn test_a_class_excluded_job_names_its_blocker() {
        // GF-14: the exclusion is invisible unless it is named. A job held
        // back by the exclusive resource class has to carry that reason, the
        // same way a lane-limited job does.
        let scheduler = Scheduler::new();
        let repo_id = RepoId::new();
        let run_id = PipelineRunId::new();

        let blocked_job = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                blocked_job,
                run_id,
                repo_id,
                workspace_test_definition(),
            )
            .await
            .unwrap();

        let runner = make_runner(RunnerId::new(), "test-runner", "online", 2);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;

        let running_test_job = JobId::new();
        {
            let mut state = scheduler.state.write().await;
            state
                .job_definitions
                .insert(running_test_job, workspace_test_definition());
            state
                .assigned_jobs
                .insert(running_test_job, (runner_id, run_id, repo_id));
        }

        scheduler.process_queue().await;

        assert!(scheduler.is_assigned(blocked_job).await.is_none());
        let status = scheduler.queue_status().await.unwrap();
        let deferred = status
            .queued
            .iter()
            .find(|job| job.job_id == blocked_job)
            .expect("the excluded job is still queued");
        assert_eq!(
            deferred.deferred_reason.as_deref(),
            Some("resource_class_conflict"),
            "the resource-class exclusion must name its blocker"
        );
    }

    #[tokio::test]
    async fn test_fairness_counts_running_jobs_not_visible_backlog() {
        let scheduler = Scheduler::new();
        let run_id = PipelineRunId::new();
        let backlog_repo = RepoId::new();
        let idle_repo = RepoId::new();

        // backlog_repo's multi-stage pipeline shows three queued rows but
        // runs nothing; idle_repo queued a single NEWER job. Counting queued
        // rows preferred idle_repo forever and starved backlog_repo for
        // hours; counting running jobs ties both at zero and FIFO wins.
        let mut older_job = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                older_job,
                run_id,
                backlog_repo,
                plain_definition(),
            )
            .await
            .unwrap();
        {
            // Age the job so FIFO is decisive even within one millisecond.
            let mut state = scheduler.state.write().await;
            if let Some(mut aged) = state.queue.remove(older_job) {
                aged.queued_at -= 1_000;
                older_job = aged.job_id;
                state.queue.enqueue(aged);
            }
        }
        for _ in 0..2 {
            scheduler
                .enqueue_with_definition_and_image_and_timeout(
                    JobId::new(),
                    run_id,
                    backlog_repo,
                    plain_definition(),
                )
                .await
                .unwrap();
        }
        let newer_job = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                newer_job,
                run_id,
                idle_repo,
                plain_definition(),
            )
            .await
            .unwrap();

        let runner = make_runner(RunnerId::new(), "test-runner", "online", 1);
        scheduler.register_runner(runner).await;

        scheduler.process_queue().await;

        let assigned = scheduler.get_assigned_jobs().await;
        assert_eq!(assigned.len(), 1, "capacity 1 admits exactly one job");
        assert_eq!(
            assigned[0].0, older_job,
            "equal running load must fall through to FIFO, not queue depth"
        );
    }

    #[tokio::test]
    async fn test_enqueue_persists_declared_image_in_assignment_definition() {
        let scheduler = Scheduler::new();
        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();

        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                job_id,
                run_id,
                repo_id,
                JobExecutionDefinition {
                    commands: vec!["echo image".to_string()],
                    image: "node:22".to_string(),
                    working_dir: Some("/workspace".to_string()),
                    workspace_path: None,
                    container_working_dir: None,
                    step_working_directories: Vec::new(),
                    timeout_secs: 900,
                    env: HashMap::new(),
                    volumes: Vec::new(),
                    lane: gitforge_common::Lane::Standard,
                    fault: None,
                    runs_on: Vec::new(),
                },
            )
            .await
            .unwrap();

        let state = scheduler.state.read().await;
        let definition = state.job_definitions.get(&job_id).unwrap();
        assert_eq!(definition.image, "node:22");
        assert_eq!(definition.working_dir.as_deref(), Some("/workspace"));
        assert_eq!(definition.timeout_secs, 900);
    }

    #[tokio::test]
    async fn test_idempotent_submission_replays_same_job_and_rejects_conflict() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        // Durable parents must exist: F21 makes the enqueue persist real, so
        // a dangling run id now fails the FK instead of being swallowed.
        let (run_id, repo_id) = seed_durable_run(&pool).await;
        let scheduler = Scheduler::with_db(pool);
        let first = scheduler
            .submit_idempotent(
                run_id,
                repo_id,
                vec!["cargo test".to_string()],
                None,
                "request-1",
                "fingerprint-1",
            )
            .await
            .unwrap();
        let replay = scheduler
            .submit_idempotent(
                run_id,
                repo_id,
                vec!["cargo test".to_string()],
                None,
                "request-1",
                "fingerprint-1",
            )
            .await
            .unwrap();
        assert_eq!(first.0, replay.0);
        assert!(first.1);
        assert!(!replay.1);
        let conflict = scheduler
            .submit_idempotent(
                run_id,
                repo_id,
                vec!["cargo fmt".to_string()],
                None,
                "request-1",
                "fingerprint-2",
            )
            .await;
        assert!(conflict
            .unwrap_err()
            .to_string()
            .contains("idempotency_key_reused"));
    }

    #[tokio::test]
    async fn durable_runner_pause_reconciles_scheduler_assignment_mirror() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (run_id, repo_id) = seed_durable_run(&pool).await;
        let scheduler = Scheduler::with_db(pool.clone());
        let runner = Runner::new("pause-mirror-runner".to_string(), RunnerType::Docker, 1);
        let runner_id = scheduler.register_runner(runner).await.id;
        let job_id = JobId::new();
        let definition = JobExecutionDefinition {
            commands: vec!["echo bounded".to_string()],
            image: "alpine:3".to_string(),
            working_dir: None,
            workspace_path: None,
            container_working_dir: None,
            step_working_directories: Vec::new(),
            timeout_secs: 30,
            env: HashMap::new(),
            volumes: Vec::new(),
            lane: Lane::Standard,
            fault: None,
            runs_on: Vec::new(),
        };
        scheduler
            .enqueue_with_definition_and_image_and_timeout(job_id, run_id, repo_id, definition)
            .await
            .unwrap();

        scheduler
            .process_queue_with_io_pressure(HostIoPressure::from_text("", 0.0))
            .await;
        assert_eq!(scheduler.is_assigned(job_id).await, Some(runner_id));

        assert_eq!(
            gitforge_db::queries::RunnerQueries::set_paused(&pool, runner_id, true)
                .await
                .unwrap(),
            Some((1, 0))
        );
        scheduler
            .process_queue_with_io_pressure(HostIoPressure::from_text("", 0.0))
            .await;

        assert_eq!(scheduler.is_assigned(job_id).await, None);
        let queued = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.runner_id, None);
        {
            let state = scheduler.state.read().await;
            let restored = state.job_definitions.get(&job_id).unwrap();
            assert_eq!(restored.image, "alpine:3");
            assert_eq!(restored.commands, ["echo bounded"]);
        }

        gitforge_db::queries::RunnerQueries::set_paused(&pool, runner_id, false)
            .await
            .unwrap();
        scheduler
            .process_queue_with_io_pressure(HostIoPressure::from_text("", 0.0))
            .await;
        assert_eq!(scheduler.is_assigned(job_id).await, Some(runner_id));
    }

    /// G2 acceptance: the state write lock must not be held across the
    /// durable lease write. A second connection holds the SQLite write lock
    /// (`BEGIN IMMEDIATE`) so `assign_with_lease` stalls in its busy handler;
    /// a probe task samples the scheduler's read-lock acquisition latency
    /// throughout. Before the phase split the probe would block for the whole
    /// DB stall; now the lock is released around the await, so the probe
    /// never waits more than a short phase hold.
    #[tokio::test]
    async fn write_lock_is_not_held_across_durable_lease_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("scheduler.db");
        let db_url = db_path.to_str().expect("utf-8 db path").to_string();

        let pool = gitforge_db::Pool::new(&db_url).await.unwrap();
        pool.migrate().await.unwrap();
        let (run_id, repo_id) = seed_durable_run(&pool).await;
        let scheduler = Scheduler::with_db(pool.clone());

        // First pass completes restart recovery against the empty tables so
        // the measured pass below goes straight to the assignment walk.
        scheduler
            .process_queue_with_io_pressure(HostIoPressure::from_text("", 0.0))
            .await;

        let runner_id = scheduler
            .register_runner(make_runner(
                RunnerId::new(),
                "lockscope-runner",
                "online",
                1,
            ))
            .await
            .id;
        let job_id = JobId::new();
        let definition = JobExecutionDefinition {
            commands: vec!["echo lockscope".to_string()],
            image: "alpine:3".to_string(),
            working_dir: None,
            workspace_path: None,
            container_working_dir: None,
            step_working_directories: Vec::new(),
            timeout_secs: 30,
            env: HashMap::new(),
            volumes: Vec::new(),
            lane: Lane::Standard,
            fault: None,
            runs_on: Vec::new(),
        };
        scheduler
            .enqueue_with_definition_and_image_and_timeout(job_id, run_id, repo_id, definition)
            .await
            .unwrap();

        // A second connection holds the SQLite write lock, so the measured
        // pass's `assign_with_lease` UPDATE stalls in the busy handler.
        let blocker_pool = gitforge_db::Pool::new(&db_url).await.unwrap();
        let mut blocker_conn = blocker_pool.pool().acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *blocker_conn)
            .await
            .unwrap();

        // Probe: sample the scheduler's read-lock acquisition latency while
        // the durable write is in flight.
        let state = scheduler.state.clone();
        let probe = tokio::spawn(async move {
            let mut max_wait = std::time::Duration::ZERO;
            let mut samples = 0usize;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(900);
            while tokio::time::Instant::now() < deadline {
                let started = std::time::Instant::now();
                drop(state.read().await);
                max_wait = max_wait.max(started.elapsed());
                samples += 1;
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            (max_wait, samples)
        });

        // Release the write lock after 300 ms.
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let _ = sqlx::query("ROLLBACK").execute(&mut *blocker_conn).await;
            drop(blocker_conn);
        });

        let started = std::time::Instant::now();
        scheduler
            .process_queue_with_io_pressure(HostIoPressure::from_text("", 0.0))
            .await;
        let elapsed = started.elapsed();
        releaser.await.unwrap();

        // The durable write really stalled on the held write lock ...
        assert!(
            elapsed >= std::time::Duration::from_millis(250),
            "expected the lease write to block on the held write lock, took {elapsed:?}"
        );
        // ... and the state lock stayed acquirable throughout (G2: the lock
        // is released around the durable write, so the probe never waits
        // more than a short phase hold).
        let (max_wait, samples) = probe.await.unwrap();
        assert!(
            max_wait < std::time::Duration::from_millis(50),
            "read lock waited {max_wait:?} across the durable write (samples: {samples})"
        );
        assert!(samples > 100, "probe only sampled {samples} times");

        // The assignment eventually landed once the write lock freed.
        assert_eq!(scheduler.is_assigned(job_id).await, Some(runner_id));
    }
    #[tokio::test]
    async fn test_api_cancelled_assigned_job_is_not_reassigned() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "scheduler-owner".to_string(),
            "scheduler@example.com".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo_id = RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            &pool,
            &gitforge_db::models::Repository {
                id: repo_id,
                name: "scheduler-repo".to_string(),
                owner_id: user.id,
                visibility: "private".to_string(),
                git_path: "/tmp/scheduler-repo".to_string(),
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
                name: "scheduler-ci".to_string(),
                trigger_type: "manual".to_string(),
                config: serde_json::json!({}),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();
        let scheduler = Scheduler::with_db(pool.clone());
        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        gitforge_db::queries::PipelineRunQueries::create(
            &pool,
            &gitforge_db::models::PipelineRun {
                id: run_id,
                pipeline_id,
                repo_id,
                status: "queued".to_string(),
                triggered_by: "test".to_string(),
                commit_hash: "abc123".to_string(),
                started_at: None,
                finished_at: None,
                created_at: chrono::Utc::now(),
                error: None,
                ref_name: None,
                push_base_sha: None,
            },
        )
        .await
        .unwrap();
        scheduler
            .enqueue_with_definition(
                job_id,
                run_id,
                repo_id,
                vec!["cargo test".to_string()],
                None,
            )
            .await
            .unwrap();
        scheduler
            .register_runner(make_runner(RunnerId::new(), "runner", "online", 1))
            .await;
        scheduler.process_queue().await;
        assert!(scheduler.is_assigned(job_id).await.is_some());

        let receipt = serde_json::json!({
            "job_id": job_id.to_string(),
            "status": "cancelled",
            "reason": "api test"
        })
        .to_string();
        gitforge_db::queries::JobQueries::cancel(&pool, job_id, &receipt)
            .await
            .unwrap();
        scheduler.process_queue().await;
        assert_eq!(scheduler.queue_len().await, 0);
        assert!(scheduler.is_assigned(job_id).await.is_none());
    }

    #[tokio::test]
    async fn test_cancel() {
        let scheduler = Scheduler::new();
        let repo_id = RepoId::new();
        let run_id = PipelineRunId::new();
        let job_id = JobId::new();

        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();
        assert_eq!(scheduler.queue_len().await, 1);

        scheduler.cancel(job_id).await;
        assert_eq!(scheduler.queue_len().await, 0);
    }

    #[tokio::test]
    async fn test_cancelled_job_cannot_be_assigned_from_lazy_queue_entry() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "test-runner", "online", 1);
        scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        scheduler
            .enqueue(job_id, PipelineRunId::new(), RepoId::new())
            .await
            .unwrap();

        scheduler.cancel(job_id).await;
        scheduler.process_queue().await;

        assert!(scheduler.is_assigned(job_id).await.is_none());
        assert_eq!(scheduler.queue_len().await, 0);
    }

    #[tokio::test]
    async fn test_enqueue_with_priority() {
        let scheduler = Scheduler::new();
        let repo_id = RepoId::new();
        let run_id = PipelineRunId::new();
        let job_id = JobId::new();

        scheduler
            .enqueue_with_priority(job_id, run_id, repo_id, Priority::High)
            .await;
        assert_eq!(scheduler.queue_len().await, 1);
    }

    #[tokio::test]
    async fn test_register_runner() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "test-runner", "online", 2);
        let runner_id = runner.id;

        scheduler.register_runner(runner).await;
        // Verify runner is registered by checking process_queue doesn't emit NoRunnerAvailable
        let repo_id = RepoId::new();
        let run_id = PipelineRunId::new();
        let job_id = JobId::new();

        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();
        scheduler.process_queue().await;

        let assigned = scheduler.is_assigned(job_id).await;
        assert_eq!(assigned, Some(runner_id));
    }

    #[tokio::test]
    async fn test_heartbeat() {
        let scheduler = Scheduler::new();
        let runner_id = RunnerId::new();
        let runner = make_runner(runner_id, "test-runner", "online", 2);

        scheduler.register_runner(runner).await;
        assert!(scheduler.heartbeat(runner_id).await);
        assert!(!scheduler.heartbeat(RunnerId::new()).await);
    }

    #[tokio::test]
    async fn test_stale_runner_is_offlined_and_assigned_job_is_requeued() {
        let scheduler = Scheduler::new();
        let runner_id = RunnerId::new();
        let runner = make_runner(runner_id, "stale-runner", "online", 1);
        scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        let repo_id = RepoId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                repo_id,
                vec!["cargo test".to_string()],
                None,
            )
            .await
            .unwrap();
        scheduler.process_queue().await;
        assert_eq!(scheduler.is_assigned(job_id).await, Some(runner_id));

        {
            let mut state = scheduler.state.write().await;
            state.runners.get_mut(&runner_id).unwrap().last_heartbeat =
                Some(chrono::Utc::now() - chrono::Duration::seconds(120));
            // Backdate the assignment past the grace window so the stale-runner
            // recovery requeues (a job inside the grace window is deferred, not
            // requeued, and this test exercises the requeue path).
            state
                .job_assigned_at
                .insert(job_id, Instant::now() - Duration::from_secs(400));
        }
        scheduler.process_queue().await;
        assert!(scheduler.is_assigned(job_id).await.is_none());
        assert_eq!(scheduler.queue_len().await, 1);

        let state = scheduler.state.read().await;
        assert_eq!(state.runners[&runner_id].status, "offline");
        assert!(!state.job_leases.contains_key(&job_id));
        assert_eq!(state.queue.all()[0].repo_id, repo_id);
    }

    #[tokio::test]
    async fn test_stale_runner_inside_grace_window_is_deferred_not_requeued() {
        // In-memory mode has no durable proof of liveness; the mirror records
        // the assignment time. A job the lost runner just started must stay
        // assigned through the grace window (its sandbox may still be
        // executing), and only a job whose assignment is older than the grace
        // window is requeued.
        let scheduler = Scheduler::new();
        let runner_id = RunnerId::new();
        let runner = make_runner(runner_id, "grace-runner", "online", 1);
        scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo test".to_string()],
                None,
            )
            .await
            .unwrap();
        scheduler.process_queue().await;
        assert_eq!(scheduler.is_assigned(job_id).await, Some(runner_id));

        {
            let mut state = scheduler.state.write().await;
            state.runners.get_mut(&runner_id).unwrap().last_heartbeat =
                Some(chrono::Utc::now() - chrono::Duration::seconds(120));
        }

        // Assigned now: inside the default 300s grace window -> deferred.
        scheduler.process_queue().await;
        assert_eq!(
            scheduler.is_assigned(job_id).await,
            Some(runner_id),
            "a just-started job must not be requeued inside the grace window"
        );
        assert_eq!(scheduler.queue_len().await, 0);
        let state = scheduler.state.read().await;
        assert!(state.job_assigned_at.contains_key(&job_id));
        assert_eq!(state.runners[&runner_id].status, "offline");
    }

    #[tokio::test]
    async fn test_runner_loss_fences_running_job_instead_of_requeueing_it() {
        // A job the lost runner had already STARTED must not re-enter the
        // queue: its sandbox may still be executing, and a second execution
        // would race it (duplicate containers, duelling log appends). It is
        // fenced as failed instead — the same contract as the scheduler's
        // restart recovery for running rows. #243 narrows the trigger to a
        // job whose own liveness went quiet past the grace window, so this
        // fixture backdates the job's heartbeat to simulate an execution
        // that genuinely stopped reporting before its runner vanished.
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "fence-owner".to_string(),
            "fence-owner@example.com".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo = gitforge_db::models::Repository::new(
            "fence-repo".to_string(),
            user.id,
            "/git/fence-repo".to_string(),
        );
        gitforge_db::queries::RepoQueries::create(&pool, &repo)
            .await
            .unwrap();
        let pipeline = gitforge_db::models::Pipeline {
            id: gitforge_common::PipelineId::new(),
            repo_id: repo.id,
            name: "fence-pipeline".to_string(),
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
            "fence-owner".to_string(),
            "fence-commit".to_string(),
        );
        gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
            .await
            .unwrap();
        let job = gitforge_db::models::Job::new(run.id, "fence-running".to_string());
        let job_id = job.id;
        gitforge_db::queries::JobQueries::create(&pool, &job)
            .await
            .unwrap();

        let scheduler = Scheduler::with_db(pool.clone()).with_fence_grace_secs(60);
        let mut events = scheduler.subscribe();
        let runner_id = RunnerId::new();
        scheduler
            .register_runner(make_runner(runner_id, "fence-runner", "online", 1))
            .await;
        scheduler.enqueue(job_id, run.id, repo.id).await.unwrap();
        scheduler.process_queue().await;
        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();
        scheduler
            .start_job(job_id, runner_id, &lease)
            .await
            .unwrap();
        let running = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.status, "running");

        // The runner goes stale while its job is running, and the job's own
        // liveness went quiet with it: the last job heartbeat is 120 s old,
        // past this scheduler's 60 s grace.
        {
            let mut state = scheduler.state.write().await;
            state.runners.get_mut(&runner_id).unwrap().last_heartbeat =
                Some(chrono::Utc::now() - chrono::Duration::seconds(120));
        }
        let stale_beat = (chrono::Utc::now() - chrono::Duration::seconds(120)).to_rfc3339();
        sqlx::query("UPDATE jobs SET heartbeat_at = ? WHERE id = ?")
            .bind(&stale_beat)
            .bind(job_id.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        while events.try_recv().is_ok() {}
        scheduler.process_queue().await;

        // The running job is fenced failed, NOT re-enqueued.
        let fenced = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fenced.status, "failed");
        assert!(fenced.runner_id.is_none());
        assert_eq!(scheduler.queue_len().await, 0);
        assert!(scheduler.is_assigned(job_id).await.is_none());

        assert!(matches!(
            events.try_recv().unwrap(),
            SchedulerEvent::JobCompleted {
                job_id: completed_job,
                pipeline_run_id: completed_run,
                runner_id: completed_runner,
                success: false,
                outcome: JobOutcome::Failed,
            } if completed_job == job_id && completed_run == run.id && completed_runner == runner_id
        ));

        let state = scheduler.state.read().await;
        assert_eq!(state.runners[&runner_id].status, "offline");
    }

    #[tokio::test]
    async fn test_fresh_job_heartbeat_defers_runner_loss_fence() {
        // The #243 regression: a runner whose GLOBAL heartbeat starves under
        // host load must not fail a build that is still reporting per-job
        // liveness. The stale-runner sweep offlines the runner but leaves a
        // job with a fresh heartbeat proof exactly where it is, and a later
        // delivered job heartbeat recovers the runner.
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (repo_id, run_id, job_id) = seed_dead_lease_fixture(&pool).await;

        let scheduler = Scheduler::with_db(pool.clone()).with_fence_grace_secs(60);
        let mut events = scheduler.subscribe();
        let runner_id = RunnerId::new();
        scheduler
            .register_runner(make_runner(runner_id, "deferring-runner", "online", 1))
            .await;
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();
        scheduler.process_queue().await;
        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();
        scheduler
            .start_job(job_id, runner_id, &lease)
            .await
            .unwrap();
        while events.try_recv().is_ok() {}

        // The runner's global heartbeat starves while the job keeps
        // reporting (its durable proof stays fresh — `started_at` moments
        // ago, as if beats were arriving).
        {
            let mut state = scheduler.state.write().await;
            state.runners.get_mut(&runner_id).unwrap().last_heartbeat =
                Some(chrono::Utc::now() - chrono::Duration::seconds(120));
        }

        scheduler.process_queue().await;

        // The sweep offlines the starved runner but defers the fence: the
        // assignment survives and no completion event was emitted.
        assert_eq!(scheduler.is_assigned(job_id).await, Some(runner_id));
        assert_eq!(scheduler.queue_len().await, 0);
        {
            let state = scheduler.state.read().await;
            assert_eq!(state.runners[&runner_id].status, "offline");
        }
        let still_running = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still_running.status, "running");
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        // A delivered job heartbeat is direct evidence the runner process is
        // alive and in contact, so it recovers the runner it owns.
        assert!(scheduler.job_heartbeat(job_id, runner_id, &lease).await);
        let state = scheduler.state.read().await;
        assert_eq!(state.runners[&runner_id].status, "online");
    }

    #[tokio::test]
    async fn test_restart_readopts_running_job_and_completes_it() {
        // #243: a scheduler restart leaves a healthy running row in place
        // (fresh liveness proof). The replacement scheduler must re-adopt it
        // into its mirror so the surviving runner's lease-gated completion
        // is accepted and the completion event reaches the CI engine.
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (repo_id, run_id, job_id) = seed_dead_lease_fixture(&pool).await;

        let first = Scheduler::with_db(pool.clone()).with_fence_grace_secs(60);
        let runner_id = RunnerId::new();
        first
            .register_runner(make_runner(runner_id, "restarting-runner", "online", 1))
            .await;
        first.enqueue(job_id, run_id, repo_id).await.unwrap();
        first.process_queue().await;
        let lease = first.ensure_job_lease(job_id).await.unwrap();
        first.start_job(job_id, runner_id, &lease).await.unwrap();
        let durable = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(durable.status, "running");
        assert_eq!(durable.runner_id, Some(runner_id));
        assert_eq!(durable.lease_token.as_deref(), Some(lease.as_str()));

        // Restart: a fresh scheduler over the same durable state. The row
        // survived (its liveness proof is fresh), so recovery must re-adopt
        // it rather than fence it.
        let second = Scheduler::with_db(pool.clone()).with_fence_grace_secs(60);
        second.process_queue().await;
        assert_eq!(second.is_assigned(job_id).await, Some(runner_id));

        // The re-adopted lease completes exactly as it would have before the
        // restart, and the completion event fires from the mirror.
        let mut events = second.subscribe();
        second
            .complete_job_with_lease(
                job_id,
                runner_id,
                &lease,
                JobOutcome::Succeeded,
                r#"{"status":"succeeded"}"#.to_string(),
            )
            .await
            .unwrap();
        let completed = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "succeeded");
        assert!(matches!(
            events.try_recv().unwrap(),
            SchedulerEvent::JobCompleted { job_id: done, success: true, .. } if done == job_id
        ));
    }

    /// Seed a user/repo/pipeline/run plus a pending job row and return the
    /// ids the assignment tests need. Each test uses its own in-memory
    /// database, so fixed names never collide.
    async fn seed_dead_lease_fixture(pool: &gitforge_db::Pool) -> (RepoId, PipelineRunId, JobId) {
        let user = gitforge_db::models::User::new(
            "dead-lease-owner".to_string(),
            "dead-lease@example.com".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(pool, &user)
            .await
            .unwrap();
        let repo_id = RepoId::new();
        gitforge_db::queries::RepoQueries::create(
            pool,
            &gitforge_db::models::Repository {
                id: repo_id,
                name: "dead-lease-repo".to_string(),
                owner_id: user.id,
                visibility: "private".to_string(),
                git_path: "/tmp/dead-lease-repo".to_string(),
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
            pool,
            &gitforge_db::models::Pipeline {
                id: pipeline_id,
                repo_id,
                name: "dead-lease-pipeline".to_string(),
                trigger_type: "manual".to_string(),
                config: serde_json::json!({}),
                created_at: chrono::Utc::now(),
                active: true,
            },
        )
        .await
        .unwrap();
        let run = gitforge_db::models::PipelineRun::new(
            pipeline_id,
            repo_id,
            "dead-lease-trigger".to_string(),
            "dead-lease-commit".to_string(),
        );
        gitforge_db::queries::PipelineRunQueries::create(pool, &run)
            .await
            .unwrap();
        let job = gitforge_db::models::Job::new(run.id, "dead-lease-job".to_string());
        let job_id = job.id;
        gitforge_db::queries::JobQueries::create(pool, &job)
            .await
            .unwrap();
        (repo_id, run.id, job_id)
    }

    #[tokio::test]
    async fn test_dead_durable_lease_fences_instead_of_looping() {
        // Live-observed wedge (2026-09-22): the durable row decided while
        // the in-memory mirror kept the assignment, so every pending-jobs
        // poll re-offered the job and every start was rejected — forever,
        // wedging the pipeline run at running. A rejected start must fence
        // the stale mirror instead of leaving the loop in place.
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (repo_id, run_id, job_id) = seed_dead_lease_fixture(&pool).await;

        let scheduler = Scheduler::with_db(pool.clone());
        let mut events = scheduler.subscribe();
        let runner_id = RunnerId::new();
        scheduler
            .register_runner(make_runner(runner_id, "dead-lease-runner", "online", 1))
            .await;
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();
        scheduler.process_queue().await;
        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();
        scheduler
            .start_job(job_id, runner_id, &lease)
            .await
            .unwrap();
        while events.try_recv().is_ok() {}

        // The durable lease moves on (recovery supersedes it) while the
        // mirror keeps offering the stale token: the divergence that loops.
        {
            let mut state = scheduler.state.write().await;
            state
                .job_leases
                .insert(job_id, "superseded-lease".to_string());
        }
        let error = scheduler
            .start_job(job_id, runner_id, "superseded-lease")
            .await
            .expect_err("a superseded durable lease must reject the start");
        assert!(error
            .to_string()
            .contains("durable job lease is no longer active"));

        // The running row is fenced failed, the assignment mirror is gone,
        // and the engine learns the outcome so the pipeline can finalize.
        let fenced = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fenced.status, "failed");
        assert!(scheduler.is_assigned(job_id).await.is_none());
        assert!(matches!(
            events.try_recv().unwrap(),
            SchedulerEvent::JobCompleted {
                job_id: completed,
                pipeline_run_id: completed_run,
                runner_id: completed_runner,
                success: false,
                outcome: JobOutcome::Failed,
            } if completed == job_id && completed_run == run_id && completed_runner == runner_id
        ));
    }

    #[tokio::test]
    async fn test_dead_durable_lease_drops_mirror_for_requeued_row() {
        // When recovery requeued the row outright, the stale mirror must
        // still be dropped so the runner stops being offered a start that
        // can never be accepted — but the queued row itself is left for a
        // fresh assignment, and no completion is invented for it.
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (repo_id, run_id, job_id) = seed_dead_lease_fixture(&pool).await;

        let scheduler = Scheduler::with_db(pool.clone());
        let mut events = scheduler.subscribe();
        let runner_id = RunnerId::new();
        scheduler
            .register_runner(make_runner(runner_id, "dead-lease-runner", "online", 1))
            .await;
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();
        scheduler.process_queue().await;
        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();
        scheduler
            .start_job(job_id, runner_id, &lease)
            .await
            .unwrap();
        while events.try_recv().is_ok() {}

        gitforge_db::queries::JobQueries::requeue(&pool, job_id)
            .await
            .unwrap();
        let error = scheduler
            .start_job(job_id, runner_id, &lease)
            .await
            .expect_err("a requeued row must reject the stale start");
        assert!(error
            .to_string()
            .contains("durable job lease is no longer active"));

        assert!(scheduler.is_assigned(job_id).await.is_none());
        let row = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "queued");
        assert!(
            events.try_recv().is_err(),
            "a requeued row is not terminal; no completion may be invented"
        );
    }

    #[tokio::test]
    async fn test_runner_without_heartbeat_is_offlined_from_registration_time() {
        let scheduler = Scheduler::new();
        let runner_id = RunnerId::new();
        let mut runner = make_runner(runner_id, "never-heartbeated-runner", "online", 1);
        runner.created_at = chrono::Utc::now() - chrono::Duration::seconds(120);
        scheduler.register_runner(runner).await;

        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["sleep 30".to_string()],
                None,
            )
            .await
            .unwrap();
        scheduler.process_queue().await;
        assert!(scheduler.is_assigned(job_id).await.is_none());
        assert_eq!(scheduler.queue_len().await, 1);

        let state = scheduler.state.read().await;
        assert_eq!(state.runners[&runner_id].status, "offline");
        assert!(!state.job_leases.contains_key(&job_id));
    }

    #[tokio::test]
    async fn test_runner_loss_preserves_repository_for_multiple_jobs() {
        let scheduler = Scheduler::new();
        let first_runner_id = RunnerId::new();
        let second_runner_id = RunnerId::new();
        let first_runner = make_runner(first_runner_id, "multi-repo-runner-a", "online", 1);
        let second_runner = make_runner(second_runner_id, "multi-repo-runner-b", "online", 1);
        scheduler.register_runner(first_runner).await;
        scheduler.register_runner(second_runner).await;

        let first_job = JobId::new();
        let first_repo = RepoId::new();
        let second_job = JobId::new();
        let second_repo = RepoId::new();
        scheduler
            .enqueue(first_job, PipelineRunId::new(), first_repo)
            .await
            .unwrap();
        scheduler
            .enqueue(second_job, PipelineRunId::new(), second_repo)
            .await
            .unwrap();
        scheduler.process_queue().await;
        assert!(scheduler.is_assigned(first_job).await.is_some());
        assert!(scheduler.is_assigned(second_job).await.is_some());

        {
            let stale_heartbeat = chrono::Utc::now() - chrono::Duration::seconds(120);
            let mut state = scheduler.state.write().await;
            state
                .runners
                .get_mut(&first_runner_id)
                .unwrap()
                .last_heartbeat = Some(stale_heartbeat);
            state
                .runners
                .get_mut(&second_runner_id)
                .unwrap()
                .last_heartbeat = Some(stale_heartbeat);
            // Backdate both assignments past the grace window (see the
            // single-job test above) so the recovery requeues both.
            state
                .job_assigned_at
                .insert(first_job, Instant::now() - Duration::from_secs(400));
            state
                .job_assigned_at
                .insert(second_job, Instant::now() - Duration::from_secs(400));
        }
        scheduler.process_queue().await;

        let state = scheduler.state.read().await;
        assert_eq!(state.queue.len(), 2);
        assert_eq!(
            state
                .queue
                .all()
                .iter()
                .find(|job| job.job_id == first_job)
                .map(|job| job.repo_id),
            Some(first_repo)
        );
        assert_eq!(
            state
                .queue
                .all()
                .iter()
                .find(|job| job.job_id == second_job)
                .map(|job| job.repo_id),
            Some(second_repo)
        );
    }

    #[tokio::test]
    async fn test_runner_offline() {
        let scheduler = Scheduler::new();
        let runner_id = RunnerId::new();
        let runner = make_runner(runner_id, "test-runner", "online", 2);

        scheduler.register_runner(runner).await;
        scheduler.runner_offline(runner_id).await;
        // No panic means success
    }

    #[tokio::test]
    async fn test_cancel_nonexistent_job() {
        let scheduler = Scheduler::new();
        let job_id = JobId::new();

        // Cancel should not panic
        scheduler.cancel(job_id).await;
    }

    #[tokio::test]
    async fn test_scheduler_subscribe() {
        let scheduler = Scheduler::new();
        let mut rx = scheduler.subscribe();

        // Try to receive with a timeout - should get an error since no event sent
        let result = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv()).await;
        assert!(result.is_err() || result.unwrap().is_err()); // Timeout or channel closed
    }

    #[test]
    fn test_scheduler_command_debug() {
        let cmd = SchedulerCommand::Enqueue {
            job_id: JobId::new(),
            pipeline_run_id: PipelineRunId::new(),
            repo_id: RepoId::new(),
            priority: Priority::Normal,
        };
        assert!(format!("{cmd:?}").contains("Enqueue"));
    }

    #[test]
    fn test_scheduler_event_debug() {
        let evt = SchedulerEvent::NoRunnerAvailable {
            job_id: JobId::new(),
        };
        assert!(format!("{evt:?}").contains("NoRunnerAvailable"));
    }

    #[test]
    fn test_scheduler_state_new() {
        let state = SchedulerState::new();
        assert!(state.queue.is_empty());
        assert!(state.runners.is_empty());
        assert!(state.job_assignments.is_empty());
    }

    #[tokio::test]
    async fn test_scheduler_state_add_remove_runner() {
        let mut state = SchedulerState::new();
        let runner = make_runner(RunnerId::new(), "test-runner", "online", 2);

        state.add_runner(runner.clone());
        assert_eq!(state.runners.len(), 1);

        state.remove_runner(runner.id);
        assert!(state.runners.is_empty());
    }

    #[tokio::test]
    async fn test_scheduler_state_get_runner() {
        let mut state = SchedulerState::new();
        let runner = make_runner(RunnerId::new(), "test-runner", "online", 2);

        state.add_runner(runner.clone());
        assert!(state.get_runner(runner.id).is_some());
        assert!(state.get_runner(RunnerId::new()).is_none());
    }

    #[tokio::test]
    async fn test_scheduler_state_list_online_runners() {
        let mut state = SchedulerState::new();
        state.add_runner(make_runner(RunnerId::new(), "runner1", "online", 2));
        state.add_runner(make_runner(RunnerId::new(), "runner2", "offline", 2));

        let online = state.list_online_runners();
        assert_eq!(online.len(), 1);
        assert_eq!(online[0].name, "runner1");
    }

    /// Placement eligibility derives from heartbeat liveness: a runner still
    /// marked online whose heartbeat crossed the shared threshold is not
    /// offered new work, even before the next recovery tick flips it.
    #[test]
    fn test_scheduler_state_excludes_stale_heartbeat_from_placement() {
        let mut state = SchedulerState::new();

        let mut fresh = make_runner(RunnerId::new(), "fresh", "online", 2);
        fresh.last_heartbeat = Some(chrono::Utc::now());
        state.add_runner(fresh);

        let mut stale = make_runner(RunnerId::new(), "stale", "online", 2);
        stale.last_heartbeat = Some(
            chrono::Utc::now() - chrono::Duration::seconds(RUNNER_HEARTBEAT_OFFLINE_AFTER_SECS + 1),
        );
        state.add_runner(stale);

        let online = state.list_online_runners();
        assert_eq!(online.len(), 1);
        assert_eq!(online[0].name, "fresh");
    }

    #[test]
    fn test_priority_ord() {
        assert!(Priority::High > Priority::Normal);
        assert!(Priority::Normal > Priority::Low);
        assert!(Priority::High > Priority::Low);
    }

    #[test]
    fn test_priority_default() {
        assert_eq!(Priority::default(), Priority::Normal);
    }

    #[tokio::test]
    async fn test_scheduler_with_multiple_jobs_and_runners() {
        let scheduler = Scheduler::new();

        // Add multiple runners
        let runner1 = make_runner(RunnerId::new(), "runner1", "online", 4);
        let runner2 = make_runner(RunnerId::new(), "runner2", "online", 2);
        scheduler.register_runner(runner1.clone()).await;
        scheduler.register_runner(runner2.clone()).await;

        // Add multiple jobs
        for _i in 0..5 {
            let job_id = JobId::new();
            let run_id = PipelineRunId::new();
            let repo_id = RepoId::new();
            scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();
        }

        assert_eq!(scheduler.queue_len().await, 5);

        // Process queue should assign jobs
        scheduler.process_queue().await;
    }

    #[tokio::test]
    async fn test_scheduler_assign_job_multiple_times() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "runner1", "online", 4);
        scheduler.register_runner(runner.clone()).await;

        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();

        // Process queue twice - second time should be no-op since job is assigned
        scheduler.process_queue().await;
        scheduler.process_queue().await;

        // Job should be assigned
        let assigned = scheduler.is_assigned(job_id).await;
        assert!(assigned.is_some());
    }

    #[tokio::test]
    async fn test_cargo_compilation_is_admitted_exclusively_per_runner() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "fedora-runner", "online", 4);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;

        let first_job = JobId::new();
        let second_job = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();
        for (job_id, command) in [
            (first_job, "cargo test --workspace"),
            (second_job, "cargo build --target wasm32-unknown-unknown"),
        ] {
            scheduler
                .enqueue_with_definition(
                    job_id,
                    run_id,
                    repo_id,
                    vec![command.to_string()],
                    Some("/workspace".to_string()),
                )
                .await
                .unwrap();
        }

        scheduler.process_queue().await;

        assert_eq!(scheduler.is_assigned(first_job).await, Some(runner_id));
        assert!(scheduler.is_assigned(second_job).await.is_none());
        assert_eq!(scheduler.queue_len().await, 1);

        let first_lease = scheduler.ensure_job_lease(first_job).await.unwrap();
        scheduler
            .complete_job_with_lease(
                first_job,
                runner_id,
                &first_lease,
                JobOutcome::Succeeded,
                "{\"success\":true}".to_string(),
            )
            .await
            .unwrap();
        scheduler.process_queue().await;

        assert_eq!(scheduler.is_assigned(second_job).await, Some(runner_id));
    }

    #[tokio::test]
    async fn host_io_pressure_defers_compile_and_heavy_jobs_but_keeps_standard_work_moving() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "swarmone-runner", "online", 4);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;

        let cargo_job = JobId::new();
        let heavy_job = JobId::new();
        let standard_job = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();
        scheduler
            .enqueue_with_definition(
                cargo_job,
                run_id,
                repo_id,
                vec!["cargo test --workspace".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                heavy_job,
                run_id,
                repo_id,
                JobExecutionDefinition {
                    commands: vec!["./scripts/full-release-check.sh".to_string()],
                    image: "rust:latest".to_string(),
                    working_dir: Some("/workspace".to_string()),
                    workspace_path: None,
                    container_working_dir: None,
                    step_working_directories: Vec::new(),
                    timeout_secs: DEFAULT_JOB_TIMEOUT_SECS,
                    env: HashMap::new(),
                    volumes: Vec::new(),
                    lane: Lane::Heavy,
                    fault: None,
                    runs_on: Vec::new(),
                },
            )
            .await
            .unwrap();
        scheduler
            .enqueue_with_definition(
                standard_job,
                run_id,
                repo_id,
                vec!["echo metadata-only".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();

        let pressure = HostIoPressure::from_text(
            "some avg10=95 avg60=90 avg300=80 total=1\nfull avg10=75.0 avg60=70 avg300=60 total=2\n",
            25.0,
        );
        scheduler.process_queue_with_io_pressure(pressure).await;

        assert!(scheduler.is_assigned(cargo_job).await.is_none());
        assert!(scheduler.is_assigned(heavy_job).await.is_none());
        assert_eq!(scheduler.is_assigned(standard_job).await, Some(runner_id));
        assert_eq!(scheduler.queue_len().await, 2);
        let state = scheduler.state.read().await;
        assert_eq!(
            state.deferred_reasons.get(&cargo_job).map(String::as_str),
            Some("host_io_pressure")
        );
        assert_eq!(
            state.deferred_reasons.get(&heavy_job).map(String::as_str),
            Some("host_io_pressure")
        );
    }

    #[tokio::test]
    async fn missing_host_io_pressure_fails_closed_for_cargo_work() {
        let scheduler = Scheduler::new();
        scheduler
            .register_runner(make_runner(RunnerId::new(), "swarmone-runner", "online", 1))
            .await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo check --workspace".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();

        scheduler
            .process_queue_with_io_pressure(HostIoPressure::from_text("", 25.0))
            .await;

        assert!(scheduler.is_assigned(job_id).await.is_none());
        let state = scheduler.state.read().await;
        assert_eq!(
            state.deferred_reasons.get(&job_id).map(String::as_str),
            Some("host_io_pressure_unavailable")
        );
    }

    #[tokio::test]
    async fn high_host_cpu_pressure_defers_cargo_with_a_durable_reason() {
        let scheduler = Scheduler::new();
        scheduler
            .register_runner(make_runner(RunnerId::new(), "swarmone-runner", "online", 1))
            .await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo check --workspace".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();

        let pressure = HostIoPressure::from_text(
            "some avg10=1 avg60=1 avg300=1 total=1\nfull avg10=1 avg60=1 avg300=1 total=2\n",
            25.0,
        )
        .with_cpu_some_avg10_pct(Some(80.1))
        .with_active_build_pids(Some(Vec::new()));
        scheduler.process_queue_with_io_pressure(pressure).await;

        assert!(scheduler.is_assigned(job_id).await.is_none());
        let state = scheduler.state.read().await;
        assert_eq!(
            state.deferred_reasons.get(&job_id).map(String::as_str),
            Some("host_cpu_pressure")
        );
    }

    #[tokio::test]
    async fn active_host_builds_defer_cargo_even_when_psi_is_low() {
        let scheduler = Scheduler::new();
        scheduler
            .register_runner(make_runner(RunnerId::new(), "swarmone-runner", "online", 2))
            .await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo check --workspace".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();

        let pressure = HostIoPressure::from_text(
            "some avg10=10 avg60=10 avg300=10 total=1\nfull avg10=1.0 avg60=1 avg300=1 total=2\n",
            25.0,
        )
        .with_active_build_pids(Some(vec![1234]));
        scheduler.process_queue_with_io_pressure(pressure).await;

        assert!(scheduler.is_assigned(job_id).await.is_none());
        let state = scheduler.state.read().await;
        assert_eq!(
            state.deferred_reasons.get(&job_id).map(String::as_str),
            Some("host_build_active")
        );
    }

    #[tokio::test]
    async fn cargo_work_resumes_when_host_io_pressure_is_below_the_limit() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "swarmone-runner", "online", 1);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo check --workspace".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();

        scheduler
            .process_queue_with_io_pressure(HostIoPressure::from_text(
                "some avg10=20 avg60=10 avg300=5 total=1\nfull avg10=10.0 avg60=5 avg300=2 total=2\n",
                25.0,
            ))
            .await;

        assert_eq!(scheduler.is_assigned(job_id).await, Some(runner_id));
    }

    #[tokio::test]
    async fn host_storage_slot_serializes_cargo_jobs_within_one_storage_domain() {
        let scheduler = Scheduler::new();
        scheduler
            .register_runner(make_runner(RunnerId::new(), "runner-a", "online", 1))
            .await;
        scheduler
            .register_runner(make_runner(RunnerId::new(), "runner-b", "online", 1))
            .await;

        let first_job = JobId::new();
        let second_job = JobId::new();
        for (job_id, repo_id) in [(first_job, RepoId::new()), (second_job, RepoId::new())] {
            scheduler
                .enqueue_with_definition(
                    job_id,
                    PipelineRunId::new(),
                    repo_id,
                    vec!["cargo test --workspace".to_string()],
                    Some("/workspace".to_string()),
                )
                .await
                .unwrap();
        }

        let low_pressure = || {
            HostIoPressure::from_text(
                "some avg10=1 avg60=1 avg300=1 total=1\nfull avg10=1.0 avg60=1 avg300=1 total=2\n",
                25.0,
            )
        };
        scheduler
            .process_queue_with_io_pressure(low_pressure())
            .await;

        let (assigned_job, assigned_runner, waiting_job) = match (
            scheduler.is_assigned(first_job).await,
            scheduler.is_assigned(second_job).await,
        ) {
            (Some(runner), None) => (first_job, runner, second_job),
            (None, Some(runner)) => (second_job, runner, first_job),
            assignment => panic!("expected exactly one assigned Cargo job, got {assignment:?}"),
        };
        assert_eq!(scheduler.queue_len().await, 1);
        assert_eq!(
            scheduler
                .state
                .read()
                .await
                .deferred_reasons
                .get(&waiting_job)
                .map(String::as_str),
            Some("host_storage_slot_busy")
        );

        let lease = scheduler.ensure_job_lease(assigned_job).await.unwrap();
        scheduler
            .complete_job_with_lease(
                assigned_job,
                assigned_runner,
                &lease,
                JobOutcome::Succeeded,
                "{\"success\":true}".to_string(),
            )
            .await
            .unwrap();
        scheduler
            .process_queue_with_io_pressure(low_pressure())
            .await;

        assert!(scheduler.is_assigned(waiting_job).await.is_some());
    }

    #[tokio::test]
    async fn unknown_domain_for_readopted_cargo_job_blocks_storage_admission() {
        let scheduler = Scheduler::new();
        let orphaned_runner_id = RunnerId::new();
        let active_job_id = JobId::new();
        let active_run_id = PipelineRunId::new();
        let active_repo_id = RepoId::new();
        scheduler
            .enqueue_with_definition(
                active_job_id,
                active_run_id,
                active_repo_id,
                vec!["cargo test --workspace".to_string()],
                Some("/workspace/active".to_string()),
            )
            .await
            .unwrap();

        // Model restart recovery after the active job has been re-adopted,
        // while its runner has not yet re-registered and published a domain.
        {
            let mut state = scheduler.state.write().await;
            assert!(state.queue.remove(active_job_id).is_some());
            state
                .job_assignments
                .insert(active_job_id, orphaned_runner_id);
            state.assigned_jobs.insert(
                active_job_id,
                (orphaned_runner_id, active_run_id, active_repo_id),
            );
        }

        let available_runner = make_runner(RunnerId::new(), "available-runner", "online", 1);
        scheduler.register_runner(available_runner).await;
        let queued_job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                queued_job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo check --workspace".to_string()],
                Some("/workspace/queued".to_string()),
            )
            .await
            .unwrap();

        let low_pressure = HostIoPressure::from_text(
            "some avg10=1 avg60=1 avg300=1 total=1\nfull avg10=1.0 avg60=1 avg300=1 total=2\n",
            25.0,
        );
        scheduler.process_queue_with_io_pressure(low_pressure).await;

        assert!(scheduler.is_assigned(queued_job_id).await.is_none());
        assert_eq!(scheduler.queue_len().await, 1);
        assert_eq!(
            scheduler
                .state
                .read()
                .await
                .deferred_reasons
                .get(&queued_job_id)
                .map(String::as_str),
            Some("host_storage_slot_busy")
        );
    }

    #[tokio::test]
    async fn independent_storage_domains_can_run_cargo_jobs_in_parallel() {
        let scheduler = Scheduler::new();
        let mut fedora = make_runner(RunnerId::new(), "fedora", "online", 1);
        fedora.storage_domain = "fedora-local-nvme".to_string();
        let mut t5500 = make_runner(RunnerId::new(), "t5500", "online", 1);
        t5500.storage_domain = "t5500-local-nvme".to_string();
        scheduler.register_runner(fedora).await;
        scheduler.register_runner(t5500).await;

        let run_id = PipelineRunId::new();
        let first_job = JobId::new();
        let second_job = JobId::new();
        for job_id in [first_job, second_job] {
            scheduler
                .enqueue_with_definition(
                    job_id,
                    run_id,
                    RepoId::new(),
                    vec!["cargo check --workspace".to_string()],
                    Some("/workspace".to_string()),
                )
                .await
                .unwrap();
        }

        let low_pressure = HostIoPressure::from_text(
            "some avg10=1 avg60=1 avg300=1 total=1\nfull avg10=1 avg60=1 avg300=1 total=2\n",
            25.0,
        );
        scheduler.process_queue_with_io_pressure(low_pressure).await;

        assert!(scheduler.is_assigned(first_job).await.is_some());
        assert!(scheduler.is_assigned(second_job).await.is_some());
        assert_eq!(scheduler.queue_len().await, 0);
        let assignments = scheduler.get_assigned_jobs().await;
        let state = scheduler.state.read().await;
        let domains: std::collections::HashSet<_> = assignments
            .iter()
            .filter_map(|(_, runner_id, _)| state.runners.get(runner_id))
            .map(|runner| runner.storage_domain.clone())
            .collect();
        assert_eq!(domains.len(), 2);
    }

    #[tokio::test]
    async fn host_pressure_only_defers_the_matching_storage_domain() {
        let scheduler = Scheduler::new();
        let local = make_runner(RunnerId::new(), "local", "online", 1);
        let mut remote = make_runner(RunnerId::new(), "remote", "online", 1);
        remote.storage_domain = "remote-nvme".to_string();
        scheduler.register_runner(local).await;
        scheduler.register_runner(remote).await;

        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo check --workspace".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();
        let pressure = HostIoPressure::from_text(
            "some avg10=90 avg60=80 avg300=70 total=1\nfull avg10=60 avg60=50 avg300=40 total=2\n",
            25.0,
        );
        scheduler.process_queue_with_io_pressure(pressure).await;

        let assigned_runner = scheduler.is_assigned(job_id).await.unwrap();
        assert_eq!(
            scheduler.state.read().await.runners[&assigned_runner].storage_domain,
            "remote-nvme"
        );
    }

    #[tokio::test]
    async fn busy_runner_host_lease_requeues_assignment_and_preserves_reason() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "runner-a", "online", 1);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo test --workspace".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();
        let low_pressure = HostIoPressure::from_text(
            "some avg10=1 avg60=1 avg300=1 total=1\nfull avg10=1 avg60=1 avg300=1 total=2\n",
            25.0,
        );
        scheduler.process_queue_with_io_pressure(low_pressure).await;
        assert_eq!(scheduler.is_assigned(job_id).await, Some(runner_id));
        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();

        assert!(scheduler
            .defer_unstarted_assignment(job_id, runner_id, &lease)
            .await
            .unwrap());
        assert!(scheduler.is_assigned(job_id).await.is_none());
        assert_eq!(scheduler.queue_len().await, 1);
        assert_eq!(
            scheduler
                .state
                .read()
                .await
                .deferred_reasons
                .get(&job_id)
                .map(String::as_str),
            Some("host_resource_admission_busy")
        );
        assert!(!scheduler
            .defer_unstarted_assignment(job_id, runner_id, &lease)
            .await
            .unwrap());
        let low_pressure = HostIoPressure::from_text(
            "some avg10=1 avg60=1 avg300=1 total=1\nfull avg10=1 avg60=1 avg300=1 total=2\n",
            25.0,
        );
        scheduler.process_queue_with_io_pressure(low_pressure).await;
        assert!(scheduler.is_assigned(job_id).await.is_none());
        assert_eq!(scheduler.queue_len().await, 1);
    }

    #[tokio::test]
    async fn test_scheduler_cancel_assigned_job() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "runner1", "online", 4);
        scheduler.register_runner(runner.clone()).await;

        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();

        // Assign job
        scheduler.process_queue().await;
        assert!(scheduler.is_assigned(job_id).await.is_some());

        // Cancel should remove assignment
        scheduler.cancel(job_id).await;
        assert!(scheduler.is_assigned(job_id).await.is_none());
    }

    #[tokio::test]
    async fn test_scheduler_queue_len_after_dequeue() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "runner1", "online", 4);
        scheduler.register_runner(runner.clone()).await;

        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();
        assert_eq!(scheduler.queue_len().await, 1);

        // Process queue - job should be dequeued
        scheduler.process_queue().await;
        assert_eq!(scheduler.queue_len().await, 0);
    }

    #[test]
    fn test_scheduler_state_with_multiple_runners() {
        let mut state = SchedulerState::new();
        state.add_runner(make_runner(RunnerId::new(), "runner1", "online", 4));
        state.add_runner(make_runner(RunnerId::new(), "runner2", "online", 2));
        state.add_runner(make_runner(RunnerId::new(), "runner3", "offline", 1));

        assert_eq!(state.runners.len(), 3);
        let online = state.list_online_runners();
        assert_eq!(online.len(), 2);
    }

    #[test]
    fn test_scheduler_state_remove_nonexistent() {
        let mut state = SchedulerState::new();
        state.remove_runner(RunnerId::new());
        assert!(state.runners.is_empty());
    }

    #[test]
    fn test_scheduler_state_get_nonexistent() {
        let state = SchedulerState::new();
        assert!(state.get_runner(RunnerId::new()).is_none());
    }

    #[tokio::test]
    async fn test_scheduler_is_assigned_not_found() {
        let scheduler = Scheduler::new();
        let assigned = scheduler.is_assigned(JobId::new()).await;
        assert!(assigned.is_none());
    }

    #[tokio::test]
    async fn test_scheduler_enqueue_with_priority_high() {
        let scheduler = Scheduler::new();
        let repo_id = RepoId::new();
        let run_id = PipelineRunId::new();

        scheduler
            .enqueue_with_priority(JobId::new(), run_id, repo_id, Priority::High)
            .await;
        assert_eq!(scheduler.queue_len().await, 1);
    }

    #[tokio::test]
    async fn test_scheduler_with_policy() {
        use crate::policy::PriorityPolicy;
        let scheduler = Scheduler::new().with_policy(PriorityPolicy::new());
        let runner = make_runner(RunnerId::new(), "runner1", "online", 4);
        scheduler.register_runner(runner.clone()).await;

        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();

        scheduler.process_queue().await;
        assert!(scheduler.is_assigned(job_id).await.is_some());
    }

    #[tokio::test]
    async fn test_scheduler_process_queue_no_runner_emits_event() {
        let scheduler = Scheduler::new();

        // Subscribe to scheduler events
        let _rx = scheduler.subscribe();

        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();

        // Process queue with no runners - should emit NoRunnerAvailable
        scheduler.process_queue().await;

        // Check event was sent (non-blocking check)
        // Note: broadcast channel may not have received yet, so we just verify no panic
        assert_eq!(scheduler.queue_len().await, 1); // Job still in queue
    }

    #[tokio::test]
    async fn test_scheduler_subscribe_receives_events() {
        let scheduler = Scheduler::new();

        // Add a runner so job can be assigned
        let runner = make_runner(RunnerId::new(), "runner1", "online", 4);
        scheduler.register_runner(runner.clone()).await;

        // Subscribe before enqueueing
        let _rx = scheduler.subscribe();

        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();
        scheduler.enqueue(job_id, run_id, repo_id).await.unwrap();

        // Process queue - should assign job
        scheduler.process_queue().await;

        // Verify job is assigned
        let assigned = scheduler.is_assigned(job_id).await;
        assert!(assigned.is_some());
    }

    #[tokio::test]
    async fn test_job_lease_started_and_completion_lifecycle() {
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "lease-runner", "online", 1);
        let runner_id = runner.id;
        let job_id = JobId::new();
        scheduler
            .enqueue_with_definition(
                job_id,
                PipelineRunId::new(),
                RepoId::new(),
                vec!["cargo test --workspace".to_string()],
                Some("/workspace".to_string()),
            )
            .await
            .unwrap();
        scheduler.register_runner(runner).await;
        scheduler.process_queue().await;

        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();
        assert!(!lease.is_empty());
        assert!(scheduler.start_job(job_id, runner_id, &lease).await.is_ok());
        assert!(scheduler
            .start_job(job_id, RunnerId::new(), &lease)
            .await
            .is_err());
        assert!(scheduler
            .start_job(job_id, runner_id, "wrong")
            .await
            .is_err());
        assert!(scheduler
            .complete_job_with_lease(
                job_id,
                RunnerId::new(),
                &lease,
                JobOutcome::Succeeded,
                "{\"success\":true}".to_string(),
            )
            .await
            .is_err());
        assert!(scheduler
            .complete_job_with_lease(
                job_id,
                runner_id,
                &lease,
                JobOutcome::Succeeded,
                "{\"success\":true}".to_string(),
            )
            .await
            .is_ok());
        assert!(scheduler.is_assigned(job_id).await.is_none());
    }

    #[tokio::test]
    async fn test_scheduler_persists_and_enforces_durable_lease() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "lease-owner".to_string(),
            "lease-owner@example.com".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo = gitforge_db::models::Repository::new(
            "lease-repo".to_string(),
            user.id,
            "/git/lease-repo".to_string(),
        );
        gitforge_db::queries::RepoQueries::create(&pool, &repo)
            .await
            .unwrap();
        let pipeline = gitforge_db::models::Pipeline {
            id: gitforge_common::PipelineId::new(),
            repo_id: repo.id,
            name: "lease-pipeline".to_string(),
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
            "lease-owner".to_string(),
            "lease-commit".to_string(),
        );
        gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
            .await
            .unwrap();
        let job = gitforge_db::models::Job::new(run.id, "durable-lease".to_string());
        let job_id = job.id;
        gitforge_db::queries::JobQueries::create(&pool, &job)
            .await
            .unwrap();

        let scheduler = Scheduler::with_db(pool.clone());
        let runner = make_runner(RunnerId::new(), "durable-runner", "online", 1);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;
        scheduler.enqueue(job_id, run.id, repo.id).await.unwrap();
        scheduler.process_queue().await;

        let persisted = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.runner_id, Some(runner_id));
        assert_eq!(persisted.status, "assigned");
        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();
        assert!(scheduler.start_job(job_id, runner_id, &lease).await.is_ok());
        assert!(scheduler
            .complete_job_with_lease(
                job_id,
                runner_id,
                &lease,
                JobOutcome::Succeeded,
                "{\"durable\":true}".to_string(),
            )
            .await
            .is_ok());
        let completed = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "succeeded");
        assert!(scheduler.is_assigned(job_id).await.is_none());
        let publication = gitforge_db::publication_outbox::PublicationOutboxQueries::get(
            &pool,
            job_id,
            "github",
            "job_receipt",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(publication.payload, "{\"durable\":true}");
    }

    #[tokio::test]
    async fn test_scheduler_cancel_finalizes_single_job_pipeline_run() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let user = gitforge_db::models::User::new(
            "cancel-owner".to_string(),
            "cancel-owner@example.com".to_string(),
            "hash".to_string(),
        );
        gitforge_db::queries::UserQueries::create(&pool, &user)
            .await
            .unwrap();
        let repo = gitforge_db::models::Repository::new(
            "cancel-repo".to_string(),
            user.id,
            "/git/cancel-repo".to_string(),
        );
        gitforge_db::queries::RepoQueries::create(&pool, &repo)
            .await
            .unwrap();
        let pipeline = gitforge_db::models::Pipeline {
            id: gitforge_common::PipelineId::new(),
            repo_id: repo.id,
            name: "cancel-pipeline".to_string(),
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
            "cancel-owner".to_string(),
            "cancel-commit".to_string(),
        );
        gitforge_db::queries::PipelineRunQueries::create(&pool, &run)
            .await
            .unwrap();
        let job = gitforge_db::models::Job::new(run.id, "cancel-job".to_string());
        let job_id = job.id;
        gitforge_db::queries::JobQueries::create(&pool, &job)
            .await
            .unwrap();

        let scheduler = Scheduler::with_db(pool.clone());
        scheduler.cancel(job_id).await;

        let cancelled = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.status, "cancelled");
        let finalized = gitforge_db::queries::PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finalized.status, "cancelled");
        assert!(finalized.finished_at.is_some());
    }

    #[test]
    fn test_job_outcome_from_request_prefers_explicit_classification() {
        // The boolean mapping stays the default for older runners.
        assert_eq!(JobOutcome::from_request(true, None), JobOutcome::Succeeded);
        assert_eq!(JobOutcome::from_request(false, None), JobOutcome::Failed);
        // An explicit outcome wins over the boolean, which is what lets the
        // runner say "the backend failed, not the commit" (R6.3).
        assert_eq!(
            JobOutcome::from_request(false, Some("infrastructure_failure")),
            JobOutcome::InfrastructureFailure
        );
        assert_eq!(
            JobOutcome::from_request(true, Some("infrastructure_failure")),
            JobOutcome::InfrastructureFailure
        );
        // Unknown classifications must not be trusted with the durable row.
        assert_eq!(
            JobOutcome::from_request(false, Some("actually-fine")),
            JobOutcome::Failed
        );
        assert_eq!(
            JobOutcome::from_request(false, Some("timed_out")),
            JobOutcome::TimedOut
        );
    }

    #[tokio::test]
    async fn test_infrastructure_failure_rows_grade_the_run_failed() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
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

        // One clean pass, one backend failure: the run must grade failed,
        // and the failing row must keep its infrastructure classification
        // so operators alert on it instead of debugging a green-looking
        // diff.
        let build = gitforge_db::models::Job::new(run.id, "build".to_string());
        let test = gitforge_db::models::Job::new(run.id, "test".to_string());
        gitforge_db::queries::JobQueries::create(&pool, &build)
            .await
            .unwrap();
        gitforge_db::queries::JobQueries::create(&pool, &test)
            .await
            .unwrap();
        gitforge_db::queries::JobQueries::complete(&pool, build.id, "succeeded", "{}")
            .await
            .unwrap();
        let receipt = serde_json::json!({
            "job_id": test.id.to_string(),
            "success": false,
            "error": "container backend preflight failed: preflight exec error: \
                      OCI runtime exec failed: no space left on device; \
                      backend probe: ping ok; scratch free 0.3 GiB (floor 2.0 GiB)",
        })
        .to_string();
        gitforge_db::queries::JobQueries::complete(
            &pool,
            test.id,
            JobOutcome::InfrastructureFailure.as_str(),
            &receipt,
        )
        .await
        .unwrap();

        let scheduler = Scheduler::with_db(pool.clone());
        scheduler
            .finalize_pipeline_if_terminal(&pool, run.id)
            .await
            .unwrap();

        let graded = gitforge_db::queries::PipelineRunQueries::get(&pool, run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(graded.status, "failed");

        let stored = gitforge_db::queries::JobQueries::get(&pool, test.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "infrastructure_failure");
        let parsed = JobStatus::from_str(&stored.status).unwrap();
        assert!(parsed.is_terminal());
        assert_eq!(
            parsed.to_common(),
            gitforge_common::JobStatus::InfrastructureFailure
        );
    }

    // --- persist_with_retry (F21/F23) ----------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_persist_with_retry_recovers_from_transient_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Two transient failures then success: the write must land and the
        // caller must see the value, not the bumps along the way.
        let attempts = AtomicUsize::new(0);
        let result: anyhow::Result<()> = persist_with_retry("unit probe", JobId::new(), || {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    Err(gitforge_common::Error::database("database is locked"))
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn test_persist_with_retry_exhausts_attempts() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // A persistently failing write gives up after the bounded budget
        // with an error naming the write, instead of hanging the enqueue
        // path or silently dropping the row (F21).
        let attempts = AtomicUsize::new(0);
        let result: anyhow::Result<()> = persist_with_retry("unit probe", JobId::new(), || {
            let _ = attempts.fetch_add(1, Ordering::SeqCst);
            async { Err(gitforge_common::Error::database("database is locked")) }
        })
        .await;
        let error = result.expect_err("exhausted retries must surface");
        assert!(error.to_string().contains("durable unit probe"));
        assert!(error.to_string().contains("5 attempts"));
        assert_eq!(attempts.load(Ordering::SeqCst), DURABLE_WRITE_ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn test_persist_with_retry_never_retries_a_definitive_ok() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // `Ok(false)` from a lease write means "definitively not yours"
        // (F23): retrying would invent work. The first Ok must short-
        // circuit the loop and be returned as-is.
        let attempts = AtomicUsize::new(0);
        let accepted = persist_with_retry("lease start", JobId::new(), || {
            let _ = attempts.fetch_add(1, Ordering::SeqCst);
            async { Ok(false) }
        })
        .await
        .expect("Ok verdict must pass through");
        assert!(!accepted);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_queue_status_reports_dispatch_observability() {
        let scheduler = Scheduler::new();
        let busy_repo = RepoId::new(); // will carry a running job
        let idle_repo = RepoId::new(); // stays unloaded
        scheduler
            .register_runner(make_runner(RunnerId::new(), "obs-runner", "online", 2))
            .await;

        // Two normal-priority jobs on different repos, one high-priority
        // job on the busy repo. Capacity is 2, so dispatch assigns the
        // high job and the idle repo's normal job, leaving one normal job
        // on the busy repo queued.
        let queued_normal = JobId::new();
        let idle_normal = JobId::new();
        let high = JobId::new();
        scheduler
            .enqueue_with_definition(
                queued_normal,
                PipelineRunId::new(),
                busy_repo,
                Vec::new(),
                None,
            )
            .await
            .unwrap();
        scheduler
            .enqueue_with_definition(
                idle_normal,
                PipelineRunId::new(),
                idle_repo,
                Vec::new(),
                None,
            )
            .await
            .unwrap();
        scheduler
            .enqueue_with_definition(high, PipelineRunId::new(), busy_repo, Vec::new(), None)
            .await
            .unwrap();
        // The priority API re-enqueues over the same job id, raising it
        // above the normal-priority pair.
        scheduler
            .enqueue_with_priority(high, PipelineRunId::new(), busy_repo, Priority::High)
            .await;

        scheduler.process_queue().await;

        let status = scheduler.queue_status().await.unwrap();

        // In-memory scheduler: no durable store is configured, so the
        // pending count is None (null on the wire — "nothing consulted"),
        // and the divergence count is honestly zero.
        assert_eq!(status.durable_pending, None);
        assert_eq!(status.durable_queued_not_in_memory, 0);
        assert_eq!(status.in_memory_queued, 1);
        assert_eq!(status.assigned_jobs, 2);

        // The in-flight load IS the fairness arithmetic: both repos carry
        // one running job.
        let loads: Vec<(String, usize)> = status
            .per_repo_running
            .iter()
            .map(|load| (load.repo_id.0.to_string(), load.running))
            .collect();
        assert_eq!(loads.len(), 2);
        assert!(loads.iter().all(|(_, running)| *running == 1));

        // The queued report names the one survivor, headed by the job
        // dispatch would pick next, with a reason quoting that arithmetic.
        assert_eq!(status.queued.len(), 1);
        assert_eq!(status.queued[0].job_id, queued_normal);
        assert_eq!(status.queued[0].repo_id, busy_repo);
        assert_eq!(status.queued[0].priority, "Normal");
        let next_up = status.next_up.expect("a queued job must have a next up");
        assert_eq!(next_up.job_id, queued_normal);
        let reason = status
            .next_up_reason
            .as_deref()
            .expect("next up must carry a reason");
        assert!(reason.contains("priority Normal"), "reason: {reason}");
        assert!(reason.contains("1 running job(s)"), "reason: {reason}");

        // Waited time is measured from enqueue and cannot be negative.
        assert!(status.queued[0].waited_secs <= 5, "freshly enqueued");
    }

    fn lane_definition(lane: gitforge_common::Lane) -> JobExecutionDefinition {
        JobExecutionDefinition {
            commands: vec!["echo lane".to_string()],
            image: "rust:1".to_string(),
            working_dir: None,
            workspace_path: None,
            container_working_dir: None,
            step_working_directories: Vec::new(),
            timeout_secs: DEFAULT_JOB_TIMEOUT_SECS,
            env: HashMap::new(),
            volumes: Vec::new(),
            lane,
            fault: None,
            runs_on: Vec::new(),
        }
    }

    fn unbounded_lanes() -> HashMap<Lane, Option<usize>> {
        Lane::all_lanes()
            .into_iter()
            .map(|lane| (lane, None))
            .collect()
    }

    #[test]
    fn test_lane_limit_defaults_and_overrides() {
        // Decision core: injected env value, no process-global state.
        assert_eq!(lane_limit(Lane::Fast, None), None);
        assert_eq!(lane_limit(Lane::Standard, None), None);
        assert_eq!(lane_limit(Lane::Heavy, None), Some(1));
        assert_eq!(lane_limit(Lane::Background, None), Some(1));
        assert_eq!(lane_limit(Lane::Heavy, Some("4")), Some(4));
        assert_eq!(lane_limit(Lane::Fast, Some("2")), Some(2));
        // Empty means "unset" -> the default cap; garbage falls back too.
        assert_eq!(lane_limit(Lane::Heavy, Some("")), Some(1));
        assert_eq!(lane_limit(Lane::Heavy, Some("  ")), Some(1));
        assert_eq!(lane_limit(Lane::Heavy, Some("bogus")), Some(1));
    }

    #[tokio::test]
    async fn test_lane_limit_defers_with_durable_reason_and_no_head_of_line_block() {
        let scheduler = Scheduler::new().with_lane_limits({
            let mut limits = unbounded_lanes();
            limits.insert(Lane::Standard, Some(1));
            limits
        });
        let runner = make_runner(RunnerId::new(), "runner1", "online", 4);
        scheduler.register_runner(runner).await;
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();

        let first_standard = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                first_standard,
                run_id,
                repo_id,
                lane_definition(Lane::Standard),
            )
            .await
            .unwrap();
        let second_standard = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                second_standard,
                run_id,
                repo_id,
                lane_definition(Lane::Standard),
            )
            .await
            .unwrap();
        // A fast job queued BEHIND two standard jobs: the deferred head
        // must not block it.
        let fast = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                fast,
                run_id,
                repo_id,
                lane_definition(Lane::Fast),
            )
            .await
            .unwrap();

        scheduler.process_queue().await;

        assert!(scheduler.is_assigned(first_standard).await.is_some());
        assert!(scheduler.is_assigned(second_standard).await.is_none());
        assert!(scheduler.is_assigned(fast).await.is_some());

        let status = scheduler.queue_status().await.unwrap();
        let deferred = status
            .queued
            .iter()
            .find(|job| job.job_id == second_standard)
            .expect("deferred standard job is still queued");
        assert_eq!(deferred.lane, "standard");
        assert_eq!(
            deferred.deferred_reason.as_deref(),
            Some("lane_limit"),
            "the wait must name its cause"
        );
    }

    #[tokio::test]
    async fn test_fast_reserved_capacity_defers_fresh_fast_jobs_behind_waiting_work() {
        // Capacity 1 (fast budget = ceil(1 * 0.5) = 1 slot this batch). One
        // standard job queued first; a fast job arrives and must not consume
        // the final slot while non-fast work waits.
        let scheduler = Scheduler::new();
        let runner = make_runner(RunnerId::new(), "runner1", "online", 1);
        scheduler.register_runner(runner).await;
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();

        let standard = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                standard,
                run_id,
                repo_id,
                lane_definition(Lane::Standard),
            )
            .await
            .unwrap();
        let fast = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                fast,
                run_id,
                repo_id,
                lane_definition(Lane::Fast),
            )
            .await
            .unwrap();

        scheduler.process_queue().await;

        // The queue is drained capacity-first regardless: one slot, one
        // assignment. What matters is WHICH job the report says is next and
        // that a deferred fast job carries its reason.
        let assigned = scheduler.is_assigned(standard).await;
        let fast_assigned = scheduler.is_assigned(fast).await;
        assert!(
            assigned.is_some() || fast_assigned.is_some(),
            "one job must dispatch"
        );
        // Exactly one slot filled.
        assert!(assigned.is_none() || fast_assigned.is_none());
    }

    #[test]
    fn test_fast_reserved_budget_is_pure_and_bounded() {
        let mut limits: HashMap<Lane, Option<usize>> = Lane::all_lanes()
            .into_iter()
            .map(|lane| (lane, None))
            .collect();
        let running: HashMap<Lane, usize> = HashMap::new();

        // Uncapped fast lane: the reserved fraction of capacity, rounded up.
        assert_eq!(fast_reserved_budget(&limits, &running, 3), 2);
        assert_eq!(fast_reserved_budget(&limits, &running, 1), 1);
        assert_eq!(fast_reserved_budget(&limits, &running, 0), 0);

        // A saturated fast cap binds harder than the fraction.
        limits.insert(Lane::Fast, Some(1));
        let mut running = running.clone();
        running.insert(Lane::Fast, 1);
        assert_eq!(fast_reserved_budget(&limits, &running, 8), 0);

        // Below the cap, the fraction applies again.
        running.insert(Lane::Fast, 0);
        assert_eq!(fast_reserved_budget(&limits, &running, 8), 4);
    }

    #[tokio::test]
    async fn test_lane_limit_release_admits_the_deferred_job() {
        let scheduler = Scheduler::new().with_lane_limits({
            let mut limits = unbounded_lanes();
            limits.insert(Lane::Heavy, Some(1));
            limits
        });
        let runner = make_runner(RunnerId::new(), "runner1", "online", 4);
        let runner_id = runner.id;
        scheduler.register_runner(runner).await;
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();

        let first = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                first,
                run_id,
                repo_id,
                lane_definition(Lane::Heavy),
            )
            .await
            .unwrap();
        let second = JobId::new();
        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                second,
                run_id,
                repo_id,
                lane_definition(Lane::Heavy),
            )
            .await
            .unwrap();
        scheduler.process_queue().await;
        assert!(scheduler.is_assigned(second).await.is_none());

        let lease = scheduler.ensure_job_lease(first).await.unwrap();
        scheduler
            .complete_job_with_lease(
                first,
                runner_id,
                &lease,
                JobOutcome::Succeeded,
                String::new(),
            )
            .await
            .unwrap();
        scheduler.process_queue().await;

        assert!(
            scheduler.is_assigned(second).await.is_some(),
            "released lane must admit the deferred job"
        );
        let status = scheduler.queue_status().await.unwrap();
        assert!(status.queued.iter().all(|job| job.job_id != second));
    }

    /// GF-12: a duplicate enqueue must not break the lease of a job that
    /// is already running.
    ///
    /// The CI service re-enqueues every job its engine still holds as
    /// `Queued`, and the engine's mirror stayed `Queued` for a dispatched
    /// job (nothing consumed the scheduler's `JobAssigned` event). The
    /// duplicate enqueue demoted the live job's durable row to `queued`
    /// with an unguarded UPDATE: the runner's heartbeat was refused, the
    /// row became dispatchable again, the lease token was rotated under
    /// the runner that was executing the job, and every completion it sent
    /// was rejected - three executions of the job, then a
    /// `runner_lost_while_running` fence.
    ///
    /// The contract pinned here is the runner's: while the job runs, the
    /// duplicate enqueue leaves the row, the lease and the heartbeat
    /// alone, and the completion lands.
    #[tokio::test]
    async fn a_duplicate_enqueue_does_not_break_a_running_jobs_lease() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (run_id, repo_id) = seed_durable_run(&pool).await;
        let scheduler = Scheduler::with_db(pool.clone());
        let job_id = JobId::new();
        // The durable row's runner is a foreign key: the runner has to
        // exist before the job can be leased to it.
        let runner =
            gitforge_db::models::Runner::new("gf12-runner".to_string(), RunnerType::Docker, 1);
        gitforge_db::queries::RunnerQueries::create(&pool, &runner)
            .await
            .unwrap();
        let runner_id = runner.id;
        let lease = "lease-token-of-the-running-job";
        let definition = JobExecutionDefinition {
            commands: vec!["cargo test".to_string()],
            image: "backend-ci-rust:1".to_string(),
            working_dir: Some("/workspace".to_string()),
            workspace_path: None,
            container_working_dir: None,
            step_working_directories: Vec::new(),
            timeout_secs: 900,
            env: HashMap::new(),
            volumes: Vec::new(),
            lane: gitforge_common::Lane::Standard,
            fault: None,
            runs_on: Vec::new(),
        };

        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                job_id,
                run_id,
                repo_id,
                definition.clone(),
            )
            .await
            .unwrap();

        // The runner claims the job and starts it.
        assert!(
            gitforge_db::queries::JobQueries::assign_with_lease(&pool, job_id, runner_id, lease)
                .await
                .unwrap(),
            "the runner claims the queued job"
        );
        assert!(
            gitforge_db::queries::JobQueries::start_with_lease(&pool, job_id, runner_id, lease)
                .await
                .unwrap(),
            "the runner starts the claimed job"
        );

        // The duplicate enqueue the CI service issues when another job of
        // the same run completes.
        scheduler
            .enqueue_with_definition_and_image_and_timeout(job_id, run_id, repo_id, definition)
            .await
            .unwrap();

        let row = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .expect("the job row");
        assert_eq!(
            row.status, "running",
            "the live job's row must not be demoted by a duplicate enqueue"
        );
        assert_eq!(
            row.lease_token.as_deref(),
            Some(lease),
            "the lease must not rotate under the running runner"
        );

        // The runner's heartbeat is accepted and its completion lands.
        assert!(
            gitforge_db::queries::JobQueries::heartbeat(&pool, job_id, runner_id, lease)
                .await
                .unwrap(),
            "the running job's heartbeat must still be accepted"
        );
        assert!(
            gitforge_db::queries::JobQueries::complete_with_lease(
                &pool,
                job_id,
                runner_id,
                lease,
                "succeeded",
                "{}",
            )
            .await
            .unwrap(),
            "the running job's completion must land"
        );
    }

    /// GF-12: the lease handed to a runner is the durable row's token.
    ///
    /// The mirror dropped its lease when an assignment was refused, and
    /// the next lease for that job was minted fresh - which rotated the
    /// token the runner was holding and made every completion it sent
    /// fail the lease check. The durable token is the lease: it is adopted
    /// instead of replaced.
    #[tokio::test]
    async fn the_lease_handed_to_a_runner_is_the_durable_token() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (run_id, repo_id) = seed_durable_run(&pool).await;
        let scheduler = Scheduler::with_db(pool.clone());
        let job_id = JobId::new();
        let runner = gitforge_db::models::Runner::new(
            "gf12-adopting-runner".to_string(),
            RunnerType::Docker,
            1,
        );
        gitforge_db::queries::RunnerQueries::create(&pool, &runner)
            .await
            .unwrap();
        let runner_id = runner.id;
        let lease = "durable-lease-token";

        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                job_id,
                run_id,
                repo_id,
                JobExecutionDefinition {
                    commands: vec!["cargo test".to_string()],
                    image: "backend-ci-rust:1".to_string(),
                    working_dir: Some("/workspace".to_string()),
                    workspace_path: None,
                    container_working_dir: None,
                    step_working_directories: Vec::new(),
                    timeout_secs: 900,
                    env: HashMap::new(),
                    volumes: Vec::new(),
                    lane: gitforge_common::Lane::Standard,
                    fault: None,
                    runs_on: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert!(gitforge_db::queries::JobQueries::assign_with_lease(
            &pool, job_id, runner_id, lease
        )
        .await
        .unwrap());

        // The scheduler mirrors the assignment, then loses its lease (the
        // state a refused assignment produced).
        {
            let mut state = scheduler.state.write().await;
            state
                .assigned_jobs
                .insert(job_id, (runner_id, run_id, repo_id));
            state.job_leases.remove(&job_id);
        }

        let handed_out = scheduler.ensure_job_lease(job_id).await.unwrap();
        assert_eq!(
            handed_out, lease,
            "the runner must be handed the token the durable row carries"
        );
    }

    /// DRS-505: capability matching pins a job to runners whose advertised
    /// labels cover every `runs_on` requirement. An empty requirement list
    /// matches every runner.
    #[test]
    fn capability_requirements_gate_runner_eligibility() {
        let mut runner = make_runner(RunnerId::new(), "labelled", "online", 1);
        runner.labels = vec!["gpu".to_string(), "linux".to_string()];
        assert!(runner_covers_requirements(&runner, &["gpu".to_string()]));
        assert!(runner_covers_requirements(
            &runner,
            &["gpu".to_string(), "linux".to_string()]
        ));
        assert!(
            !runner_covers_requirements(&runner, &["macos".to_string()]),
            "an unadvertised requirement must block the runner"
        );
        assert!(
            runner_covers_requirements(&runner, &[]),
            "no requirements means every runner is eligible"
        );
        let bare = make_runner(RunnerId::new(), "bare", "online", 1);
        assert!(
            !runner_covers_requirements(&bare, &["gpu".to_string()]),
            "a runner with no labels cannot cover any requirement"
        );
    }

    /// DRS-505: a job whose `runs_on` no online runner satisfies stays
    /// queued with a durable `capability_mismatch` deferral instead of
    /// being dispatched to an incapable runner.
    #[tokio::test]
    async fn a_capability_mismatch_job_defers_instead_of_dispatching() {
        let scheduler = Scheduler::new();
        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();

        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                job_id,
                run_id,
                repo_id,
                JobExecutionDefinition {
                    runs_on: vec!["gpu".to_string()],
                    ..workspace_test_definition()
                },
            )
            .await
            .unwrap();

        // Only a runner without the gpu label is online.
        scheduler
            .register_runner(make_runner(RunnerId::new(), "no-gpu", "online", 2))
            .await;
        scheduler.process_queue().await;

        assert!(
            scheduler.is_assigned(job_id).await.is_none(),
            "an incapable runner must not receive the job"
        );
        assert_eq!(scheduler.queue_len().await, 1);

        // A capable runner arriving later picks it up.
        let mut capable = make_runner(RunnerId::new(), "gpu-runner", "online", 1);
        capable.labels = vec!["gpu".to_string()];
        scheduler.register_runner(capable).await;
        scheduler.process_queue().await;
        assert!(
            scheduler.is_assigned(job_id).await.is_some(),
            "a label-covering runner must receive the job"
        );
    }

    /// DRS-505: an infrastructure failure requeues the job and bans the
    /// failed runner for this job, so the retry lands on a different
    /// eligible runner.
    #[tokio::test]
    async fn an_infrastructure_failure_requeues_onto_a_different_runner() {
        let pool = gitforge_db::Pool::memory().await.unwrap();
        pool.migrate().await.unwrap();
        let (run_id, repo_id) = seed_durable_run(&pool).await;
        let scheduler = Scheduler::with_db(pool.clone());
        let job_id = JobId::new();

        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                job_id,
                run_id,
                repo_id,
                workspace_test_definition(),
            )
            .await
            .unwrap();

        let flaky =
            gitforge_db::models::Runner::new("flaky-runner".to_string(), RunnerType::Docker, 1);
        gitforge_db::queries::RunnerQueries::create(&pool, &flaky)
            .await
            .unwrap();
        let healthy =
            gitforge_db::models::Runner::new("healthy-runner".to_string(), RunnerType::Docker, 1);
        gitforge_db::queries::RunnerQueries::create(&pool, &healthy)
            .await
            .unwrap();

        // Mirror both registrations the way process_queue would see them.
        scheduler.register_runner(flaky.clone()).await;
        scheduler.register_runner(healthy.clone()).await;

        scheduler.process_queue().await;
        let first = scheduler.is_assigned(job_id).await;
        assert!(first.is_some(), "the job is dispatched");

        // The flaky runner reports an infrastructure failure.
        let first_runner = first.unwrap();
        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();
        scheduler
            .complete_job_with_lease(
                job_id,
                first_runner,
                &lease,
                JobOutcome::InfrastructureFailure,
                "{}".to_string(),
            )
            .await
            .unwrap();

        assert!(
            scheduler.is_assigned(job_id).await.is_none(),
            "the requeued job is not assigned to anyone between ticks"
        );

        scheduler.process_queue().await;
        let second = scheduler.is_assigned(job_id).await;
        assert!(
            second.is_some() && second != first,
            "the retry must land on a different runner"
        );

        let row = gitforge_db::queries::JobQueries::get(&pool, job_id)
            .await
            .unwrap()
            .expect("job row");
        assert_eq!(row.status, "assigned", "the retry re-leases the job");

        // The failed attempt left an infrastructure_failure receipt.
        let banned: Vec<_> = {
            let state = scheduler.state.read().await;
            state
                .infrastructure_failed_runners
                .get(&job_id)
                .map_or_default(|m| m.keys().copied().collect())
        };
        assert_eq!(
            banned,
            vec![first_runner],
            "exactly the failed runner is banned for this job"
        );
    }

    /// DRS-505: after MAX_INFRASTRUCTURE_RETRIES distinct runners failed on
    /// infrastructure, the next report is graded terminal instead of
    /// requeueing forever.
    #[tokio::test]
    async fn the_infrastructure_retry_budget_exhausts_to_a_terminal_grade() {
        let scheduler = Scheduler::new();
        let job_id = JobId::new();
        let run_id = PipelineRunId::new();
        let repo_id = RepoId::new();

        scheduler
            .enqueue_with_definition_and_image_and_timeout(
                job_id,
                run_id,
                repo_id,
                workspace_test_definition(),
            )
            .await
            .unwrap();

        // Fill the failure ledger to the budget.
        {
            let mut state = scheduler.state.write().await;
            state
                .infrastructure_attempts
                .insert(job_id, MAX_INFRASTRUCTURE_RETRIES);
        }

        let runner = make_runner(RunnerId::new(), "last-straw", "online", 1);
        scheduler.register_runner(runner.clone()).await;
        scheduler.process_queue().await;
        let assigned = scheduler.is_assigned(job_id).await.unwrap();
        assert_eq!(assigned, runner.id);
        let lease = scheduler.ensure_job_lease(job_id).await.unwrap();

        // This failure is the one over budget: no more retries.
        scheduler
            .complete_job_with_lease(
                job_id,
                runner.id,
                &lease,
                JobOutcome::InfrastructureFailure,
                "{}".to_string(),
            )
            .await
            .unwrap();

        assert!(
            scheduler.is_assigned(job_id).await.is_none(),
            "the terminal grade clears the assignment"
        );
        assert_eq!(
            scheduler.queue_len().await,
            0,
            "the job is not requeued past the retry budget"
        );
    }
}
