//! Database query modules.
//!
//! Each domain (repo, user, pipeline, job, etc.) has its own module.
//! Public types and functions are re-exported at the crate root level
//! via `pub use` so existing import paths continue to work unchanged.

pub(crate) mod shared;
mod repo;
mod user;
mod ssh_key;
mod pipeline;
mod pipeline_run;
mod job;
mod runner;
mod event;
mod review;
mod trigger;
mod stats;
mod refresh_token;

// Re-export shared utilities
pub use shared::*;

// Re-export domain query structs
pub use repo::RepoQueries;
pub use user::UserQueries;
pub use ssh_key::SshKeyQueries;
pub use pipeline::PipelineQueries;
pub use pipeline_run::PipelineRunQueries;
pub use pipeline_run::CommitRunStatus;
pub use pipeline_run::{RequiredCheckStatus, required_checks_satisfied, evaluate_required_checks};
pub use job::JobQueries;
pub use job::JobLogChunk;
pub use runner::RunnerQueries;
pub use runner::RunnerDrainReceipt;
pub use runner::RunnerRetirement;
pub use runner::RunnerRegistration;
pub use event::EventQueries;
pub use review::ReviewRun;
pub use review::ReviewFinding;
pub use review::NewReviewRun;
pub use review::NewReviewFinding;
pub use review::CreateOrGetReviewRun;
pub use review::ReviewQueries;
pub use review::FindingInsertOutcome;
pub use trigger::TriggerRequestQueries;
pub use stats::StatsQueries;
pub use stats::DashboardStats;
pub use refresh_token::RefreshTokenQueries;

#[cfg(test)]
mod tests;
