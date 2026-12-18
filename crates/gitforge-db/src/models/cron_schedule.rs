//! Durable cron schedule model

use chrono::{DateTime, Utc};
use gitforge_common::{PipelineId, RepoId};

/// A time-based pipeline trigger managed through the cron-schedules API.
///
/// The CI service's firing ticker evaluates `expression` against the clock
/// and, when due, records a durable trigger request for the repository's
/// current HEAD. `last_fired_at` makes repeated ticks idempotent: a schedule
/// only fires again once its next scheduled time passes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CronSchedule {
    pub id: uuid::Uuid,
    pub repo_id: RepoId,
    /// Explicit pipeline row to run; `None` lets the committed definition
    /// (or the repository default) govern, matching push triggers.
    pub pipeline_id: Option<PipelineId>,
    /// Standard cron expression (6 fields: second minute hour day-of-month
    /// month day-of-week, or 7 with year), validated at creation time.
    pub expression: String,
    pub enabled: bool,
    pub last_fired_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl CronSchedule {
    /// A fresh, enabled schedule.
    pub fn new(repo_id: RepoId, expression: String, pipeline_id: Option<PipelineId>) -> Self {
        let now = Utc::now();
        Self {
            id: uuid::Uuid::new_v4(),
            repo_id,
            pipeline_id,
            expression,
            enabled: true,
            last_fired_at: None,
            created_at: now,
            updated_at: now,
        }
    }
}
