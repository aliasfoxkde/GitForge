//! Job model

use chrono::{DateTime, Utc};
use gitforge_common::{JobId, PipelineRunId, RunnerId};
use serde::{Deserialize, Serialize};

/// Job status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobStatus {
    Pending,
    Queued,
    Assigned,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    /// The container backend — not the commit — failed the job (R6.3).
    InfrastructureFailure,
    /// The job's `skip_if` condition evaluated to false, so the job was
    /// never dispatched. Terminal, and distinct from `Succeeded`: the job
    /// did not run, and a durable row that claims otherwise would be a lie.
    Skipped,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Pending => "pending",
            JobStatus::Queued => "queued",
            JobStatus::Assigned => "assigned",
            JobStatus::Running => "running",
            JobStatus::Succeeded => "succeeded",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
            JobStatus::TimedOut => "timed_out",
            JobStatus::InfrastructureFailure => "infrastructure_failure",
            JobStatus::Skipped => "skipped",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(JobStatus::Pending),
            "queued" => Some(JobStatus::Queued),
            "assigned" => Some(JobStatus::Assigned),
            "running" => Some(JobStatus::Running),
            "succeeded" => Some(JobStatus::Succeeded),
            "failed" => Some(JobStatus::Failed),
            "cancelled" => Some(JobStatus::Cancelled),
            "timed_out" => Some(JobStatus::TimedOut),
            "infrastructure_failure" => Some(JobStatus::InfrastructureFailure),
            "skipped" => Some(JobStatus::Skipped),
            _ => None,
        }
    }

    /// Check if job is in a terminal state
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            JobStatus::Succeeded
                | JobStatus::Failed
                | JobStatus::Cancelled
                | JobStatus::TimedOut
                | JobStatus::InfrastructureFailure
                | JobStatus::Skipped
        )
    }

    /// Classify a recorded completion receipt into a terminal status.
    ///
    /// Receipts reach the durable row in more than one shape. The
    /// scheduler's runner-completion receipt carries `success` (a boolean)
    /// and an `outcome` class; the reconciler's own timeout receipt carries
    /// a `status` string. Reading only `status` graded every
    /// runner-completion receipt as `failed`, so a job that really
    /// succeeded was recorded as failed (GF-01).
    ///
    /// Precedence is strict and per-field: `status`, then `outcome`, then
    /// the `success` boolean. The first field that is present decides the
    /// verdict, and a present-but-unusable value yields `None` rather than
    /// falling through to a weaker field — bad evidence must not be
    /// laundered into a different verdict. The caller fails closed.
    pub fn from_receipt(receipt: &serde_json::Value) -> Option<Self> {
        if let Some(status) = receipt.get("status") {
            return status
                .as_str()
                .and_then(Self::from_str)
                .filter(Self::is_terminal);
        }
        if let Some(outcome) = receipt.get("outcome") {
            return outcome
                .as_str()
                .and_then(Self::from_str)
                .filter(Self::is_terminal);
        }
        match receipt.get("success").and_then(serde_json::Value::as_bool) {
            Some(true) => Some(JobStatus::Succeeded),
            Some(false) => Some(JobStatus::Failed),
            None => None,
        }
    }

    /// Map the durable status onto the engine's copy of the enum.
    ///
    /// Restart recovery grafts durable rows onto a rebuilt CI engine, whose
    /// state machines speak `gitforge_common::JobStatus`; the duplicate enum
    /// exists because the persistence layer must stay serializable while the
    /// common type drives transitions.
    pub fn to_common(&self) -> gitforge_common::JobStatus {
        match self {
            JobStatus::Pending => gitforge_common::JobStatus::Pending,
            JobStatus::Queued => gitforge_common::JobStatus::Queued,
            JobStatus::Assigned => gitforge_common::JobStatus::Assigned,
            JobStatus::Running => gitforge_common::JobStatus::Running,
            JobStatus::Succeeded => gitforge_common::JobStatus::Succeeded,
            JobStatus::Failed => gitforge_common::JobStatus::Failed,
            JobStatus::Cancelled => gitforge_common::JobStatus::Cancelled,
            JobStatus::TimedOut => gitforge_common::JobStatus::TimedOut,
            JobStatus::InfrastructureFailure => gitforge_common::JobStatus::InfrastructureFailure,
            JobStatus::Skipped => gitforge_common::JobStatus::Skipped,
        }
    }
}

