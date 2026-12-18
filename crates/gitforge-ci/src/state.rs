//! Job state machine

use gitforge_common::{JobId, JobStatus, Result, RunnerId};

/// Job state machine for managing job lifecycle
#[derive(Debug, Clone)]
pub struct JobStateMachine {
    job_id: JobId,
    status: JobStatus,
    runner_id: Option<RunnerId>,
    exit_code: Option<i32>,
    error_message: Option<String>,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl JobStateMachine {
    /// Create a new state machine for a job
    pub fn new(job_id: JobId) -> Self {
        Self {
            job_id,
            status: JobStatus::Pending,
            runner_id: None,
            exit_code: None,
            error_message: None,
            started_at: None,
        }
    }

    /// Get current status
    pub fn status(&self) -> JobStatus {
        self.status
    }

    /// When the job entered the running state, if it has.
    /// The orchestrator's timeout backstop reads this to fence jobs whose
    /// runner never reported a completion.
    pub fn started_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.started_at
    }

    /// Get runner ID if assigned
    pub fn runner_id(&self) -> Option<RunnerId> {
        self.runner_id
    }

    /// Get exit code if finished
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    /// Get error message if failed
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// Transition to queued state
    pub fn queue(&mut self) -> Result<()> {
        self.ensure_valid_transition(JobStatus::Queued)?;
        self.status = JobStatus::Queued;
        tracing::debug!("job {} queued", self.job_id);
        Ok(())
    }

    /// Adopt a durable status observed in the database instead of earning it
    /// through local transitions.
    ///
    /// Engine rebuild after a control-plane restart grafts the job rows that
    /// survived the old process onto a fresh state machine; those rows may
    /// carry any status, including ones no single transition from `Pending`
    /// can reach. The durable row is authoritative, so the status is set
    /// directly. `started_at` is restored for running jobs so the timeout
    /// backstop sees the original start rather than treating the job as
    /// never-started.
    pub fn restore(
        &mut self,
        status: JobStatus,
        started_at: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        self.status = status;
        self.started_at = started_at;
        tracing::debug!("job {} restored at status {:?}", self.job_id, self.status);
    }

    /// Transition to assigned state
    pub fn assign(&mut self, runner_id: RunnerId) -> Result<()> {
        // Re-asserting an assignment is idempotent: the scheduler emits
        // `JobAssigned` when it dispatches a job, and the completion
        // consumer replays the same transition when the runner reports
        // back. The replay must not read as an invalid transition.
        //
        // The same holds for a mirror already at `Running`. An engine
        // rebuilt after a control-plane restart is adopted at the durable
        // status, so a job that was running when the process died comes
        // back at `Running`; the completion consumer then replays this
        // transition on its way to applying the runner's outcome. Walking
        // the job backwards to `Assigned` would discard the fact that it
        // was running, so only the runner binding is refreshed.
        if self.status == JobStatus::Assigned || self.status == JobStatus::Running {
            if self.runner_id.is_some_and(|current| current != runner_id) {
                return Err(gitforge_common::Error::invalid_input(
                    "job is already assigned to another runner",
                ));
            }
            self.runner_id = Some(runner_id);
            return Ok(());
        }
        self.ensure_valid_transition(JobStatus::Assigned)?;
        self.status = JobStatus::Assigned;
        self.runner_id = Some(runner_id);
        tracing::debug!("job {} assigned to runner {}", self.job_id, runner_id);
        Ok(())
    }

    /// Transition to running state
    pub fn start(&mut self) -> Result<()> {
        // Starting a job that is already running is idempotent, and the
        // original start time is kept. An engine rebuilt after a
        // control-plane restart is adopted at the durable status, so a job
        // that was running when the process died comes back at `Running`
        // with the durable start time already attached. Re-stamping it with
        // the current time would move the job's deadline and misreport how
        // long it has been running.
        if self.status == JobStatus::Running {
            return Ok(());
        }
        self.ensure_valid_transition(JobStatus::Running)?;
        self.status = JobStatus::Running;
        self.started_at = Some(chrono::Utc::now());
        tracing::debug!("job {} started", self.job_id);
        Ok(())
    }

