//! Job queue implementation

use gitforge_common::{JobId, PipelineRunId, RepoId};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

/// A job queued at least this long outranks lane ordering entirely — the
/// anti-starvation floor (#338). 15 minutes: longer than any fast job
/// should hold the queue, short enough that a heavy job never waits out a
/// full pipeline because fresher fast work keeps arriving.
pub const LANE_AGING_MILLIS: i64 = 15 * 60 * 1000;

/// Job priority
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Priority {
    #[default]
    Normal = 1,
    High = 2,
    Low = 0,
}

impl Ord for Priority {
    fn cmp(&self, other: &Self) -> Ordering {
        (*self as i32).cmp(&(*other as i32))
    }
}

impl PartialOrd for Priority {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Queued job entry
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedJob {
    pub job_id: JobId,
    pub pipeline_run_id: PipelineRunId,
    pub repo_id: RepoId,
    pub priority: Priority,
    pub queued_at: i64,
    /// Scheduling lane (#338). Scheduling policy input only — the fair
    /// ordering and admission walk consult it; default keeps pre-lane
    /// callers on Standard.
    pub lane: gitforge_common::Lane,
}

impl QueuedJob {
    pub fn new(job_id: JobId, pipeline_run_id: PipelineRunId, repo_id: RepoId) -> Self {
        Self {
            job_id,
            pipeline_run_id,
            repo_id,
            priority: Priority::default(),
            queued_at: chrono::Utc::now().timestamp_millis(),
            lane: gitforge_common::Lane::default(),
        }
    }

    pub fn with_priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_lane(mut self, lane: gitforge_common::Lane) -> Self {
        self.lane = lane;
        self
    }
}

/// Compare two queued jobs by how long they have waited.
///
/// A job past the age horizon outranks one that has not: the anti-starvation
/// guarantee for a heavy or background lane behind a continuous fast-lane
/// backlog (#338). Two aged jobs are equal here — FIFO decides between them
/// — and two fresh jobs are equal too.
fn aging_cmp(left: &QueuedJob, right: &QueuedJob) -> Ordering {
    let now = chrono::Utc::now().timestamp_millis();
    let left_aged = now - left.queued_at >= LANE_AGING_MILLIS;
    let right_aged = now - right.queued_at >= LANE_AGING_MILLIS;
    match (left_aged, right_aged) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => Ordering::Equal,
    }
}

/// FIFO ordering for same-priority jobs (older first)
impl PartialOrd for QueuedJob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedJob {
    fn cmp(&self, other: &Self) -> Ordering {
        // Higher priority first (BinaryHeap extracts max, so larger priority first)
        let priority_cmp = self.priority.cmp(&other.priority);
        if priority_cmp != Ordering::Equal {
            return priority_cmp;
        }

        // Older first (FIFO within same priority) - reverse so older is "larger" for heap
        other.queued_at.cmp(&self.queued_at)
    }
}

/// Job queue with priority support
#[derive(Debug)]
pub struct JobQueue {
    heap: BinaryHeap<QueuedJob>,
    by_id: HashMap<JobId, QueuedJob>,
    insertion_order: HashMap<JobId, u64>,
    next_insertion_order: u64,
}

impl Default for JobQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl JobQueue {
    /// Create a new job queue
    pub fn new() -> Self {
        Self {
            heap: BinaryHeap::new(),
            by_id: HashMap::new(),
            insertion_order: HashMap::new(),
            next_insertion_order: 0,
        }
    }

    /// Enqueue a job
    pub fn enqueue(&mut self, job: QueuedJob) {
        let job_id = job.job_id;
        self.next_insertion_order = self.next_insertion_order.saturating_add(1);
        self.insertion_order
            .insert(job_id, self.next_insertion_order);
        self.by_id.insert(job_id, job.clone());
        self.heap.push(job);
    }

    /// Dequeue the highest priority active job.
    ///
    /// `remove` uses lazy deletion because `BinaryHeap` has no keyed remove;
    /// stale heap entries must therefore be skipped here as well as by
    /// `peek`, otherwise a canceled job can be returned to the scheduler.
    pub fn dequeue(&mut self) -> Option<QueuedJob> {
        while let Some(job) = self.heap.pop() {
            if self.by_id.remove(&job.job_id).is_some() {
                self.insertion_order.remove(&job.job_id);
                return Some(job);
            }
        }
        None
    }