/// Job entity
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    pub pipeline_run_id: PipelineRunId,
    pub name: String,
    pub status: String,
    pub runner_id: Option<RunnerId>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub retry_count: i32,
    pub created_at: DateTime<Utc>,
    /// Commands are persisted with the job so runners never need a
    /// placeholder or independently reconstructed definition.
    pub commands: Vec<String>,
    pub image: String,
    /// Explicit host-side checkout path. `working_dir` remains a compatibility
    /// mirror for older runners that use it as the bind-mount source.
    pub workspace_path: Option<String>,
    /// Container-side working directory for commands; never a host path.
    pub container_working_dir: Option<String>,
    /// Per-step container working directories, aligned with `commands`.
    pub step_working_directories: Vec<Option<String>>,
    /// Legacy host-side workspace path, retained for old runner contracts.
    pub working_dir: Option<String>,
    /// Maximum execution time in seconds. Older databases default to 300.
    pub timeout_secs: u64,
    /// JSON-encoded bounded execution receipt, when the job is terminal.
    pub result_json: Option<String>,
    /// Last per-job liveness proof from the executing runner (issue #243).
    /// `None` for jobs that never reported one — fencing falls back to the
    /// runner's heartbeat, then to `started_at`.
    pub heartbeat_at: Option<DateTime<Utc>>,
    /// Durable lease token handed to the runner. Read to re-adopt in-flight
    /// jobs after a scheduler restart; validation always goes through the
    /// lease-gated queries rather than this field.
    pub lease_token: Option<String>,
    /// Scheduling lane (#338). Defaults to `standard` for rows written
    /// before the column existed.
    pub lane: gitforge_common::Lane,
    /// Why the assigner last deferred this job (lane_limit,
    /// fast_reserved_capacity, ...). `None` once assigned; surfaced in queue
    /// status so a queued job explains its wait.
    pub deferred_reason: Option<String>,
    /// Runner capabilities this job requires (DRS-505). An empty list
    /// matches every runner.
    #[serde(default)]
    pub runs_on: Vec<String>,
}

impl Job {
    /// Create a new job
    pub fn new(pipeline_run_id: PipelineRunId, name: String) -> Self {
        Self {
            id: JobId::new(),
            pipeline_run_id,
            name,
            status: JobStatus::Pending.as_str().to_string(),
            runner_id: None,
            started_at: None,
            finished_at: None,
            retry_count: 0,
            created_at: Utc::now(),
            commands: Vec::new(),
            image: "rust:latest".to_string(),
            workspace_path: None,
            container_working_dir: None,
            step_working_directories: Vec::new(),
            working_dir: None,
            timeout_secs: 300,
            result_json: None,
            heartbeat_at: None,
            lease_token: None,
            lane: gitforge_common::Lane::default(),
            deferred_reason: None,
            runs_on: Vec::new(),
        }
    }

    /// Mark job as queued
    pub fn queue(&mut self) {
        self.status = JobStatus::Queued.as_str().to_string();
    }

    /// Assign to a runner
    pub fn assign(&mut self, runner_id: RunnerId) {
        self.status = JobStatus::Assigned.as_str().to_string();
        self.runner_id = Some(runner_id);
    }

    /// Mark as running
    pub fn start(&mut self) {
        self.status = JobStatus::Running.as_str().to_string();
        self.started_at = Some(Utc::now());
    }

    /// Mark as finished
    pub fn finish(&mut self, success: bool) {
        self.status = if success {
            JobStatus::Succeeded.as_str().to_string()
        } else {
            JobStatus::Failed.as_str().to_string()
        };
        self.finished_at = Some(Utc::now());
    }

    /// Mark as timed out
    pub fn timeout(&mut self) {
        self.status = JobStatus::TimedOut.as_str().to_string();
        self.finished_at = Some(Utc::now());
    }