    /// Transition to succeeded state
    pub fn succeed(&mut self, exit_code: i32) -> Result<()> {
        self.ensure_valid_transition(JobStatus::Succeeded)?;
        self.status = JobStatus::Succeeded;
        self.exit_code = Some(exit_code);
        tracing::info!("job {} succeeded with exit code {}", self.job_id, exit_code);
        Ok(())
    }

    /// Transition to failed state
    pub fn fail(&mut self, exit_code: i32, error: String) -> Result<()> {
        self.ensure_valid_transition(JobStatus::Failed)?;
        tracing::error!(
            "job {} failed with exit code {}: {}",
            self.job_id,
            exit_code,
            error
        );
        self.status = JobStatus::Failed;
        self.exit_code = Some(exit_code);
        self.error_message = Some(error);
        Ok(())
    }

    /// Transition to cancelled state
    pub fn cancel(&mut self) -> Result<()> {
        self.ensure_valid_transition(JobStatus::Cancelled)?;
        self.status = JobStatus::Cancelled;
        tracing::warn!("job {} cancelled", self.job_id);
        Ok(())
    }

    /// Transition to timed out state
    pub fn timeout(&mut self) -> Result<()> {
        self.ensure_valid_transition(JobStatus::TimedOut)?;
        self.status = JobStatus::TimedOut;
        tracing::error!("job {} timed out", self.job_id);
        Ok(())
    }

    /// Transition to skipped state (condition evaluated to false).
    /// Terminal — counted as succeeded for dependency purposes so downstream
    /// jobs run normally.
    pub fn skip(&mut self) -> Result<()> {
        self.ensure_valid_transition(JobStatus::Skipped)?;
        self.status = JobStatus::Skipped;
        tracing::info!("job {} skipped", self.job_id);
        Ok(())
    }
    /// Transition to infrastructure failure state — the container
    /// backend failed, not the commit (R6.3).
    pub fn fail_infrastructure(&mut self, exit_code: i32) -> Result<()> {
        self.ensure_valid_transition(JobStatus::InfrastructureFailure)?;
        tracing::error!(
            "job {} infrastructure failure (exit {}): {}",
            self.job_id,
            exit_code,
            "container backend failed, not the commit"
        );
        self.status = JobStatus::InfrastructureFailure;
        self.exit_code = Some(exit_code);
        Ok(())
    }

    /// Check if the job is in a terminal state
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    /// Get a summary of the job state
    pub fn summary(&self) -> JobStateSummary {
        JobStateSummary {
            job_id: self.job_id,
            status: self.status,
            runner_id: self.runner_id,
            exit_code: self.exit_code,
            error_message: self.error_message.clone(),
            started_at: self.started_at,
        }
    }

