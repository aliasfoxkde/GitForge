//! Job executor with container pooling

use crate::fault::{fault_error, fault_outcome};
use crate::mount_lock::lock_job_mounts;
use gitforge_common::{Fault, JobId, PipelineRunId, RepoId, Result, VolumeSpec};
use gitforge_sandbox::{
    DockerSandbox, OutputSink, PoolIdentity, Sandbox, SandboxInstance, SandboxLimits, StepResult,
};
use gitforge_storage::{
    Artifact, ArtifactReceipt, ArtifactStore, FileJobLogStore, FileStorage, JobReceipt, LogReceipt,
    ReceiptStatus, MAX_LOG_BYTES, RECEIPT_VERSION,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::sync::RwLock;
use tokio::time::{timeout, Duration, Instant};

/// Default number of pre-warmed containers per image
const POOL_SIZE: usize = 2;

/// How long a pooled container may sit in the pool before it is
/// destroyed. A pooled container is a spare, not a reservation: keeping
/// one past its TTL only holds resources for a job that may never come.
const POOL_TTL: Duration = Duration::from_secs(1800);

/// The warm pool's time-to-live.
///
/// One definition, shared by the in-process pool (which expires a spare
/// before handing it out) and the reaper's policy (which decides when an
/// orphan may be reclaimed). Two different numbers would let the two
/// mechanisms disagree about the same container.
pub fn pool_ttl() -> Duration {
    POOL_TTL
}

/// A pooled container and the moment it entered the pool.
struct PooledInstance {
    instance: SandboxInstance,
    created_at: Instant,
}

/// Sandbox acquisition ceiling in seconds. Container creation under load
/// (whole layer-stack copies on the daemon's old vfs storage) could
/// legitimately take minutes, so operators can raise the 60-second default
/// instead of watching jobs fail before the daemon ever answered. Storage
/// has since moved to overlay2 and creation is fast, but the escape hatch
/// stays for loaded hosts.
///
/// The ceiling is also load-aware: when the 1-minute load average already
/// exceeds the CPU count, the daemon is saturated and container creation
/// queues behind everything else — failing the job there wastes a whole
/// pipeline cycle for an acquisition that would have landed (the
/// 2026-10-03 incident ledger: acquisition timeout at load 66, clean
/// re-fire on the next window). The cap scales linearly with load up to
/// three times the default. An explicit GITFORGE_SANDBOX_ACQUIRE_SECS
/// still wins over any load scaling.
fn sandbox_acquire_timeout() -> Duration {
    const DEFAULT_SECS: u64 = 60;
    if let Some(pinned) = std::env::var("GITFORGE_SANDBOX_ACQUIRE_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
    {
        return Duration::from_secs(pinned);
    }
    let load1 = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| {
            text.split_whitespace()
                .next()
                .and_then(|field| field.parse::<f64>().ok())
        });
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    Duration::from_secs(acquire_timeout_secs(DEFAULT_SECS, load1, cores))
}

/// Pure scaling rule for the acquisition ceiling: `default_secs` while the
/// load per core is under 1.0, then linear growth to `3 × default_secs`
/// at (or past) 3 loads per core. Unreadable load or a zero core count
/// degrades to the plain default.
fn acquire_timeout_secs(default_secs: u64, load1: Option<f64>, cores: usize) -> u64 {
    const MAX_FACTOR: f64 = 3.0;
    let Some(load) = load1 else {
        return default_secs;
    };
    let cores = cores.max(1) as f64;
    let loads_per_core = (load / cores).max(1.0);
    let factor = loads_per_core.min(MAX_FACTOR);
    ((default_secs as f64) * factor).round() as u64
}

/// Sandbox memory ceiling in megabytes. Debug codegen and linking of
/// test binaries that statically link native crypto (aws-lc-sys via
/// jsonwebtoken 11, libgit2) transiently pins the full 4GiB default and
/// gets SIGKILLed by the cgroup, so operators on CI-capable hosts can
/// raise the ceiling per deployment.
fn sandbox_limits() -> SandboxLimits {
    const DEFAULT_MB: u64 = 4096;
    const DEFAULT_CPU_CORES: u32 = 1;
    let memory_mb = std::env::var("GITFORGE_SANDBOX_MEMORY_MB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|mb| *mb >= 128)
        .unwrap_or(DEFAULT_MB);
    let cpu_cores = std::env::var("GITFORGE_SANDBOX_CPU_CORES")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|cores| (1..=64).contains(cores))
        .unwrap_or(DEFAULT_CPU_CORES);
    SandboxLimits {
        memory_mb,
        cpu_cores,
        ..SandboxLimits::default()
    }
}

/// Recognize a step failure as the container backend failing rather than
/// the commit failing. When the OCI runtime cannot start or resume the
/// process, the daemon surfaces the runtime's own diagnostic as the step's
/// stderr and a non-zero exit code (F45's "OCI runtime exec failed: …
/// no space left on device"). A compiler error never carries these
/// markers, so honest code failures keep their red X.
fn step_failed_by_infrastructure(stderr: &str) -> bool {
    const OCI_MARKERS: [&str; 4] = [
        "OCI runtime exec failed",
        "no space left on device",
        "runc create failed",
        "runc run failed",
    ];
    OCI_MARKERS.iter().any(|marker| {
        stderr
            .to_ascii_lowercase()
            .contains(&marker.to_ascii_lowercase())
    })
}

/// First non-empty line of a diagnostic, for bounded error strings.
fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("<no diagnostic output>")
}

/// Commands that unconditionally download over the network at job runtime.
/// `rustup component add` is deliberately absent: rustup short-circuits an
/// already-installed component without touching the network, so pipeline
/// steps may keep using it.
const RUNTIME_TOOLCHAIN_FETCHES: &[&str] = &[
    "rustup toolchain install",
    "rustup toolchain update",
    "rustup update",
    "rustup self update",
    "rustup target add",
];

/// Return the first step whose command fetches a toolchain over the
/// network, for the runner's preflight (F25). Scanning is line-based and
/// skips comment lines; quoting is not parsed, so a quoted mention inside
/// an executed command still trips it — a conservative trade for a check
/// whose false negative is a stalled run.
fn runtime_toolchain_fetch(steps: &[JobStep]) -> Option<String> {
    for step in steps {
        for line in step.run.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let lowered = line.to_ascii_lowercase();
            for pattern in RUNTIME_TOOLCHAIN_FETCHES {
                if lowered.contains(pattern) {
                    return Some(format!(
                        "step '{}' fetches a toolchain at runtime",
                        step.name
                    ));
                }
            }
        }
    }
    None
}

/// A pool of pre-warmed container instances
pub struct ContainerPool {
    pools: Arc<RwLock<HashMap<String, Vec<PooledInstance>>>>, // image -> instances
    sandbox: Arc<DockerSandbox>,
    /// Ownership identity of this pool. Every pooled container carries it
    /// as labels, so a later runner process can recognise the containers
    /// this pool left behind and reclaim them (GF-17).
    identity: PoolIdentity,
    /// How long a pooled container may sit before it is destroyed.
    ttl: Duration,
}