    /// Peek at the next active job without removing it.
    pub fn peek(&mut self) -> Option<&QueuedJob> {
        while let Some(job) = self.heap.peek() {
            if self.by_id.contains_key(&job.job_id) {
                return self.heap.peek();
            }
            self.heap.pop();
        }
        None
    }

    /// Peek at the next active job using bounded repository fairness.
    ///
    /// Priority remains the first ordering key. Within one priority, the
    /// repository with fewer *running* jobs is preferred — the caller passes
    /// that load map because only the scheduler knows what is in flight.
    /// Counting running rather than queued jobs matters: a multi-stage
    /// pipeline legitimately shows several queued DAG rows at once, so a
    /// queue-depth metric lets one repo's visible backlog starve every other
    /// repository indefinitely, while a burst actually monopolizes a runner
    /// through the jobs it keeps running.
    ///
    /// When the running load ties, the repository the runner served least
    /// recently goes first (`last_served_by_repo`, in milliseconds since the
    /// epoch; a repository absent from the map was never served). That is the
    /// round-robin between repositories: without it, the moment the runner
    /// went idle the queue fell through to FIFO, and a repository with an
    /// aged backlog took the exclusive resource again before the repository
    /// that had not been served at all could take it — the starvation the
    /// load key alone does not close, because both repositories were running
    /// zero jobs at that instant.
    ///
    /// FIFO (then insertion order) breaks the remaining ties. Jobs in `skip`
    /// are excluded so the caller can walk past a head job its runner roster
    /// cannot currently admit.
    pub fn peek_fair(
        &self,
        skip: &HashSet<JobId>,
        load_by_repo: &HashMap<RepoId, usize>,
        last_served_by_repo: &HashMap<RepoId, i64>,
    ) -> Option<&QueuedJob> {
        self.by_id
            .values()
            .filter(|job| !skip.contains(&job.job_id))
            .max_by(|left, right| self.fair_cmp(left, right, load_by_repo, last_served_by_repo))
    }

    /// The fair-dispatch ordering shared by `peek_fair` and `fair_order`:
    /// priority first, then the repository with fewer running jobs, then the
    /// repository served least recently, then aging, then FIFO, then
    /// insertion order.
    ///
    /// Repository load outranks aging on purpose. The aging override existed
    /// for one lane's anti-starvation (#338): a heavy/background job must
    /// not sit behind a continuous fast-lane backlog. But when aging ranked
    /// ABOVE repository load, an aged backlog from one repository starved
    /// every other repository indefinitely — the aged rows kept winning the
    /// head of the queue, and each of them held the runner's exclusive
    /// resource class while it ran, so the other repository's job could not
    /// be admitted even when its repository ran nothing at all. The aging
    /// guarantee is preserved where it was aimed: within one repository
    /// (equal load, equal service) an aged job still outranks a fresh one.
    ///
    /// The service key closes the remaining hole: with equal running load,
    /// FIFO handed the freed resource to whichever repository happened to
    /// hold the older backlog, so a continuous chain kept the runner to
    /// itself. The repository served least recently goes first instead.
    fn fair_cmp(
        &self,
        left: &QueuedJob,
        right: &QueuedJob,
        load_by_repo: &HashMap<RepoId, usize>,
        last_served_by_repo: &HashMap<RepoId, i64>,
    ) -> Ordering {
        left.priority
            .cmp(&right.priority)
            .then_with(|| {
                let left_load = load_by_repo.get(&left.repo_id).copied().unwrap_or(0);
                let right_load = load_by_repo.get(&right.repo_id).copied().unwrap_or(0);
                right_load.cmp(&left_load)
            })
            .then_with(|| {
                let left_served = last_served_by_repo.get(&left.repo_id).copied().unwrap_or(0);
                let right_served = last_served_by_repo
                    .get(&right.repo_id)
                    .copied()
                    .unwrap_or(0);
                right_served.cmp(&left_served)
            })
            .then_with(|| aging_cmp(left, right))
            .then_with(|| right.queued_at.cmp(&left.queued_at))
            .then_with(|| {
                self.insertion_order
                    .get(&right.job_id)
                    .cmp(&self.insertion_order.get(&left.job_id))
            })
    }

    /// The full queue in fair-dispatch order, head first.
    ///
    /// This is the same arithmetic `peek_fair` selects from, exposed so
    /// `/queue/status` can answer "what is queued, since when, why next"
    /// with the queue's own ordering instead of a parallel approximation
    /// that could disagree with what actually dispatches (R6.4).
    pub fn fair_order(
        &self,
        load_by_repo: &HashMap<RepoId, usize>,
        last_served_by_repo: &HashMap<RepoId, i64>,
    ) -> Vec<QueuedJob> {
        let mut jobs: Vec<QueuedJob> = self.by_id.values().cloned().collect();
        jobs.sort_by(|left, right| {
            self.fair_cmp(left, right, load_by_repo, last_served_by_repo)
                .reverse()
        });
        jobs
    }