    fn ensure_valid_transition(&self, target: JobStatus) -> Result<()> {
        let valid = match (&self.status, target) {
            // From pending
            (JobStatus::Pending, JobStatus::Queued) => true,
            (JobStatus::Pending, JobStatus::Cancelled) => true,
            (JobStatus::Pending, JobStatus::Skipped) => true,

            // From queued
            (JobStatus::Queued, JobStatus::Assigned) => true,
            (JobStatus::Queued, JobStatus::Cancelled) => true,
            (JobStatus::Queued, JobStatus::Failed) => true,
            (JobStatus::Queued, JobStatus::Skipped) => true,
            // The timeout watchdog times jobs out from the durable rows, which
            // may be ahead of this engine's mirror: a job dispatched to a
            // runner that hung before reporting assignment/progress still sits
            // at Queued here while the database records it Running. The
            // durable deadline is authoritative, so allow the reaping.
            (JobStatus::Assigned, JobStatus::InfrastructureFailure) => true,
            (JobStatus::Queued, JobStatus::TimedOut) => true,

            // From assigned
            (JobStatus::Assigned, JobStatus::Running) => true,
            // A job that fails while it is assigned to a runner never
            // reaches `Running` in this mirror: the runner reports the
            // failure, and the mirror is still at `Assigned` (the
            // assignment is asserted when the job is dispatched).
            (JobStatus::Assigned, JobStatus::Failed) => true,
            (JobStatus::Assigned, JobStatus::Cancelled) => true,
            // Same watchdog rationale as the Queued case above.
            (JobStatus::Assigned, JobStatus::TimedOut) => true,

            // From running
            (JobStatus::Running, JobStatus::Succeeded) => true,
            (JobStatus::Running, JobStatus::InfrastructureFailure) => true,
            (JobStatus::Running, JobStatus::Failed) => true,
            (JobStatus::Running, JobStatus::TimedOut) => true,
            (JobStatus::Running, JobStatus::Cancelled) => true,

            // Terminal states
            _ => false,
        };

        if !valid {
            return Err(gitforge_common::Error::invalid_input(format!(
                "invalid state transition from {:?} to {:?}",
                self.status, target
            )));
        }

        Ok(())
    }
}

/// Summary of job state
#[derive(Debug, Clone)]
pub struct JobStateSummary {
    pub job_id: JobId,
    pub status: JobStatus,
    pub runner_id: Option<RunnerId>,
    pub exit_code: Option<i32>,
    pub error_message: Option<String>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_job_state_transitions() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        assert_eq!(state.status(), JobStatus::Pending);

        state.queue().unwrap();
        assert_eq!(state.status(), JobStatus::Queued);

        state.assign(RunnerId::new()).unwrap();
        assert_eq!(state.status(), JobStatus::Assigned);

        state.start().unwrap();
        assert_eq!(state.status(), JobStatus::Running);

