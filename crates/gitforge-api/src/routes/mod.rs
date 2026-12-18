//! API routes

pub mod artifacts;
pub mod auth;
pub mod ci;
pub mod cron_schedules;
pub mod repo;
pub mod review;
pub mod runner_pause;
pub mod runners;
pub mod ssh_keys;
pub mod users;
pub mod webhook;

pub use artifacts::*;
pub use auth::*;
pub use ci::*;
pub use cron_schedules::*;
pub use repo::*;
pub use review::*;
pub use runner_pause::*;
pub use runners::*;
pub use ssh_keys::*;
pub use users::*;
pub use webhook::*;