impl ContainerPool {
    /// Create a new container pool owned by `identity`.
    pub async fn new(identity: PoolIdentity) -> Result<Self> {
        let sandbox = DockerSandbox::connect_required().await?;
        Ok(Self {
            pools: Arc::new(RwLock::new(HashMap::new())),
            sandbox: Arc::new(sandbox),
            identity,
            ttl: POOL_TTL,
        })
    }

    /// The pool's ownership identity. The agent uses it to reclaim the
    /// containers this pool orphaned when a previous runner process died.
    pub fn identity(&self) -> &PoolIdentity {
        &self.identity
    }

    /// Pre-warm containers for an image
    pub async fn prewarm(&self, image: &str, count: usize) -> Result<()> {
        let mut pools = self.pools.write().await;
        let instances = pools.entry(image.to_string()).or_insert_with(Vec::new);

        while instances.len() < count {
            match self
                .sandbox
                .create_pooled(&self.identity, image, sandbox_limits())
                .await
            {
                Ok(instance) => {
                    tracing::info!("pre-warmed container for image {}", image);
                    instances.push(PooledInstance {
                        instance,
                        created_at: Instant::now(),
                    });
                }
                Err(e) => {
                    tracing::warn!("failed to pre-warm container: {}", e);
                    break;
                }
            }
        }
        Ok(())
    }

    /// Get a container from the pool, creating one if needed.
    ///
    /// `volumes` are the host mounts the job asked for (cache
    /// directories, tmpfs scratch). They are honoured when the container
    /// is created; a pooled container is only reused for jobs that need no
    /// mounts, because a pooled container cannot gain a mount afterwards.
    pub async fn acquire(
        &self,
        job_id: &JobId,
        image: &str,
        workspace_path: Option<&str>,
        volumes: &[VolumeSpec],
    ) -> Result<SandboxInstance> {
        if workspace_path.is_some() {
            return self
                .sandbox
                .create_with_workspace(*job_id, image, sandbox_limits(), workspace_path, volumes)
                .await;
        }
        if !volumes.is_empty() {
            // A mount is baked in at creation time, so a pooled container
            // (created without one) cannot serve this job.
            return self
                .sandbox
                .create(*job_id, image, sandbox_limits(), volumes)
                .await;
        }
        // Try to get from pool. A container that outlived the pool's TTL
        // is destroyed rather than handed out: it is a spare, not a
        // reservation, and a stale spare costs the same resources as a
        // fresh one without the warmth.
        let ttl = self.ttl;
        let mut expired: Vec<SandboxInstance> = Vec::new();
        let mut fresh: Option<SandboxInstance> = None;
        {
            let mut pools = self.pools.write().await;
            if let Some(instances) = pools.get_mut(image) {
                while let Some(entry) = instances.pop() {
                    if entry.created_at.elapsed() >= ttl {
                        expired.push(entry.instance);
                    } else {
                        fresh = Some(entry.instance);
                        break;
                    }
                }
            }
        }
        for stale in expired {
            tracing::info!(
                "destroying pooled container {} that outlived its TTL",
                stale.container_id
            );
            if let Err(error) = self.sandbox.destroy(stale).await {
                tracing::warn!("failed to destroy expired pooled container: {}", error);
            }
        }
        if let Some(instance) = fresh {
            tracing::debug!("reusing pooled container for job {}", job_id);
            return Ok(instance);
        }

        // Pool empty or no pool for this image, create new
        tracing::debug!("creating new container for job {} (pool empty)", job_id);
        self.sandbox
            .create(*job_id, image, sandbox_limits(), &[])
            .await
    }

    /// Return a container to the pool
    pub async fn release(
        &self,
        image: &str,
        instance: SandboxInstance,
        workspace_path: Option<&str>,
    ) {
        if workspace_path.is_some() {
            if let Err(error) = self.sandbox.destroy(instance).await {
                tracing::warn!("failed to destroy workspace container: {}", error);
            }
            return;
        }
        let mut pools = self.pools.write().await;
        let instances = pools.entry(image.to_string()).or_insert_with(Vec::new);

        if instances.len() < POOL_SIZE {
            if let Err(e) = self.sandbox.destroy(instance).await {
                tracing::warn!("failed to reset pooled container: {}", e);
                return;
            }
            // Create fresh instance for the pool. It carries the pool's
            // ownership labels, so it is reclaimable if this process dies
            // with it still warm (GF-17).
            match self
                .sandbox
                .create_pooled(&self.identity, image, sandbox_limits())
                .await
            {
                Ok(new_instance) => {
                    instances.push(PooledInstance {
                        instance: new_instance,
                        created_at: Instant::now(),
                    });
                    tracing::debug!("returned container to pool");
                }
                Err(e) => {
                    tracing::warn!("failed to create replacement container: {}", e);
                }
            }
        } else {
            // Pool full, destroy
            if let Err(e) = self.sandbox.destroy(instance).await {
                tracing::warn!("failed to destroy excess container: {}", e);
            }
        }
    }

    /// Destroy every container this pool holds.
    ///
    /// The pool exists only in this process's memory, so a runner that
    /// stops without draining leaves its containers running with nobody
    /// left to own them: they outlive the process, no job row refers to
    /// them, and no other cleanup path in the tree can reach them
    /// (GF-17). Draining on shutdown is what keeps a pooled container
    /// from outliving the pool that made it.
    pub async fn drain(&self) {
        let drained: Vec<SandboxInstance> = {
            let mut pools = self.pools.write().await;
            let mut drained = Vec::new();
            for instances in pools.values_mut() {
                for entry in instances.drain(..) {
                    drained.push(entry.instance);
                }
            }
            pools.clear();
            drained
        };
        for instance in drained {
            if let Err(error) = self.sandbox.destroy(instance).await {
                tracing::warn!("failed to destroy pooled container on drain: {}", error);
            }
        }
    }

    /// Destroy the pooled containers that have outlived their TTL.
    /// Returns how many were destroyed.
    pub async fn sweep_expired(&self) -> usize {
        let ttl = self.ttl;
        let expired: Vec<SandboxInstance> = {
            let mut pools = self.pools.write().await;
            let mut expired = Vec::new();
            for instances in pools.values_mut() {
                let mut kept = Vec::with_capacity(instances.len());
                for entry in instances.drain(..) {
                    if entry.created_at.elapsed() >= ttl {
                        expired.push(entry.instance);
                    } else {
                        kept.push(entry);
                    }
                }
                *instances = kept;
            }
            expired
        };
        let count = expired.len();
        for instance in expired {
            if let Err(error) = self.sandbox.destroy(instance).await {
                tracing::warn!("failed to destroy expired pooled container: {}", error);
            }
        }
        count
    }
}