        state.succeed(0).unwrap();
        assert_eq!(state.status(), JobStatus::Succeeded);
        assert_eq!(state.exit_code(), Some(0));
    }

    #[test]
    fn test_invalid_transition() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        // Can't go from pending to running directly
        assert!(state.start().is_err());
    }

    #[test]
    fn test_fail_transition() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        state.fail(1, "build error".to_string()).unwrap();

        assert_eq!(state.status(), JobStatus::Failed);
        assert_eq!(state.exit_code(), Some(1));
        assert_eq!(state.error_message(), Some("build error"));
    }

    #[test]
    fn test_cancel_from_pending() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.cancel().unwrap();
        assert_eq!(state.status(), JobStatus::Cancelled);
    }

    #[test]
    fn test_cancel_from_queued() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.cancel().unwrap();
        assert_eq!(state.status(), JobStatus::Cancelled);
    }

    #[test]
    fn test_cancel_from_assigned() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.cancel().unwrap();
        assert_eq!(state.status(), JobStatus::Cancelled);
    }

    // The timeout watchdog times jobs out from the durable rows. A dispatched
    // job that hung before reporting progress sits at Queued/Assigned in the
    // engine mirror while the database says Running, so the reaping transition
    // must be valid from both pre-running states.
    #[test]
    fn test_timeout_from_queued() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.timeout().unwrap();
        assert_eq!(state.status(), JobStatus::TimedOut);
    }

    #[test]
    fn test_timeout_from_assigned() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.timeout().unwrap();
        assert_eq!(state.status(), JobStatus::TimedOut);
    }

    #[test]
    fn test_timeout_from_running() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        state.timeout().unwrap();
        assert_eq!(state.status(), JobStatus::TimedOut);
    }

    #[test]
    fn test_cancel_from_running() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        state.cancel().unwrap();
        assert_eq!(state.status(), JobStatus::Cancelled);
    }

    #[test]
    fn test_timeout_transition() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        state.timeout().unwrap();

        assert_eq!(state.status(), JobStatus::TimedOut);
    }

    #[test]
    fn test_runner_id_accessor() {
        let job_id = JobId::new();
        let runner_id = RunnerId::new();
        let mut state = JobStateMachine::new(job_id);

        assert!(state.runner_id().is_none());

        state.queue().unwrap();
        state.assign(runner_id).unwrap();

        assert_eq!(state.runner_id(), Some(runner_id));
    }

    #[test]
    fn test_is_terminal() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        assert!(!state.is_terminal());

        state.queue().unwrap();
        assert!(!state.is_terminal());

        state.assign(RunnerId::new()).unwrap();
        assert!(!state.is_terminal());

        state.start().unwrap();
        assert!(!state.is_terminal());

        state.succeed(0).unwrap();
        assert!(state.is_terminal());
    }

    #[test]
    fn test_summary() {
        let job_id = JobId::new();
        let runner_id = RunnerId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.assign(runner_id).unwrap();
        state.start().unwrap();
        state.succeed(0).unwrap();

        let summary = state.summary();
        assert_eq!(summary.job_id, job_id);
        assert_eq!(summary.status, JobStatus::Succeeded);
        assert_eq!(summary.runner_id, Some(runner_id));
        assert_eq!(summary.exit_code, Some(0));
        assert!(summary.error_message.is_none());
    }

    #[test]
    fn test_summary_with_error() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        state.fail(1, "test error".to_string()).unwrap();

        let summary = state.summary();
        assert_eq!(summary.error_message, Some("test error".to_string()));
    }

    #[test]
    fn test_pending_to_cancelled() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);
        // Direct cancel from pending
        state.cancel().unwrap();
        assert_eq!(state.status(), JobStatus::Cancelled);
    }

    #[test]
    fn test_cannot_assign_from_pending() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);
        // Can't assign directly from pending - must queue first
        assert!(state.assign(RunnerId::new()).is_err());
    }

    #[test]
    fn test_cannot_fail_from_pending() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);
        // Can't fail directly from pending - must go through queue/assigned/running
        assert!(state.fail(1, "error".to_string()).is_err());
    }

    #[test]
    fn test_cannot_succeed_from_pending() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);
        // Can't succeed directly from pending
        assert!(state.succeed(0).is_err());
    }

    #[test]
    fn test_started_at_tracks_running_transition() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);
        assert!(state.started_at().is_none());

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();

        let started = state.started_at().expect("running job has started_at");
        let age = chrono::Utc::now() - started;
        assert!(age >= chrono::Duration::zero());
        assert!(age < chrono::Duration::seconds(5));

        // Terminal transitions leave the original start time alone: the
        // timeout backstop compares it against the definition deadline.
        state.fail(1, "late failure".to_string()).unwrap();
        assert_eq!(state.started_at(), Some(started));
    }

    #[test]
    fn test_summary_carries_started_at() {
        let job_id = JobId::new();
        let mut state = JobStateMachine::new(job_id);
        assert!(state.summary().started_at.is_none());

        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();

        let summary = state.summary();
        assert_eq!(summary.started_at, state.started_at());
    }

    // Restart recovery grafts durable rows onto a fresh machine: the durable
    // status may be one no live transition from `Pending` can reach, and the
    // original start time must survive so the timeout backstop measures the
    // job's real runtime rather than treating it as never-started.
    #[test]
    fn test_restore_adopts_durable_status_and_started_at() {
        let started = chrono::Utc::now() - chrono::Duration::seconds(30);

        let mut state = JobStateMachine::new(JobId::new());
        state.restore(JobStatus::Queued, Some(started));
        assert_eq!(state.status(), JobStatus::Queued);
        assert_eq!(state.started_at(), Some(started));
        assert!(!state.is_terminal());
        assert_eq!(state.summary().status, JobStatus::Queued);

        // A restored machine keeps transitioning normally afterwards.
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        assert_eq!(state.status(), JobStatus::Running);

        // Terminal rows restore as terminal.
        let mut done = JobStateMachine::new(JobId::new());
        done.restore(JobStatus::Succeeded, Some(started));
        assert!(done.is_terminal());
    }
    #[test]
    fn test_infrastructure_failure_from_running() {
        let mut state = JobStateMachine::new(JobId::new());
        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        state.fail_infrastructure(137).unwrap();
        assert!(state.is_terminal());
        assert_eq!(state.status(), JobStatus::InfrastructureFailure);
        assert_eq!(state.exit_code(), Some(137));
    }

    #[test]
    fn test_infrastructure_failure_from_assigned() {
        let mut state = JobStateMachine::new(JobId::new());
        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.fail_infrastructure(137).unwrap();
        assert!(state.is_terminal());
        assert_eq!(state.status(), JobStatus::InfrastructureFailure);
    }

    #[test]
    fn test_infrastructure_failure_cannot_return_from_terminal() {
        let mut state = JobStateMachine::new(JobId::new());
        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        state.fail_infrastructure(137).unwrap();
        // Terminal states cannot transition further
        assert!(state.fail(1, "nope".to_string()).is_err());
        assert!(state.succeed(0).is_err());
    }

    // `skip_if` conditions that evaluate to false end the job as Skipped:
    // terminal, reachable from Pending and Queued, and never from a job
    // that already started running.
    #[test]
    fn test_skip_from_pending_is_terminal() {
        let mut state = JobStateMachine::new(JobId::new());
        state.skip().unwrap();
        assert_eq!(state.status(), JobStatus::Skipped);
        assert!(state.is_terminal());
    }

    #[test]
    fn test_skip_from_queued_is_terminal() {
        let mut state = JobStateMachine::new(JobId::new());
        state.queue().unwrap();
        state.skip().unwrap();
        assert_eq!(state.status(), JobStatus::Skipped);
        assert!(state.is_terminal());
    }

    #[test]
    fn test_skip_is_rejected_once_running() {
        let mut state = JobStateMachine::new(JobId::new());
        state.queue().unwrap();
        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        assert!(state.skip().is_err());
        assert_eq!(state.status(), JobStatus::Running);
    }

    // A mirror restored at `Running` is the shape a control-plane restart
    // leaves behind: the durable row says the job was running when the
    // process died. The completion consumer replays the dispatch
    // transitions on its way to applying the runner's outcome, so the
    // replay has to be legal from `Running` and the outcome has to land.
    // Before the fix the replay failed the `Running -> Assigned`
    // transition and the runner's completion report was dropped from the
    // mirror entirely.
    #[test]
    fn test_assign_is_idempotent_on_a_restored_running_job() {
        let mut state = JobStateMachine::new(JobId::new());
        let runner_id = RunnerId::new();
        state.restore(JobStatus::Running, None);

        state.assign(runner_id).unwrap();
        assert_eq!(state.status(), JobStatus::Running);
        assert_eq!(state.runner_id(), Some(runner_id));

        // The replay happens twice: the dispatch event and the completion
        // report.
        state.assign(runner_id).unwrap();
        assert_eq!(state.status(), JobStatus::Running);
    }

    #[test]
    fn test_start_keeps_the_durable_start_of_a_restored_running_job() {
        let started = chrono::Utc::now() - chrono::Duration::seconds(45);
        let mut state = JobStateMachine::new(JobId::new());
        state.restore(JobStatus::Running, Some(started));

        state.start().unwrap();
        assert_eq!(state.status(), JobStatus::Running);
        assert_eq!(
            state.started_at(),
            Some(started),
            "the durable start time survives the replay"
        );
    }

    #[test]
    fn test_a_restored_running_job_still_reaches_its_outcome() {
        let mut state = JobStateMachine::new(JobId::new());
        state.restore(JobStatus::Running, None);

        state.assign(RunnerId::new()).unwrap();
        state.start().unwrap();
        state.succeed(0).unwrap();

        assert_eq!(state.status(), JobStatus::Succeeded);
        assert!(state.is_terminal());
    }
}