    /// Remove a specific job from the queue
    pub fn remove(&mut self, job_id: JobId) -> Option<QueuedJob> {
        let job = self.by_id.remove(&job_id)?;
        self.insertion_order.remove(&job_id);
        // Note: We can't efficiently remove from BinaryHeap, so we mark it as removed
        // by checking by_id when dequeueing
        Some(job)
    }

    /// Check if the queue contains a job
    pub fn contains(&self, job_id: JobId) -> bool {
        self.by_id.contains_key(&job_id)
    }

    /// Get queue length
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Check if empty
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Get all queued jobs
    pub fn all(&self) -> Vec<&QueuedJob> {
        self.by_id.values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_queue_ordering() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let job1 = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        let job2 = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id)
            .with_priority(Priority::High);
        let job3 = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id)
            .with_priority(Priority::Low);

        queue.enqueue(job1.clone());
        queue.enqueue(job2.clone());
        queue.enqueue(job3.clone());

        // High priority should come first
        let first = queue.dequeue().unwrap();
        assert_eq!(first.job_id, job2.job_id);
    }

    #[test]
    fn test_fifo_within_priority() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let job1 = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        std::thread::sleep(std::time::Duration::from_millis(1));
        let job2 = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);

        queue.enqueue(job1.clone());
        queue.enqueue(job2.clone());

        // First enqueued should come first (FIFO)
        let first = queue.dequeue().unwrap();
        assert_eq!(first.job_id, job1.job_id);
    }

    #[test]
    fn test_queue_peek() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        assert!(queue.peek().is_none());

        let job = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id)
            .with_priority(Priority::High);
        queue.enqueue(job.clone());

        let peeked = queue.peek().unwrap();
        assert_eq!(peeked.job_id, job.job_id);
    }

    #[test]
    fn test_queue_contains() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let job_id = JobId::new();
        let job = QueuedJob::new(job_id, PipelineRunId::new(), repo_id);
        queue.enqueue(job);

        assert!(queue.contains(job_id));
        assert!(!queue.contains(JobId::new()));
    }

    #[test]
    fn test_queue_remove() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let job_id = JobId::new();
        let job = QueuedJob::new(job_id, PipelineRunId::new(), repo_id);
        queue.enqueue(job.clone());

        let removed = queue.remove(job_id);
        assert!(removed.is_some());
        assert!(!queue.contains(job_id));
    }

    #[test]
    fn test_removed_job_is_not_peeked_or_dequeued() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();
        let canceled_id = JobId::new();
        let active = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        let canceled = QueuedJob::new(canceled_id, PipelineRunId::new(), repo_id)
            .with_priority(Priority::High);
        queue.enqueue(active.clone());
        queue.enqueue(canceled);

        assert!(queue.remove(canceled_id).is_some());
        assert_eq!(queue.peek().map(|job| job.job_id), Some(active.job_id));
        assert_eq!(queue.dequeue().map(|job| job.job_id), Some(active.job_id));
        assert!(queue.dequeue().is_none());
    }

    #[test]
    fn test_fair_peek_prefers_repository_with_smaller_running_load() {
        let mut queue = JobQueue::new();
        let busy_repo = RepoId::new();
        let idle_repo = RepoId::new();

        queue.enqueue(QueuedJob::new(
            JobId::new(),
            PipelineRunId::new(),
            busy_repo,
        ));
        queue.enqueue(QueuedJob::new(
            JobId::new(),
            PipelineRunId::new(),
            busy_repo,
        ));
        let waiting_job = QueuedJob::new(JobId::new(), PipelineRunId::new(), idle_repo);
        queue.enqueue(waiting_job.clone());

        // busy_repo holds more queued rows but the load the scheduler cares
        // about is what each repo keeps *running*: idle_repo runs nothing,
        // so its newer job is the fair pick.
        let load = loads(&[(busy_repo, 2), (idle_repo, 0)]);

        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &HashMap::new())
                .map(|job| job.job_id),
            Some(waiting_job.job_id)
        );
    }

    #[test]
    fn test_fair_peek_ties_on_running_load_break_by_fifo() {
        let mut queue = JobQueue::new();
        let backlog_repo = RepoId::new();
        let idle_repo = RepoId::new();

        // backlog_repo shows three queued rows (a multi-stage pipeline's
        // visible DAG) but runs nothing; idle_repo queued one NEWER job.
        // Queue depth would pick idle_repo forever and starve backlog_repo;
        // equal running load falls through to FIFO instead.
        let mut older_job = QueuedJob::new(JobId::new(), PipelineRunId::new(), backlog_repo);
        let newer_job = QueuedJob::new(JobId::new(), PipelineRunId::new(), idle_repo);
        older_job.queued_at = newer_job.queued_at - 1_000;
        queue.enqueue(older_job.clone());
        queue.enqueue(newer_job.clone());
        for _ in 0..2 {
            queue.enqueue(QueuedJob::new(
                JobId::new(),
                PipelineRunId::new(),
                backlog_repo,
            ));
        }

        let load = loads(&[(backlog_repo, 0), (idle_repo, 0)]);

        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &HashMap::new())
                .map(|job| job.job_id),
            Some(older_job.job_id)
        );
    }

    #[test]
    fn test_fair_peek_skips_excluded_jobs() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let blocked = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        queue.enqueue(blocked.clone());
        let next = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        queue.enqueue(next.clone());

        let mut skip = HashSet::new();
        skip.insert(blocked.job_id);
        let load = loads(&[(repo_id, 0)]);

        assert_eq!(
            queue
                .peek_fair(&skip, &load, &HashMap::new())
                .map(|job| job.job_id),
            Some(next.job_id)
        );
        // Every job excluded means no candidate at all — the caller stops
        // instead of looping.
        skip.insert(next.job_id);
        assert!(queue.peek_fair(&skip, &load, &HashMap::new()).is_none());
    }

    /// An aged backlog in one repository must not starve another repository
    /// that runs nothing (#cross-repo starvation).
    ///
    /// The shape that starved a pipeline for eight hours: one repository had
    /// dozens of aged rows queued, each holding the runner's exclusive
    /// resource class while it ran, while the other repository's job waited.
    /// The aged rows ranked ahead purely because they were older, so the
    /// other repository never reached the head of the queue. Repository load
    /// is the fairness signal that breaks that tie: the repository running
    /// fewer jobs goes first, whatever the ages are.
    #[test]
    fn test_fair_peek_prefers_the_less_busy_repository_over_an_aged_backlog() {
        let mut queue = JobQueue::new();
        let backlog_repo = RepoId::new();
        let waiting_repo = RepoId::new();

        // An aged job from the repository that is already running work.
        let mut aged = QueuedJob::new(JobId::new(), PipelineRunId::new(), backlog_repo);
        aged.queued_at -= LANE_AGING_MILLIS + 60_000;
        queue.enqueue(aged.clone());

        // A fresh job from the repository that runs nothing.
        let waiting = QueuedJob::new(JobId::new(), PipelineRunId::new(), waiting_repo);
        queue.enqueue(waiting.clone());

        let load = loads(&[(backlog_repo, 1), (waiting_repo, 0)]);

        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &HashMap::new())
                .map(|job| job.job_id),
            Some(waiting.job_id),
            "the repository running fewer jobs must reach the head of the queue"
        );
    }

    /// Aging still decides between two jobs of the SAME repository — the
    /// lane anti-starvation guarantee (#338) is unchanged.
    #[test]
    fn test_fair_peek_ages_within_one_repository() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let mut aged = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        aged.queued_at -= LANE_AGING_MILLIS + 60_000;
        let fresh = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);

        queue.enqueue(fresh.clone());
        queue.enqueue(aged.clone());

        let load = loads(&[(repo_id, 0)]);

        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &HashMap::new())
                .map(|job| job.job_id),
            Some(aged.job_id),
            "within one repository an aged job outranks a fresh one"
        );
    }

    /// Build a running-load map from `(repo, running jobs)` pairs.
    fn loads(pairs: &[(RepoId, usize)]) -> HashMap<RepoId, usize> {
        pairs.iter().copied().collect()
    }

    /// Build a last-served map from `(repo, served-at milliseconds)` pairs.
    fn served(pairs: &[(RepoId, i64)]) -> HashMap<RepoId, i64> {
        pairs.iter().copied().collect()
    }

    /// A repository the runner has not served yet goes first when the
    /// running load ties.
    ///
    /// The shape this closes: the runner went idle, so both repositories
    /// were running zero jobs, and the queue fell through to FIFO — which
    /// handed the freed exclusive resource to the repository holding the
    /// older backlog. That repository kept the runner to itself, job after
    /// job, while the other repository waited through every gap. The
    /// repository served least recently goes first instead, so the backlog
    /// and the newcomer alternate.
    #[test]
    fn test_fair_peek_prefers_the_repository_served_least_recently() {
        let mut queue = JobQueue::new();
        let served_repo = RepoId::new();
        let waiting_repo = RepoId::new();

        // The served repository holds the OLDER job, so FIFO alone would
        // keep handing the runner to it.
        let mut older = QueuedJob::new(JobId::new(), PipelineRunId::new(), served_repo);
        older.queued_at -= 10_000;
        let newer = QueuedJob::new(JobId::new(), PipelineRunId::new(), waiting_repo);
        queue.enqueue(older.clone());
        queue.enqueue(newer.clone());

        // Equal running load; the served repository was served recently.
        let load = loads(&[(served_repo, 0), (waiting_repo, 0)]);
        let last_served = served(&[(served_repo, 5_000)]);

        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &last_served)
                .map(|job| job.job_id),
            Some(newer.job_id),
            "the repository served least recently reaches the head of the queue"
        );
    }

    /// The service key is a BETWEEN-repositories signal: within one
    /// repository it is identical for every job, so aging still decides.
    #[test]
    fn test_fair_peek_ages_within_one_repository_under_the_service_key() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let mut aged = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        aged.queued_at -= LANE_AGING_MILLIS + 60_000;
        let fresh = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        queue.enqueue(fresh.clone());
        queue.enqueue(aged.clone());

        let load = loads(&[(repo_id, 0)]);
        let last_served = served(&[(repo_id, 5_000)]);

        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &last_served)
                .map(|job| job.job_id),
            Some(aged.job_id),
            "within one repository an aged job still outranks a fresh one"
        );
    }

    /// A repository that was served recently loses the tie to one that was
    /// served longer ago — the round-robin has to move on, not keep the
    /// first repository's head of the queue forever.
    #[test]
    fn test_fair_peek_rotates_between_repositories() {
        let mut queue = JobQueue::new();
        let first_repo = RepoId::new();
        let second_repo = RepoId::new();

        let first = QueuedJob::new(JobId::new(), PipelineRunId::new(), first_repo);
        let second = QueuedJob::new(JobId::new(), PipelineRunId::new(), second_repo);
        queue.enqueue(first.clone());
        queue.enqueue(second.clone());

        let load = loads(&[(first_repo, 0), (second_repo, 0)]);

        // The first repository was served a while ago, the second one just
        // now: the first one goes next.
        let last_served = served(&[(first_repo, 1_000), (second_repo, 9_000)]);
        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &last_served)
                .map(|job| job.job_id),
            Some(first.job_id)
        );

        // Once the first one has been served, the second repository's turn
        // comes.
        let last_served = served(&[(first_repo, 9_000), (second_repo, 1_000)]);
        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &last_served)
                .map(|job| job.job_id),
            Some(second.job_id)
        );
    }

    #[test]
    fn test_fair_peek_preserves_priority_before_repository_fairness() {
        let mut queue = JobQueue::new();
        let burst_repo = RepoId::new();
        let urgent_repo = RepoId::new();

        for _ in 0..3 {
            queue.enqueue(QueuedJob::new(
                JobId::new(),
                PipelineRunId::new(),
                burst_repo,
            ));
        }
        let urgent_job = QueuedJob::new(JobId::new(), PipelineRunId::new(), urgent_repo)
            .with_priority(Priority::High);
        queue.enqueue(urgent_job.clone());

        let load = loads(&[(burst_repo, 0), (urgent_repo, 0)]);

        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &HashMap::new())
                .map(|job| job.job_id),
            Some(urgent_job.job_id)
        );
    }

    #[test]
    fn test_queue_remove_nonexistent() {
        let mut queue = JobQueue::new();
        let removed = queue.remove(JobId::new());
        assert!(removed.is_none());
    }

    #[test]
    fn test_queue_len() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        assert_eq!(queue.len(), 0);

        queue.enqueue(QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id));
        assert_eq!(queue.len(), 1);

        queue.enqueue(QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id));
        assert_eq!(queue.len(), 2);

        queue.dequeue();
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn test_queue_is_empty() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        assert!(queue.is_empty());

        queue.enqueue(QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id));
        assert!(!queue.is_empty());

        queue.dequeue();
        assert!(queue.is_empty());
    }

    #[test]
    fn test_queue_all() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let job1 = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        let job2 = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id);
        queue.enqueue(job1.clone());
        queue.enqueue(job2.clone());

        let all = queue.all();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn test_priority_ordering() {
        assert!(Priority::High > Priority::Normal);
        assert!(Priority::High > Priority::Low);
        assert!(Priority::Normal > Priority::Low);
        assert!(Priority::Low < Priority::High);
    }

    #[test]
    fn test_queued_job_with_priority() {
        let repo_id = RepoId::new();
        let job = QueuedJob::new(JobId::new(), PipelineRunId::new(), repo_id)
            .with_priority(Priority::High);
        assert_eq!(job.priority, Priority::High);
    }

    #[test]
    fn test_priority_debug() {
        let priority = Priority::High;
        let debug_str = format!("{priority:?}");
        assert!(debug_str.contains("High"));
    }

    #[test]
    fn test_priority_clone() {
        let priority = Priority::Normal;
        let cloned = priority;
        assert_eq!(priority, cloned);
    }

    #[test]
    fn test_priority_eq() {
        assert_eq!(Priority::High, Priority::High);
        assert_eq!(Priority::Normal, Priority::Normal);
        assert_eq!(Priority::Low, Priority::Low);
        assert_ne!(Priority::High, Priority::Low);
    }

    #[test]
    fn test_priority_ord_consistency() {
        // Verify ordering is consistent with comparison
        assert!(Priority::High >= Priority::High);
        assert!(Priority::High > Priority::Normal);
        assert!(Priority::Normal >= Priority::Normal);
        assert!(Priority::Normal > Priority::Low);
        assert!(Priority::Low >= Priority::Low);
    }

    #[test]
    fn test_queue_remove_after_dequeue() {
        let mut queue = JobQueue::new();
        let repo_id = RepoId::new();

        let job_id = JobId::new();
        let job = QueuedJob::new(job_id, PipelineRunId::new(), repo_id);
        queue.enqueue(job);

        // Dequeue first
        queue.dequeue();

        // Now try to remove - should return None since already dequeued
        let removed = queue.remove(job_id);
        assert!(removed.is_none());
    }

    #[test]
    fn test_queued_job_all_fields() {
        let repo_id = RepoId::new();
        let job_id = JobId::new();
        let pipeline_run_id = PipelineRunId::new();

        let job = QueuedJob {
            job_id,
            pipeline_run_id,
            repo_id,
            priority: Priority::High,
            queued_at: 1234567890,
            lane: gitforge_common::Lane::default(),
        };

        assert_eq!(job.job_id, job_id);
        assert_eq!(job.pipeline_run_id, pipeline_run_id);
        assert_eq!(job.repo_id, repo_id);
        assert_eq!(job.priority, Priority::High);
        assert_eq!(job.queued_at, 1234567890);
        assert_eq!(job.lane, gitforge_common::Lane::Standard);
    }

    #[test]
    fn test_fair_order_matches_peek_fair_head() {
        let mut queue = JobQueue::new();
        let busy_repo = RepoId::new(); // carries running load
        let idle_repo = RepoId::new(); // carries none

        let normal_on_busy = QueuedJob::new(JobId::new(), PipelineRunId::new(), busy_repo);
        let normal_on_idle = QueuedJob::new(JobId::new(), PipelineRunId::new(), idle_repo);
        let high_on_busy = QueuedJob::new(JobId::new(), PipelineRunId::new(), busy_repo)
            .with_priority(Priority::High);
        queue.enqueue(normal_on_busy.clone());
        queue.enqueue(normal_on_idle.clone());
        queue.enqueue(high_on_busy.clone());

        let mut load = HashMap::new();
        load.insert(busy_repo, 2usize);
        load.insert(idle_repo, 0usize);

        // The report ordering must agree with what dispatch actually
        // selects: priority first, then the unloaded repo, then FIFO.
        let order = queue.fair_order(&load, &HashMap::new());
        assert_eq!(order[0].job_id, high_on_busy.job_id);
        assert_eq!(order[1].job_id, normal_on_idle.job_id);
        assert_eq!(order[2].job_id, normal_on_busy.job_id);
        assert_eq!(
            queue
                .peek_fair(&HashSet::new(), &load, &HashMap::new())
                .unwrap()
                .job_id,
            order[0].job_id,
            "the report head and the dispatch head must be the same job"
        );

        // The full set is reported exactly once, in bounded order.
        assert_eq!(order.len(), 3);
    }
}