/// Job executor
#[allow(clippy::type_complexity)]
pub struct JobExecutor {
    pool: ContainerPool,
    active_job_count: Arc<RwLock<usize>>, // number of jobs currently executing
    active_instances: Arc<RwLock<HashMap<JobId, (String, Option<String>, SandboxInstance)>>>, // job_id -> (image, workspace, instance)
    artifact_storage: Arc<FileStorage>,
    log_store: Arc<FileJobLogStore>,
}

impl JobExecutor {
    /// The identity of the pool this executor owns.
    pub fn pool_identity(&self) -> &PoolIdentity {
        self.pool.identity()
    }

    /// Create a new job executor whose container pool is owned by
    /// `identity`.
    pub async fn new(identity: PoolIdentity) -> Result<Self> {
        let pool = ContainerPool::new(identity).await?;
        let storage_root = std::env::var("GITFORGE_ARTIFACT_ROOT")
            .unwrap_or_else(|_| "target/gitforge-artifacts".to_string());
        let artifact_storage = FileStorage::new(storage_root.clone()).await?;
        let log_store = FileJobLogStore::new(&storage_root).await?;
        Ok(Self {
            pool,
            active_instances: Arc::new(RwLock::new(HashMap::new())),
            active_job_count: Arc::new(RwLock::new(0)),
            artifact_storage: Arc::new(artifact_storage),
            log_store: Arc::new(log_store),
        })
    }