    /// Increment retry count
    pub fn retry(&mut self) {
        self.retry_count += 1;
        self.status = JobStatus::Queued.as_str().to_string();
        self.started_at = None;
        self.finished_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_job_status_as_str() {
        assert_eq!(JobStatus::Pending.as_str(), "pending");
        assert_eq!(JobStatus::Queued.as_str(), "queued");
        assert_eq!(JobStatus::Assigned.as_str(), "assigned");
        assert_eq!(JobStatus::Running.as_str(), "running");
        assert_eq!(JobStatus::Succeeded.as_str(), "succeeded");
        assert_eq!(JobStatus::Failed.as_str(), "failed");
        assert_eq!(JobStatus::Cancelled.as_str(), "cancelled");
        assert_eq!(JobStatus::TimedOut.as_str(), "timed_out");
    }

    #[test]
    fn test_job_status_from_str() {
        assert_eq!(JobStatus::from_str("pending"), Some(JobStatus::Pending));
        assert_eq!(JobStatus::from_str("queued"), Some(JobStatus::Queued));
        assert_eq!(JobStatus::from_str("running"), Some(JobStatus::Running));
        assert_eq!(JobStatus::from_str("succeeded"), Some(JobStatus::Succeeded));
        assert_eq!(JobStatus::from_str("failed"), Some(JobStatus::Failed));
        assert_eq!(JobStatus::from_str("unknown"), None);
    }

    #[test]
    fn test_job_status_is_terminal() {
        assert!(!JobStatus::Pending.is_terminal());
        assert!(!JobStatus::Queued.is_terminal());
        assert!(!JobStatus::Running.is_terminal());
        assert!(JobStatus::Succeeded.is_terminal());
        assert!(JobStatus::Failed.is_terminal());
        assert!(JobStatus::Cancelled.is_terminal());
        assert!(JobStatus::TimedOut.is_terminal());
    }

    #[test]
    fn test_job_status_skipped_round_trips_and_is_terminal() {
        assert_eq!(JobStatus::Skipped.as_str(), "skipped");
        assert_eq!(JobStatus::from_str("skipped"), Some(JobStatus::Skipped));
        assert!(JobStatus::Skipped.is_terminal());
        assert_eq!(
            JobStatus::Skipped.to_common(),
            gitforge_common::JobStatus::Skipped
        );
    }

    #[test]
    fn test_job_creation() {
        let pipeline_run_id = PipelineRunId::new();
        let job = Job::new(pipeline_run_id, "build".to_string());
        assert_eq!(job.name, "build");
        assert_eq!(job.status, "pending");
        assert!(job.runner_id.is_none());
        assert_eq!(job.retry_count, 0);
    }

    #[test]
    fn test_job_queue() {
        let pipeline_run_id = PipelineRunId::new();
        let mut job = Job::new(pipeline_run_id, "build".to_string());
        job.queue();
        assert_eq!(job.status, "queued");
    }

    #[test]
    fn test_job_assign() {
        let pipeline_run_id = PipelineRunId::new();
        let mut job = Job::new(pipeline_run_id, "build".to_string());
        let runner_id = RunnerId::new();
        job.assign(runner_id);
        assert_eq!(job.status, "assigned");
        assert_eq!(job.runner_id, Some(runner_id));
    }

    #[test]
    fn test_job_start() {
        let pipeline_run_id = PipelineRunId::new();
        let mut job = Job::new(pipeline_run_id, "build".to_string());
        job.start();
        assert_eq!(job.status, "running");
        assert!(job.started_at.is_some());
    }

    #[test]
    fn test_job_finish_success() {
        let pipeline_run_id = PipelineRunId::new();
        let mut job = Job::new(pipeline_run_id, "build".to_string());
        job.finish(true);
        assert_eq!(job.status, "succeeded");
        assert!(job.finished_at.is_some());
    }

    #[test]
    fn test_job_finish_failure() {
        let pipeline_run_id = PipelineRunId::new();
        let mut job = Job::new(pipeline_run_id, "build".to_string());
        job.finish(false);
        assert_eq!(job.status, "failed");
        assert!(job.finished_at.is_some());
    }

    #[test]
    fn test_job_timeout() {
        let pipeline_run_id = PipelineRunId::new();
        let mut job = Job::new(pipeline_run_id, "build".to_string());
        job.timeout();
        assert_eq!(job.status, "timed_out");
        assert!(job.finished_at.is_some());
    }

    #[test]
    fn test_job_retry() {
        let pipeline_run_id = PipelineRunId::new();
        let mut job = Job::new(pipeline_run_id, "build".to_string());
        job.start();
        job.finish(false);
        job.retry();
        assert_eq!(job.retry_count, 1);
        assert_eq!(job.status, "queued");
        assert!(job.started_at.is_none());
        assert!(job.finished_at.is_none());
    }

    #[test]
    fn test_job_id_unique() {
        let pipeline_run_id = PipelineRunId::new();
        let job1 = Job::new(pipeline_run_id, "build".to_string());
        let job2 = Job::new(pipeline_run_id, "build".to_string());
        assert_ne!(job1.id, job2.id);
    }
}
