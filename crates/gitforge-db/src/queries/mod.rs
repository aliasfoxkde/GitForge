//! Database query modules.
//!
//! Each domain (repo, user, pipeline, job, etc.) has its own module.
//! Public types and functions are re-exported at the crate root level
//! via `pub use` so existing import paths continue to work unchanged.

mod cron_schedule;
mod event;
mod job;
mod pipeline;
mod pipeline_run;
mod ref_version;
mod refresh_token;
mod repo;
mod review;
mod runner;
pub(crate) mod shared;
mod ssh_key;
mod stats;
mod trigger;
mod user;

// Re-export shared utilities
pub use shared::*;

// Re-export domain query structs
pub use cron_schedule::CronScheduleQueries;
pub use event::EventQueries;
pub use job::JobLogChunk;
pub use job::JobQueries;
pub use pipeline::PipelineQueries;
pub use pipeline_run::CommitRunStatus;
pub use pipeline_run::PipelineRunQueries;
pub use pipeline_run::{evaluate_required_checks, required_checks_satisfied, RequiredCheckStatus};
pub use ref_version::RefVersionQueries;
pub use refresh_token::RefreshTokenQueries;
pub use repo::RepoQueries;
pub use review::CreateOrGetReviewRun;
pub use review::FindingInsertOutcome;
pub use review::NewReviewFinding;
pub use review::NewReviewRun;
pub use review::ReviewFinding;
pub use review::ReviewQueries;
pub use review::ReviewRun;
pub use runner::RunnerDrainReceipt;
pub use runner::RunnerQueries;
pub use runner::RunnerRegistration;
pub use runner::RunnerRetirement;
pub use ssh_key::SshKeyQueries;
pub use stats::DashboardStats;
pub use stats::StatsQueries;
pub use trigger::TriggerRequestQueries;
pub use user::UserQueries;

#[cfg(test)]
mod tests;
