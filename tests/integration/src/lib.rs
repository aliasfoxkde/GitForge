//! GitForge Integration Tests
//!
//! This crate contains integration tests for GitForge components.
//!
//! Every module here is a test module: it holds `#[test]` functions and
//! nothing the library would call. They are gated on `cfg(test)` so the
//! lib target does not compile them — a test module compiled into the
//! lib target drags its imports into a build that has no test to use
//! them, and every one of them then reads as an unused import.

#[cfg(test)]
pub mod integration_test_helpers;
#[cfg(test)]
pub mod scheduler_integration_tests;
#[cfg(test)]
pub mod database_integration_tests;
#[cfg(test)]
pub mod runner_integration_tests;
#[cfg(test)]
pub mod ci_integration_tests;
#[cfg(test)]
pub mod e2e_pipeline_tests;
#[cfg(test)]
pub mod api_route_tests;
#[cfg(test)]
pub mod cargo_wrapper_tests;