    async fn collect_artifacts(
        &self,
        job_id: JobId,
        workspace_path: Option<&str>,
    ) -> Vec<ArtifactReceipt> {
        let Some(workspace_path) = workspace_path else {
            return Vec::new();
        };
        let artifact_dir = Path::new(workspace_path).join("artifacts");
        let mut entries = match fs::read_dir(&artifact_dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                tracing::warn!(%error, path = %artifact_dir.display(), "failed to read artifact directory");
                return Vec::new();
            }
        };
        let mut receipts = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path: PathBuf = entry.path();
            let Ok(metadata) = entry.metadata().await else {
                continue;
            };
            if !metadata.is_file() || metadata.len() > gitforge_storage::receipt::MAX_ARTIFACT_BYTES
            {
                tracing::warn!(path = %path.display(), "skipping invalid or oversized artifact");
                continue;
            }
            let name = path
                .strip_prefix(&artifact_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            let Ok(mut artifact) = Artifact::from_file(job_id, name.clone(), &path).await else {
                continue;
            };
            let Ok(data) = fs::read(&path).await else {
                continue;
            };
            artifact.path = path.to_string_lossy().to_string();
            if let Err(error) = self.artifact_storage.put(&artifact, &data).await {
                tracing::warn!(%error, path = %path.display(), "failed to persist artifact");
                continue;
            }
            receipts.push(ArtifactReceipt {
                name,
                uri: format!("gitforge://artifact/{}", artifact.id),
                sha256: artifact.checksum,
                bytes: artifact.size_bytes,
                media_type: artifact.content_type,
            });
        }
        receipts
    }

    /// Collect stdout/stderr from step results, bound to max_size, and store as LogReceipt.
    async fn collect_logs(&self, job_id: JobId, step_results: &[StepResult]) -> Option<LogReceipt> {
        // Concatenate all stdout and stderr
        let mut combined = String::new();
        for (i, sr) in step_results.iter().enumerate() {
            if !sr.stdout.is_empty() {
                combined.push_str(&format!("[step {} stdout]\n{}\n", i, sr.stdout));
            }
            if !sr.stderr.is_empty() {
                combined.push_str(&format!("[step {} stderr]\n{}\n", i, sr.stderr));
            }
        }

        let data = combined.into_bytes();
        match self
            .log_store
            .bounded_put(job_id, data, MAX_LOG_BYTES)
            .await
        {
            Ok(receipt) => {
                tracing::debug!("stored {} byte log for job {}", receipt.bytes, job_id);
                Some(receipt)
            }
            Err(e) => {
                tracing::warn!("failed to store job log: {}", e);
                None
            }
        }
    }

    /// Pre-warm containers for an image
    pub async fn prewarm(&self, image: &str, count: usize) -> Result<()> {
        self.pool.prewarm(image, count).await
    }

    /// Execute a job
    pub async fn execute(&self, job: ExecutableJob) -> JobResult {
        self.execute_with_output(job, None).await
    }

    /// Fail the job in seconds — before any sandbox is acquired — when a
    /// step would fetch a toolchain over the network at runtime (F25).
    fn job_preflight_failure(job: &ExecutableJob) -> Option<String> {
        runtime_toolchain_fetch(&job.steps)
    }

    /// Best-effort removal of containers left by a failed acquisition.
    ///
    /// When acquisition is abandoned (timeout or creation error) the Docker
    /// daemon may still have materialized the container server-side; without
    /// reaping, every slow acquisition leaks a container that never starts.
    async fn reap_attempt_containers(&self, job_id: JobId) {
        if let Err(error) = self.pool.sandbox.remove_job_containers(job_id).await {
            tracing::warn!(%job_id, %error, "failed to reap containers after failed acquisition");
        }
    }

    /// Execute a job and forward sandbox output while each step is running.
    /// The sink is optional so existing callers and local tests retain the
    /// original accumulated-result behavior.
    pub async fn execute_with_output(
        &self,
        mut job: ExecutableJob,
        output_sink: Option<Arc<dyn OutputSink>>,
    ) -> JobResult {
        let job_id = job.job_id; // Copy type
        let started_at = chrono::Utc::now();

        // Fault injection (M10): when the job carries a fault request, the
        // runner simulates the outcome and never acquires a sandbox or runs
        // a step. The outcome mapping is the pure core in crate::fault;
        // this is the only place that turns it into a JobResult.
        if let Some(fault) = job.fault {
            let outcome = fault_outcome(fault);
            let completed_at = chrono::Utc::now();
            tracing::warn!(%job_id, fault = fault.as_str(), "simulating injected fault");
            return JobResult {
                job_id,
                success: outcome.success,
                exit_code: outcome.exit_code,
                step_results: Vec::new(),
                artifacts: Vec::new(),
                logs: None,
                started_at,
                completed_at,
                infrastructure_failure: false,
                timed_out: outcome.timed_out,
                error: Some(fault_error(fault)),
                workspace_path: job.working_dir.clone(),
            };
        }
        let job_timeout = Duration::from_secs(job.timeout_secs.clamp(5, 24 * 60 * 60));
        let deadline = Instant::now() + job_timeout;
        tracing::info!("executing job {}", job_id);

        // Toolchain preflight (F25): the sandbox has no egress, so a step
        // that tries to download a toolchain stalls mid-run and dies with a
        // truncated-transfer error after burning the job's whole budget
        // (run 6d5bac16 / job 2bb48a38). Refuse the job up front with the
        // remedy in the message instead. This is a policy refusal, not a
        // backend fault — the infrastructure flag stays false.
        if let Some(violation) = Self::job_preflight_failure(&job) {
            let completed_at = chrono::Utc::now();
            tracing::warn!(%job_id, step = %violation, "toolchain preflight failed");
            return JobResult {
                job_id,
                success: false,
                exit_code: -1,
                step_results: Vec::new(),
                artifacts: Vec::new(),
                logs: None,
                started_at,
                completed_at,
                infrastructure_failure: false,
                timed_out: false,
                error: Some(format!(
                    "toolchain preflight failed: {violation}. The job image is \
                     offline by contract (CARGO_NET_OFFLINE=true, no egress); \
                     toolchains must be baked into the image at build time. \
                     Add the toolchain to infrastructure/docker/ci-rust.Dockerfile, \
                     rebuild, and bump the image tag."
                )),
                workspace_path: job.working_dir.clone(),
            };
        }

        // GF-11: two jobs that mount the same host directory must not run
        // at the same time. A shared build cache is exactly that: a
        // rebuild in one run replaces the binaries another run is about to
        // execute, and that run dies with ENOENT on the missing binary
        // (measured 2026-11-05 on the DIL repository, where two coverage
        // jobs lost their test binaries to a concurrent rebuild). The
        // runner holds an exclusive advisory lock on every writable host
        // directory the job mounts for the whole job. The wait is charged
        // to the job's own budget: a job that cannot get the directory is
        // refused instead of running against a directory another job is
        // writing to.
        let lock_wait = deadline.saturating_duration_since(Instant::now());
        let cache_root = gitforge_common::cache_root();
        let docker_socket = gitforge_common::docker_socket();
        let (mount_locks, locked_volumes) = match lock_job_mounts(
            &job.image,
            &job.volumes,
            &cache_root,
            &docker_socket,
            lock_wait,
        )
        .await
        {
            Ok(locked) => locked,
            Err(error) => {
                let completed_at = chrono::Utc::now();
                tracing::warn!(%job_id, %error, "could not lock the job's shared host mounts");
                return JobResult {
                    job_id,
                    success: false,
                    exit_code: -1,
                    step_results: Vec::new(),
                    artifacts: Vec::new(),
                    logs: None,
                    started_at,
                    completed_at,
                    timed_out: false,
                    error: Some(format!("shared mount unavailable: {error}")),
                    workspace_path: job.working_dir.clone(),
                    infrastructure_failure: true,
                };
            }
        };
        let _mount_locks = mount_locks;
        job.volumes = locked_volumes;

        // Acquire container from pool. Both failure shapes here are the
        // container backend failing, not the commit (F40's wedged podman
        // surfaced exactly as the Err arm), so they carry the backend
        // probe delta and the infrastructure outcome.
        let acquire_timeout = job_timeout.min(sandbox_acquire_timeout());
        let instance = match timeout(
            acquire_timeout,
            self.pool.acquire(
                &job_id,
                &job.image,
                job.working_dir.as_deref(),
                &job.volumes,
            ),
        )
        .await
        {
            Err(_) => {
                self.reap_attempt_containers(job_id).await;
                let completed_at = chrono::Utc::now();
                return JobResult {
                    job_id,
                    success: false,
                    exit_code: -1,
                    step_results: Vec::new(),
                    artifacts: Vec::new(),
                    logs: None,
                    started_at,
                    completed_at,
                    timed_out: false,
                    error: Some(format!(
                        "failed to create sandbox: acquisition timed out after {} seconds; \
                         backend probe: {}",
                        acquire_timeout.as_secs(),
                        self.pool.sandbox.backend_health().await.detail
                    )),
                    workspace_path: job.working_dir.clone(),
                    infrastructure_failure: true,
                };
            }
            Ok(Err(e)) => {
                self.reap_attempt_containers(job_id).await;
                let completed_at = chrono::Utc::now();
                return JobResult {
                    job_id,
                    success: false,
                    exit_code: -1,
                    step_results: Vec::new(),
                    artifacts: Vec::new(),
                    logs: None,
                    started_at,
                    completed_at,
                    timed_out: false,
                    error: Some(format!(
                        "failed to create sandbox: {e}; backend probe: {}",
                        self.pool.sandbox.backend_health().await.detail
                    )),
                    workspace_path: job.working_dir.clone(),
                    infrastructure_failure: true,
                };
            }
            Ok(Ok(instance)) => instance,
        };

        // Preflight the acquired container with a real exec before charging
        // the job with any step outcome (F45: with the host scratch fs
        // full, the daemon still creates the container but every exec dies
        // at the OCI layer — which previously read as a red X on the
        // commit). A backend that cannot even run `:` fails as
        // infrastructure, with the probe delta in the error.
        if let Some(probe_error) = self.preflight_exec(&instance, deadline).await {
            if timeout(
                Duration::from_secs(15),
                self.pool.sandbox.destroy(instance.clone()),
            )
            .await
            .is_err()
            {
                tracing::error!(%job_id, "preflight-failed sandbox teardown exceeded 15 seconds");
            }
            let completed_at = chrono::Utc::now();
            return JobResult {
                job_id,
                success: false,
                exit_code: -1,
                step_results: Vec::new(),
                artifacts: Vec::new(),
                logs: None,
                started_at,
                completed_at,
                timed_out: false,
                error: Some(format!(
                    "container backend preflight failed: {probe_error}; \
                     backend probe: {}",
                    self.pool.sandbox.backend_health().await.detail
                )),
                workspace_path: job.working_dir.clone(),
                infrastructure_failure: true,
            };
        }

        // Increment active job count
        {
            let mut count = self.active_job_count.write().await;
            *count += 1;
        }

        // Store active instance
        {
            let mut instances = self.active_instances.write().await;
            instances.insert(
                job_id,
                (job.image.clone(), job.working_dir.clone(), instance.clone()),
            );
        }

        // Execute steps
        let mut step_results = Vec::new();
        let mut success = true;
        let mut final_exit_code = 0;
        let mut timed_out = false;
        let mut infrastructure_failure = false;
        let mut failure_error = None;

        for step in &job.steps {
            tracing::debug!("executing step: {}", step.name);
            let cmd = vec!["sh", "-c", &step.run];

            // Job-level env first, step-level env layered over it (step wins).
            let mut env_pairs: Vec<String> = job
                .env
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            if let Some(step_env) = &step.env {
                env_pairs.extend(step_env.iter().map(|(key, value)| format!("{key}={value}")));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            let result = if remaining.is_zero() {
                Err(gitforge_common::Error::timeout(
                    "job timed out before step started",
                ))
            } else {
                timeout(
                    remaining,
                    self.pool.sandbox.execute_with_env(
                        &instance,
                        &cmd,
                        &env_pairs,
                        output_sink.clone(),
                    ),
                )
                .await
                .map_err(|_| gitforge_common::Error::timeout("job timed out"))
                .and_then(|result| result)
            };

            match result {
                Ok(step_result) => {
                    step_results.push(step_result.clone());
                    if step_result.exit_code != 0 {
                        success = false;
                        final_exit_code = step_result.exit_code;
                        // A non-zero exit is a code failure except when the
                        // OCI runtime itself could not run the process —
                        // exactly how F45's full-scratch host presented.
                        if step_failed_by_infrastructure(&step_result.stderr) {
                            infrastructure_failure = true;
                            failure_error = Some(format!(
                                "step {} failed at the container layer ({}); backend probe: {}",
                                step.name,
                                first_line(&step_result.stderr),
                                self.pool.sandbox.backend_health().await.detail
                            ));
                        }
                        tracing::error!(
                            "step {} failed with exit code {}",
                            step.name,
                            step_result.exit_code
                        );
                        break;
                    }
                }
                Err(e) => {
                    success = false;
                    final_exit_code = -1;
                    timed_out = deadline <= Instant::now();
                    // An exec that errors at the transport/OCI layer is the
                    // backend failing, unless the job deadline already
                    // passed (timeout wins — that is our kill, not a
                    // backend fault).
                    if !timed_out {
                        infrastructure_failure = true;
                        failure_error = Some(format!(
                            "execution error: {e}; backend probe: {}",
                            self.pool.sandbox.backend_health().await.detail
                        ));
                    } else {
                        failure_error = Some(format!("execution error: {e}"));
                    }
                    step_results.push(StepResult {
                        exit_code: -1,
                        stdout: String::new(),
                        stderr: failure_error.clone().unwrap_or_default(),
                    });
                    break;
                }
            }
        }

        // A dropped Docker exec stream does not guarantee that the process
        // inside the container has exited.  Tear down the exact container
        // immediately on timeout, before artifact/log collection, so timed-out
        // jobs cannot leave an active exec or conmon helper behind.
        if timed_out
            && timeout(
                Duration::from_secs(15),
                self.pool.sandbox.destroy(instance.clone()),
            )
            .await
            .is_err()
        {
            tracing::error!(%job_id, "timed-out sandbox teardown exceeded 15 seconds");
        }

        // Collect artifacts
        let artifacts = self
            .collect_artifacts(job_id, job.working_dir.as_deref())
            .await;

        // Collect logs
        let logs = self.collect_logs(job_id, &step_results).await;

        // Return container to pool
        let released = {
            let mut instances = self.active_instances.write().await;
            instances.remove(&job_id)
        };
        if let (Some((image, workspace, inst)), false) = (released, timed_out) {
            // The teardown has to COMPLETE. A cancelled teardown leaves the
            // job's container running forever (measured 2026-11-05: nine
            // leaked containers, one per DIL job whose workspace walk
            // exceeded the budget - and a leaked container blocks every
            // release cutover, whose drain gate counts live job
            // containers). The workspace ownership cleanup is bounded
            // inside the sandbox, so what remains here is a stop and a
            // remove; the budget covers them with room to spare.
            if timeout(
                Duration::from_secs(60),
                self.pool.release(&image, inst, workspace.as_deref()),
            )
            .await
            .is_err()
            {
                // The teardown did not finish. Leaving the container behind
                // is not an option: a container nobody stops runs forever,
                // and the release drain gate counts live job containers, so
                // one abandoned container blocks every future cutover
                // (measured 2026-11-05: eight leaked containers from
                // succeeded jobs, and a release that could not drain for
                // four hours). Remove it by job label, forcefully, without
                // the workspace walk that timed out.
                tracing::error!(
                    "timed out cleaning up sandbox for job {}; forcing container removal",
                    job_id
                );
                match uuid::Uuid::parse_str(&job_id.to_string()) {
                    Ok(uuid) => {
                        let removed = timeout(
                            Duration::from_secs(30),
                            self.pool.sandbox.remove_job_containers(JobId::from(uuid)),
                        )
                        .await;
                        match removed {
                            Ok(Ok(())) => {
                                tracing::info!(
                                    "forced container removal finished for job {}",
                                    job_id
                                );
                            }
                            Ok(Err(error)) => {
                                tracing::error!(
                                    "forced container removal failed for job {}: {}",
                                    job_id,
                                    error
                                );
                            }
                            Err(_) => {
                                tracing::error!(
                                    "forced container removal did not finish for job {}",
                                    job_id
                                );
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!(
                            "job {} has no parseable id, so its container cannot be removed by label: {}",
                            job_id,
                            error
                        );
                    }
                }
            }
        }

        // Decrement active job count
        {
            let mut count = self.active_job_count.write().await;
            *count = count.saturating_sub(1);
        }

        let completed_at = chrono::Utc::now();
        tracing::info!("job {} completed: success={}", job_id, success);

        JobResult {
            job_id,
            success,
            exit_code: final_exit_code,
            step_results,
            artifacts,
            logs,
            started_at,
            completed_at,
            error: if success {
                None
            } else {
                failure_error.or_else(|| Some("job failed".to_string()))
            },
            workspace_path: job.working_dir.clone(),
            infrastructure_failure,
            timed_out,
        }
    }

    /// Prove the acquired container can actually exec: run `:` (no-op) with
    /// a bounded window. `Some(detail)` means the backend is unusable and
    /// the job must fail as infrastructure before any real step runs.
    async fn preflight_exec(
        &self,
        instance: &SandboxInstance,
        deadline: Instant,
    ) -> Option<String> {
        let window =
            Duration::from_secs(30).min(deadline.saturating_duration_since(Instant::now()));
        let probe = timeout(
            window,
            self.pool.sandbox.execute(instance, &["sh", "-c", ":"]),
        )
        .await;
        match probe {
            Err(_) => Some(format!(
                "preflight exec did not answer within {}s",
                window.as_secs()
            )),
            Ok(Err(error)) => Some(format!("preflight exec error: {error}")),
            Ok(Ok(step)) if step.exit_code != 0 => Some(format!(
                "preflight exec exited {}: {}",
                step.exit_code,
                first_line(&step.stderr)
            )),
            Ok(Ok(_)) => None,
        }
    }

    /// Cancel a running job
    pub async fn cancel(&self, job_id: &JobId) -> Result<()> {
        let instance = {
            let mut instances = self.active_instances.write().await;
            instances.remove(job_id)
        };
        if let Some((_image, _workspace, inst)) = instance {
            self.pool.sandbox.destroy(inst).await?;
        }
        Ok(())
    }

    /// Get the number of active jobs
    pub async fn active_job_count(&self) -> usize {
        *self.active_job_count.read().await
    }

    /// Wait for all active jobs to complete
    pub async fn wait_for_jobs_complete(&self, timeout_duration: Duration) -> bool {
        let start = tokio::time::Instant::now();
        while *self.active_job_count.read().await > 0 {
            if start.elapsed() >= timeout_duration {
                tracing::warn!(
                    "timeout waiting for {} active jobs to complete",
                    *self.active_job_count.read().await
                );
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        true
    }

    /// Cancel all active jobs and drain active_instances
    pub async fn cancel_all_jobs(&self) {
        let instances = {
            let mut instances = self.active_instances.write().await;
            std::mem::take(&mut *instances)
        };

        for (_job_id, (_image, _workspace, instance)) in instances {
            if let Err(e) = self.pool.sandbox.destroy(instance).await {
                tracing::warn!("failed to destroy sandbox during cancel_all_jobs: {}", e);
            }
        }

        // The warm pool is drained too. It is not reachable from
        // `active_instances` (a pooled container never ran a job), and a
        // pool that outlives its process is a leak with no owner
        // (GF-17).
        self.pool.drain().await;

        let mut count = self.active_job_count.write().await;
        *count = 0;
    }
}

/// Job to execute
#[derive(Debug, Clone)]
pub struct ExecutableJob {
    pub job_id: JobId,
    pub pipeline_run_id: PipelineRunId,
    pub repository_id: Option<RepoId>,
    pub base_sha: Option<String>,
    pub image: String,
    pub steps: Vec<JobStep>,
    pub env: HashMap<String, String>,
    /// Host mounts the job's container needs (cache directories, tmpfs
    /// scratch). Requested by the pipeline definition.
    pub volumes: Vec<VolumeSpec>,
    pub working_dir: Option<String>,
    pub timeout_secs: u64,
    /// Failure-injection request (M10). `Some` means the runner grades the
    /// job from the fault without executing any step; only possible when
    /// the deployment's fault-injection rollout flag is enabled (the
    /// parser rejects the key otherwise).
    pub fault: Option<Fault>,
}

impl ExecutableJob {
    /// Create a new executable job
    pub fn new(job_id: JobId, pipeline_run_id: PipelineRunId, image: String) -> Self {
        Self {
            job_id,
            pipeline_run_id,
            repository_id: None,
            base_sha: None,
            image,
            steps: Vec::new(),
            env: HashMap::new(),
            volumes: Vec::new(),
            working_dir: None,
            timeout_secs: 300,
            fault: None,
        }
    }

    pub fn with_steps(mut self, steps: Vec<JobStep>) -> Self {
        self.steps = steps;
        self
    }

    pub fn with_env(mut self, env: HashMap<String, String>) -> Self {
        self.env = env;
        self
    }

    /// Declare the host mounts the job's container needs.
    pub fn with_volumes(mut self, volumes: Vec<VolumeSpec>) -> Self {
        self.volumes = volumes;
        self
    }

    pub fn with_timeout(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }
}

/// A single step in a job
#[derive(Debug, Clone)]
pub struct JobStep {
    pub name: String,
    pub run: String,
    pub env: Option<HashMap<String, String>>,
    pub working_directory: Option<String>,
}

impl JobStep {
    pub fn new(name: &str, run: &str) -> Self {
        Self {
            name: name.to_string(),
            run: run.to_string(),
            env: None,
            working_directory: None,
        }
    }
}

/// Job execution result
#[derive(Debug)]
pub struct JobResult {
    pub job_id: JobId,
    pub success: bool,
    pub exit_code: i32,
    pub step_results: Vec<StepResult>,
    pub artifacts: Vec<ArtifactReceipt>,
    pub logs: Option<LogReceipt>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub completed_at: chrono::DateTime<chrono::Utc>,
    pub error: Option<String>,
    /// Workspace path where the job executed
    pub workspace_path: Option<String>,
    /// The container backend — not the commit — failed this job (R6.3):
    /// acquisition failure, a failed preflight exec, an OCI-layer exec
    /// error, or a step that died on the host's exhausted scratch fs.
    pub infrastructure_failure: bool,
    /// The job deadline elapsed while work was in flight. Reported on the
    /// wire instead of inferred from error text — string-matching "timeout"
    /// in the message mis-graded jobs whose error merely mentioned it, and
    /// never fired for the runner's own kill path.
    pub timed_out: bool,
}

impl JobResult {
    /// Determine receipt status from job result
    fn status(&self) -> ReceiptStatus {
        if self.success {
            ReceiptStatus::Succeeded
        } else if self.timed_out {
            ReceiptStatus::TimedOut
        } else if self.infrastructure_failure {
            ReceiptStatus::InfrastructureFailure
        } else {
            ReceiptStatus::Failed
        }
    }
}

impl JobResult {
    /// Build a `JobReceipt` from this result, using metadata from `job`.
    ///
    /// Returns `None` if the receipt fails validation.
    pub fn receipt(&self, job: &ExecutableJob) -> Option<JobReceipt> {
        let status = self.status();

        let commands: Vec<String> = job.steps.iter().map(|s| s.run.clone()).collect();
        let working_directory = job.working_dir.clone();
        let (output_sha, output_bytes) = Self::compute_output_sha(&self.artifacts);

        // Build log and artifact URI lists from receipts
        let log_uri: Vec<String> = self.logs.iter().map(|l| l.uri.clone()).collect();
        let artifact_uri: Vec<String> = self.artifacts.iter().map(|a| a.uri.clone()).collect();

        let mut receipt = JobReceipt {
            receipt_version: RECEIPT_VERSION,
            work_request_id: None,
            pipeline_run_id: job.pipeline_run_id,
            job_id: self.job_id,
            repository_id: job.repository_id,
            base_sha: job.base_sha.clone(),
            head_sha: job.base_sha.clone(), // Head SHA same as base for single-commit jobs
            workspace_path: self.workspace_path.clone(),
            run_id: Some(format!("run-{}", self.job_id)), // Generate run ID from job ID
            status,
            commands,
            working_directory,
            exit_code: Some(self.exit_code),
            changed_paths: Vec::new(),
            started_at: self.started_at,
            completed_at: self.completed_at,
            output_sha,
            output_bytes,
            stable_uri: format!("gitforge://job/{}", self.job_id),
            log_uri,
            artifact_uri,
            logs: self.logs.clone(),
            artifacts: self.artifacts.clone(),
            error: self.error.clone(),
            receipt_signature: None,
        };

        // Sign the receipt for integrity verification
        receipt.receipt_signature = Some(receipt.compute_signature());

        // Validate before returning
        receipt.validate().ok()?;
        Some(receipt)
    }

    /// Compute the aggregate output SHA from a list of artifact receipts.
    fn compute_output_sha(artifacts: &[ArtifactReceipt]) -> (String, u64) {
        if artifacts.is_empty() {
            return (String::new(), 0);
        }
        let mut hasher = Sha256::new();
        let mut total_bytes = 0u64;
        for ar in artifacts {
            hasher.update(ar.sha256.as_bytes());
            total_bytes += ar.bytes;
        }
        (hex::encode(hasher.finalize()), total_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitforge_sandbox::StepResult;

    #[test]
    fn test_acquire_timeout_scales_with_host_load() {
        // No readable load (non-Linux, odd sandbox): plain default.
        assert_eq!(acquire_timeout_secs(60, None, 8), 60);

        // Idle and lightly loaded: the historical 60-second ceiling.
        assert_eq!(acquire_timeout_secs(60, Some(0.5), 8), 60);
        assert_eq!(acquire_timeout_secs(60, Some(8.0), 8), 60);

        // Saturated daemon (the load-66 incident shape): linear growth,
        // capped at 3× default.
        assert_eq!(acquire_timeout_secs(60, Some(16.0), 8), 120);
        assert_eq!(acquire_timeout_secs(60, Some(66.0), 8), 180);
        assert_eq!(acquire_timeout_secs(60, Some(500.0), 8), 180);

        // Degenerate inputs degrade to the default, never panic.
        assert_eq!(acquire_timeout_secs(60, Some(4.0), 0), 180);
        assert_eq!(acquire_timeout_secs(60, Some(f64::NAN), 8), 60);
    }

    #[test]
    fn test_sandbox_acquire_timeout_default_and_env_override() {
        // Unset: 60s or the load-scaled value above it (the host may be
        // busy), never below the historical default.
        std::env::remove_var("GITFORGE_SANDBOX_ACQUIRE_SECS");
        assert!(sandbox_acquire_timeout() >= Duration::from_secs(60));

        // Operators on slow storage can raise it.
        std::env::set_var("GITFORGE_SANDBOX_ACQUIRE_SECS", "300");
        assert_eq!(sandbox_acquire_timeout(), Duration::from_secs(300));

        // Garbage and non-positive values ignore the pin (60s floor, load
        // scaling may still raise it on a busy host).
        std::env::set_var("GITFORGE_SANDBOX_ACQUIRE_SECS", "not-a-number");
        assert!(sandbox_acquire_timeout() >= Duration::from_secs(60));
        std::env::set_var("GITFORGE_SANDBOX_ACQUIRE_SECS", "0");
        assert!(sandbox_acquire_timeout() >= Duration::from_secs(60));
        std::env::remove_var("GITFORGE_SANDBOX_ACQUIRE_SECS");
    }

    #[test]
    fn test_sandbox_limits_default_and_env_override() {
        // Default: the historical 4GiB ceiling.
        std::env::remove_var("GITFORGE_SANDBOX_MEMORY_MB");
        std::env::remove_var("GITFORGE_SANDBOX_CPU_CORES");
        assert_eq!(sandbox_limits().cpu_cores, 1);

        std::env::set_var("GITFORGE_SANDBOX_CPU_CORES", "2");
        assert_eq!(sandbox_limits().cpu_cores, 2);
        std::env::set_var("GITFORGE_SANDBOX_CPU_CORES", "0");
        assert_eq!(sandbox_limits().cpu_cores, 1);
        std::env::remove_var("GITFORGE_SANDBOX_CPU_CORES");
        assert_eq!(sandbox_limits().memory_mb, 4096);

        // CI-capable hosts can raise it for the native-crypto link step.
        std::env::set_var("GITFORGE_SANDBOX_MEMORY_MB", "6144");
        assert_eq!(sandbox_limits().memory_mb, 6144);

        // Garbage and sub-floor values fall back to the default.
        std::env::set_var("GITFORGE_SANDBOX_MEMORY_MB", "not-a-number");
        assert_eq!(sandbox_limits().memory_mb, 4096);
        std::env::set_var("GITFORGE_SANDBOX_MEMORY_MB", "64");
        assert_eq!(sandbox_limits().memory_mb, 4096);
        std::env::remove_var("GITFORGE_SANDBOX_MEMORY_MB");
    }

    #[test]
    fn test_executable_job_builder() {
        let job_id = JobId::new();
        let pipeline_run_id = PipelineRunId::new();
        let job = ExecutableJob::new(job_id, pipeline_run_id, "rust:latest".to_string())
            .with_steps(vec![
                JobStep::new("build", "cargo build"),
                JobStep::new("test", "cargo test"),
            ])
            .with_env(
                [("RUST_BACKTRACE".to_string(), "1".to_string())]
                    .into_iter()
                    .collect(),
            )
            .with_timeout(600);

        assert_eq!(job.image, "rust:latest");
        assert_eq!(job.timeout_secs, 600);
        assert_eq!(job.steps.len(), 2);
        assert_eq!(job.env.get("RUST_BACKTRACE"), Some(&"1".to_string()));
    }

    #[test]
    fn test_executable_job_defaults() {
        let job_id = JobId::new();
        let pipeline_run_id = PipelineRunId::new();
        let job = ExecutableJob::new(job_id, pipeline_run_id, "alpine:latest".to_string());

        assert!(job.repository_id.is_none());
        assert!(job.base_sha.is_none());
        assert!(job.working_dir.is_none());
        assert_eq!(job.timeout_secs, 300);
        assert!(job.steps.is_empty());
        assert!(job.env.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_real_docker_job_timeout_reaps_sandbox() {
        let identity = PoolIdentity::new("test@localhost", "test-generation");
        let executor = JobExecutor::new(identity)
            .await
            .expect("Docker must be available");
        let job_id = JobId::new();
        // The job deadline covers sandbox acquisition as well as the step,
        // so a deadline that is also the acquisition budget turns this test
        // into a race: on a slow host the acquisition consumes the whole
        // budget and the job fails in acquisition ("failed to create
        // sandbox: acquisition timed out"), never in the step this test is
        // about (observed 2026-12-10 in the coverage lane, which runs the
        // ignored tests). The deadline is therefore comfortably longer than
        // any acquisition, and the step sleeps past it.
        let job = ExecutableJob::new(job_id, PipelineRunId::new(), "alpine:latest".to_string())
            .with_steps(vec![JobStep::new("hang", "sleep 120")])
            .with_timeout(30);

        let result = executor.execute(job).await;

        assert!(!result.success);
        assert_eq!(result.exit_code, -1);
        assert!(
            result.timed_out,
            "the step must be killed by the job deadline, not fail in acquisition: {:?}",
            result.error
        );
        assert!(result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("timed out")));
        assert_eq!(executor.active_job_count().await, 0);
        assert!(executor
            .pool
            .sandbox
            .remove_job_containers(job_id)
            .await
            .is_ok());
    }

    #[test]
    fn test_job_step_new() {
        let step = JobStep::new("lint", "cargo clippy");

        assert_eq!(step.name, "lint");
        assert_eq!(step.run, "cargo clippy");
        assert!(step.env.is_none());
        assert!(step.working_directory.is_none());
    }

    #[test]
    fn test_job_result_status() {
        let started = chrono::Utc::now();
        let completed = started + chrono::Duration::seconds(30);

        // Test success status
        let success_result = JobResult {
            job_id: JobId::new(),
            success: true,
            exit_code: 0,
            step_results: vec![StepResult {
                exit_code: 0,
                stdout: "OK".to_string(),
                stderr: String::new(),
            }],
            artifacts: vec![],
            logs: None,
            started_at: started,
            completed_at: completed,
            error: None,
            workspace_path: None,
            infrastructure_failure: false,
            timed_out: false,
        };
        assert_eq!(success_result.status(), ReceiptStatus::Succeeded);

        // Test failure status
        let failure_result = JobResult {
            job_id: JobId::new(),
            success: false,
            exit_code: 1,
            step_results: vec![],
            artifacts: vec![],
            logs: None,
            started_at: started,
            completed_at: completed,
            error: Some("build failed".to_string()),
            workspace_path: None,
            infrastructure_failure: false,
            timed_out: false,
        };
        assert_eq!(failure_result.status(), ReceiptStatus::Failed);

        // Test timeout status: grading is driven by the explicit flag, not
        // by substring-matching the error text.
        let timeout_result = JobResult {
            job_id: JobId::new(),
            success: false,
            exit_code: -1,
            step_results: vec![],
            artifacts: vec![],
            logs: None,
            started_at: started,
            completed_at: completed,
            error: Some("operation timeout exceeded".to_string()),
            workspace_path: None,
            infrastructure_failure: false,
            timed_out: true,
        };
        assert_eq!(timeout_result.status(), ReceiptStatus::TimedOut);

        // An error message that merely mentions a timeout must not grade
        // the job as timed out — the flag is the only authority.
        let mentions_timeout_result = JobResult {
            job_id: JobId::new(),
            success: false,
            exit_code: -1,
            step_results: vec![],
            artifacts: vec![],
            logs: None,
            started_at: started,
            completed_at: completed,
            error: Some("operation timeout exceeded".to_string()),
            workspace_path: None,
            infrastructure_failure: false,
            timed_out: false,
        };
        assert_eq!(mentions_timeout_result.status(), ReceiptStatus::Failed);

        // Test infrastructure status (R6.3): the backend, not the commit,
        // failed the job.
        let infra_result = JobResult {
            job_id: JobId::new(),
            success: false,
            exit_code: -1,
            step_results: vec![],
            artifacts: vec![],
            logs: None,
            started_at: started,
            completed_at: completed,
            error: Some(
                "container backend preflight failed: preflight exec error: \
                 daemon unavailable; backend probe: ping failed"
                    .to_string(),
            ),
            workspace_path: None,
            infrastructure_failure: true,
            timed_out: false,
        };
        assert_eq!(infra_result.status(), ReceiptStatus::InfrastructureFailure);
    }

    #[test]
    fn test_step_failed_by_infrastructure_recognizes_oci_markers() {
        // F45's exact host-side signature.
        assert!(step_failed_by_infrastructure(
            "OCI runtime exec failed: write /tmp/runc-process…: \
             no space left on device: unknown"
        ));
        assert!(step_failed_by_infrastructure(
            "runc create failed: unable to apply cgroup configuration"
        ));
        // Case-insensitive: the daemon's casing is not contractual.
        assert!(step_failed_by_infrastructure(
            "oci runtime exec failed: something broke"
        ));
        // Compiler and tool failures must stay code failures.
        assert!(!step_failed_by_infrastructure(
            "error[E0425]: cannot find function `run` in this scope"
        ));
        assert!(!step_failed_by_infrastructure("npm ERR! Test failed"));
        assert!(!step_failed_by_infrastructure(""));
    }

    #[test]
    fn test_first_line_prefers_non_empty_diagnostics() {
        assert_eq!(first_line("\n  boom: disk full\nmore"), "boom: disk full");
        assert_eq!(first_line(""), "<no diagnostic output>");
    }

    #[test]
    fn test_compute_output_sha_empty() {
        let (sha, bytes) = JobResult::compute_output_sha(&[]);
        assert!(sha.is_empty());
        assert_eq!(bytes, 0);
    }

    #[test]
    fn test_compute_output_sha_single_artifact() {
        let artifacts = vec![ArtifactReceipt {
            name: "binary".to_string(),
            uri: "gitforge://artifact/123".to_string(),
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
            bytes: 1024,
            media_type: Some("application/octet-stream".to_string()),
        }];

        let (sha, bytes) = JobResult::compute_output_sha(&artifacts);
        assert!(!sha.is_empty());
        assert_eq!(bytes, 1024);
    }

    #[test]
    fn test_compute_output_sha_multiple_artifacts() {
        let artifacts = vec![
            ArtifactReceipt {
                name: "a.out".to_string(),
                uri: "gitforge://artifact/1".to_string(),
                sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                    .to_string(),
                bytes: 100,
                media_type: None,
            },
            ArtifactReceipt {
                name: "b.out".to_string(),
                uri: "gitforge://artifact/2".to_string(),
                sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                    .to_string(),
                bytes: 200,
                media_type: None,
            },
        ];

        let (sha, bytes) = JobResult::compute_output_sha(&artifacts);
        assert!(!sha.is_empty());
        assert_eq!(bytes, 300); // 100 + 200
    }

    // --- toolchain preflight (F25) --------------------------------------

    fn step(name: &str, run: &str) -> JobStep {
        JobStep::new(name, run)
    }

    #[test]
    fn test_preflight_flags_runtime_toolchain_fetch() {
        // The exact F25 failure: rustup downloading a toolchain mid-run
        // against a no-egress sandbox.
        let job = ExecutableJob::new(
            JobId::new(),
            PipelineRunId::new(),
            "dsc-ci-rust:5".to_string(),
        )
        .with_steps(vec![step(
            "build",
            "rustup toolchain install 1.95 && cargo build --locked",
        )]);
        let violation = runtime_toolchain_fetch(&job.steps);
        assert!(violation.is_some(), "toolchain install must be refused");
        assert!(violation.unwrap().contains("build"));

        for run in [
            "rustup update && cargo build",
            "rustup self update",
            "rustup target add wasm32-unknown-unknown",
            "rustup toolchain update stable",
        ] {
            let steps = vec![step("sneaky", run)];
            assert!(
                runtime_toolchain_fetch(&steps).is_some(),
                "must refuse: {run}"
            );
        }
    }

    #[test]
    fn test_preflight_allows_offline_contract_steps() {
        // Normal pipeline steps, and rustup operations that resolve without
        // the network (component already baked into the image).
        let steps = vec![
            step("fmt", "cargo fmt --all -- --check"),
            step(
                "lint",
                "cargo clippy --workspace --all-targets -- -D warnings",
            ),
            step("build", "cargo build --locked --offline"),
            step("components", "rustup component add clippy rustfmt"),
            step(
                "comment",
                "# rustup toolchain install is forbidden\ncargo test",
            ),
        ];
        assert!(
            runtime_toolchain_fetch(&steps).is_none(),
            "offline-contract steps must pass preflight"
        );
    }
}
