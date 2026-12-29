//! Runner agent

use crate::executor::{ExecutableJob, JobExecutor, JobStep};
use gitforge_common::{
    Error, JobExistenceRequest, JobExistenceResponse, JobId, JobRowState, PipelineRunId, Result,
    RunnerId, VolumeSpec,
};
use gitforge_db::models::Runner;
use gitforge_sandbox::{
    reclaim_orphaned_pool_containers, ActiveJobRegistry, DockerContainerSource, DockerSandbox,
    JobExistenceResolver, OutputSink, OutputStream, PoolIdentity, PoolPolicy, ReconcileReport,
    Reconciler, ReconcilerPolicy, StepResult,
};
use gitforge_storage::ArtifactReceipt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::fs;
use tokio::sync::{Mutex, RwLock};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::{interval, Duration, Instant};

/// Runner configuration
#[derive(Clone)]
pub struct RunnerConfig {
    /// Scheduler URL for job fetching
    pub scheduler_url: String,
    /// Runner name
    pub name: String,
    /// Runner type
    pub runner_type: String,
    /// Capacity (number of concurrent jobs)
    pub capacity: i32,
    /// Heartbeat interval in seconds
    pub heartbeat_interval_secs: u64,
    /// Per-job lease-heartbeat interval in seconds (#243). Sent while a job
    /// executes, this proves the execution is still driven and renews the
    /// job's fence grace; the scheduler-side default grace (300 s) tolerates
    /// many missed beats before any fence can fire.
    pub job_heartbeat_interval_secs: u64,
    /// Job fetch interval in seconds
    pub fetch_interval_secs: u64,
    /// Bearer token used for scheduler service authentication.
    pub scheduler_token: Option<String>,
    /// Bearer token for runner registration (#357). Falls back to
    /// `scheduler_token` when unset.
    pub registration_token: Option<String>,
    /// Registration attempts against an unreachable scheduler before giving
    /// up. Covers the compose race where a runner starts before the
    /// scheduler's listener is up.
    pub register_attempts: u32,
    /// Initial delay in seconds between registration attempts. Doubles after
    /// every failed attempt up to the `REGISTER_BACKOFF_CAP_SECS` bound
    /// (30 s; the constant stays private to the backoff math).
    pub register_backoff_secs: u64,
    /// Whether registration failure may fall back to standalone execution.
    /// Defaults to `false`: a runner that cannot register exits instead of
    /// appearing healthy while it can never receive scheduler jobs.
    pub allow_standalone: bool,
    /// Admission features this runner enforces locally. The scheduler
    /// refuses a registration that does not advertise the host-storage-lease
    /// capability, so the default carries it.
    pub capabilities: Vec<String>,
    /// Workload-surface labels advertised for `runs_on` matching
    /// (DRS-505). Empty means the runner advertises no special workload
    /// surface and matches only jobs that require nothing.
    pub labels: Vec<String>,
    /// Shared host/storage identity used for same-domain admission.
    pub storage_domain: String,
}

/// Upper bound for the exponential registration backoff.
const REGISTER_BACKOFF_CAP_SECS: u64 = 30;

/// Sleep out one registration backoff step, doubling the delay for the next
/// attempt. A zero delay (used by tests) stays zero.
async fn wait_registration_backoff(backoff: &mut u64) {
    tokio::time::sleep(Duration::from_secs(*backoff)).await;
    *backoff = next_registration_backoff(*backoff);
}

/// Compute the next registration backoff step: double the current delay,
/// capped at [`REGISTER_BACKOFF_CAP_SECS`].
fn next_registration_backoff(current: u64) -> u64 {
    current.saturating_mul(2).min(REGISTER_BACKOFF_CAP_SECS)
}

impl fmt::Debug for RunnerConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RunnerConfig")
            .field("scheduler_url", &self.scheduler_url)
            .field("name", &self.name)
            .field("runner_type", &self.runner_type)
            .field("capacity", &self.capacity)
            .field("heartbeat_interval_secs", &self.heartbeat_interval_secs)
            .field(
                "job_heartbeat_interval_secs",
                &self.job_heartbeat_interval_secs,
            )
            .field("fetch_interval_secs", &self.fetch_interval_secs)
            .field(
                "scheduler_token",
                &self.scheduler_token.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "registration_token",
                &self.registration_token.as_ref().map(|_| "<redacted>"),
            )
            .field("register_attempts", &self.register_attempts)
            .field("register_backoff_secs", &self.register_backoff_secs)
            .field("allow_standalone", &self.allow_standalone)
            .finish()
    }
}

impl Default for RunnerConfig {
    fn default() -> Self {
        // Hardcoded safe defaults — used only by existing tests that construct
        // RunnerConfig directly without env vars.
        Self {
            scheduler_url: "http://localhost:42781".to_string(),
            name: "runner".to_string(),
            runner_type: "docker".to_string(),
            capacity: 2,
            heartbeat_interval_secs: 30,
            job_heartbeat_interval_secs: 15,
            fetch_interval_secs: 5,
            scheduler_token: None,
            registration_token: None,
            register_attempts: 6,
            register_backoff_secs: 1,
            allow_standalone: false,
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
            storage_domain: "default".to_string(),
        }
    }
}

impl RunnerConfig {
    /// Parse runner configuration from an iterator of environment variable
    /// (key, value) pairs. This is a pure helper that makes the parsing logic
    /// fully testable without touching the process environment.
    ///
    /// The following keys are read; all others are ignored:
    /// - `GITFORGE_SCHEDULER_URL` (required)
    /// - `GITFORGE_RUNNER_NAME` (optional, default: `"runner"`)
    /// - `GITFORGE_RUNNER_CAPACITY` (optional, default: `2`)
    /// - `GITFORGE_RUNNER_LABELS` (optional, comma-separated workload-surface
    ///   labels advertised for `runs_on` matching; default: none)
    /// - `GITFORGE_STORAGE_DOMAIN` (optional, default: `"default"`)
    /// - `GITFORGE_HEARTBEAT_INTERVAL` (optional, default: `30`)
    /// - `GITFORGE_JOB_HEARTBEAT_INTERVAL` (optional, default: `15`)
    /// - `GITFORGE_FETCH_INTERVAL` (optional, default: `5`)
    /// - `GITFORGE_SCHEDULER_TOKEN` (optional, default: `None`)
    /// - `GITFORGE_REGISTER_ATTEMPTS` (optional, default: `6`)
    /// - `GITFORGE_REGISTER_BACKOFF_SECS` (optional, default: `1`)
    ///
    /// # Errors
    ///
    /// Returns an error if `GITFORGE_SCHEDULER_URL` is missing or empty, or
    /// if any numeric variable is present but fails to parse or is not positive.
    fn parse_from_iter<I, K, V>(iter: I) -> Result<Self>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut scheduler_url: Option<String> = None;
        let mut name: Option<String> = None;
        let mut capacity: Option<i32> = None;
        let mut heartbeat_interval_secs: Option<u64> = None;
        let mut job_heartbeat_interval_secs: Option<u64> = None;
        let mut fetch_interval_secs: Option<u64> = None;
        let mut scheduler_token: Option<Option<String>> = None;
        let mut registration_token: Option<Option<String>> = None;
        let mut register_attempts: Option<u32> = None;
        let mut register_backoff_secs: Option<u64> = None;
        let mut allow_standalone: Option<bool> = None;
        let mut labels: Option<Vec<String>> = None;
        let mut storage_domain: Option<String> = None;

        for (key, value) in iter {
            let key = key.as_ref();
            let value = value.as_ref();
            match key {
                "GITFORGE_SCHEDULER_URL" => {
                    let v = value.trim().to_string();
                    if !v.is_empty() {
                        scheduler_url = Some(v);
                    }
                }
                "GITFORGE_RUNNER_NAME" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        name = Some(v.to_string());
                    }
                }
                "GITFORGE_RUNNER_LABELS" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        labels = Some(
                            v.split(',')
                                .map(str::trim)
                                .filter(|item| !item.is_empty())
                                .map(str::to_string)
                                .collect(),
                        );
                    }
                }
                "GITFORGE_STORAGE_DOMAIN" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        storage_domain = Some(v.to_string());
                    }
                }
                "GITFORGE_RUNNER_CAPACITY" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        let parsed: i64 = v.parse().map_err(|_| {
                            Error::invalid_input("GITFORGE_RUNNER_CAPACITY must be a valid integer")
                        })?;
                        if parsed <= 0 {
                            return Err(Error::invalid_input(format!(
                                "GITFORGE_RUNNER_CAPACITY must be a positive integer (got {parsed})"
                            )));
                        }
                        capacity = Some(parsed as i32);
                    }
                }
                "GITFORGE_HEARTBEAT_INTERVAL" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        let parsed: i64 = v.parse().map_err(|_| {
                            Error::invalid_input(
                                "GITFORGE_HEARTBEAT_INTERVAL must be a valid integer",
                            )
                        })?;
                        if parsed <= 0 {
                            return Err(Error::invalid_input(format!(
                                "GITFORGE_HEARTBEAT_INTERVAL must be a positive integer (got {parsed})"
                            )));
                        }
                        heartbeat_interval_secs = Some(parsed as u64);
                    }
                }
                "GITFORGE_JOB_HEARTBEAT_INTERVAL" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        let parsed: i64 = v.parse().map_err(|_| {
                            Error::invalid_input(
                                "GITFORGE_JOB_HEARTBEAT_INTERVAL must be a valid integer",
                            )
                        })?;
                        if parsed <= 0 {
                            return Err(Error::invalid_input(format!(
                                "GITFORGE_JOB_HEARTBEAT_INTERVAL must be a positive integer (got {parsed})"
                            )));
                        }
                        job_heartbeat_interval_secs = Some(parsed as u64);
                    }
                }
                "GITFORGE_FETCH_INTERVAL" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        let parsed: i64 = v.parse().map_err(|_| {
                            Error::invalid_input("GITFORGE_FETCH_INTERVAL must be a valid integer")
                        })?;
                        if parsed <= 0 {
                            return Err(Error::invalid_input(format!(
                                "GITFORGE_FETCH_INTERVAL must be a positive integer (got {parsed})"
                            )));
                        }
                        fetch_interval_secs = Some(parsed as u64);
                    }
                }
                "GITFORGE_SCHEDULER_TOKEN" => {
                    let v = value.trim();
                    scheduler_token = Some(if v.is_empty() {
                        None
                    } else {
                        Some(v.to_string())
                    });
                }
                "GITFORGE_RUNNER_REGISTRATION_TOKEN" => {
                    let v = value.trim();
                    registration_token = Some(if v.is_empty() {
                        None
                    } else {
                        Some(v.to_string())
                    });
                }
                "GITFORGE_REGISTER_ATTEMPTS" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        let parsed: i64 = v.parse().map_err(|_| {
                            Error::invalid_input(
                                "GITFORGE_REGISTER_ATTEMPTS must be a valid integer",
                            )
                        })?;
                        if parsed <= 0 {
                            return Err(Error::invalid_input(format!(
                                "GITFORGE_REGISTER_ATTEMPTS must be a positive integer (got {parsed})"
                            )));
                        }
                        register_attempts = Some(parsed as u32);
                    }
                }
                "GITFORGE_REGISTER_BACKOFF_SECS" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        let parsed: i64 = v.parse().map_err(|_| {
                            Error::invalid_input(
                                "GITFORGE_REGISTER_BACKOFF_SECS must be a valid integer",
                            )
                        })?;
                        if parsed < 0 {
                            return Err(Error::invalid_input(format!(
                                "GITFORGE_REGISTER_BACKOFF_SECS must not be negative (got {parsed})"
                            )));
                        }
                        register_backoff_secs = Some(parsed as u64);
                    }
                }
                "GITFORGE_RUNNER_STANDALONE" => {
                    let v = value.trim().to_ascii_lowercase();
                    if !v.is_empty() {
                        allow_standalone = Some(match v.as_str() {
                            "allow" | "true" | "1" => true,
                            "deny" | "false" | "0" => false,
                            other => {
                                return Err(Error::invalid_input(format!(
                                    "GITFORGE_RUNNER_STANDALONE must be allow or deny (got {other})"
                                )))
                            }
                        });
                    }
                }
                _ => {}
            }
        }

        let scheduler_url = scheduler_url.ok_or_else(|| {
            Error::invalid_input(
                "GITFORGE_SCHEDULER_URL is not set or is empty; \
                 the runner requires a scheduler URL to register with.\n\
                 Hint: set GITFORGE_SCHEDULER_URL=http://localhost:42781 (or your CI address)",
            )
        })?;

        Ok(Self {
            scheduler_url,
            name: name.unwrap_or_else(|| "runner".to_string()),
            runner_type: "docker".to_string(),
            capacity: capacity.unwrap_or(2),
            heartbeat_interval_secs: heartbeat_interval_secs.unwrap_or(30),
            job_heartbeat_interval_secs: job_heartbeat_interval_secs.unwrap_or(15),
            fetch_interval_secs: fetch_interval_secs.unwrap_or(5),
            scheduler_token: scheduler_token.unwrap_or(None),
            registration_token: registration_token.unwrap_or(None),
            register_attempts: register_attempts.unwrap_or(6),
            register_backoff_secs: register_backoff_secs.unwrap_or(1),
            allow_standalone: allow_standalone.unwrap_or(false),
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: labels.unwrap_or_default(),
            storage_domain: storage_domain.unwrap_or_else(|| "default".to_string()),
        })
    }

    /// Load runner configuration from the environment, then validate.
    ///
    /// **Required:**
    /// - `GITFORGE_SCHEDULER_URL` — scheduler HTTP endpoint (e.g. `http://localhost:42781`).
    ///   If unset or empty, the runner exits immediately with an error at startup.
    ///
    /// **Optional** (safe defaults when absent):
    /// - `GITFORGE_RUNNER_NAME`        — runner display name (default: `"runner"`)
    /// - `GITFORGE_RUNNER_CAPACITY`   — concurrent job slots (default: `2`)
    /// - `GITFORGE_RUNNER_LABELS`     — comma-separated workload-surface labels
    ///   advertised for `runs_on` matching (default: none)
    /// - `GITFORGE_STORAGE_DOMAIN`     — shared host/storage identity used for
    ///   same-domain admission (default: `default`)
    /// - `GITFORGE_HEARTBEAT_INTERVAL` — heartbeat seconds (default: `30`)
    /// - `GITFORGE_FETCH_INTERVAL`    — job-poll seconds (default: `5`)
    ///
    /// **Optional credentials** (no default — runner runs unauthenticated if unset):
    /// - `GITFORGE_SCHEDULER_TOKEN`  — bearer token for scheduler API
    /// - `GITFORGE_RUNNER_REGISTRATION_TOKEN` — bearer token for runner
    ///   registration (#357); falls back to `GITFORGE_SCHEDULER_TOKEN`
    ///
    /// **Optional policy:**
    /// - `GITFORGE_RUNNER_STANDALONE` — `deny` (default) makes registration
    ///   failure fatal at startup; `allow` restores legacy standalone
    ///   fallback where an unreachable scheduler still permits local
    ///   execution.
    ///
    /// # Errors
    ///
    /// Returns an error if `GITFORGE_SCHEDULER_URL` is missing or empty.
    /// Numeric parse failures also cause startup to fail fast.
    pub fn from_env() -> Result<Self> {
        Self::parse_from_iter(std::env::vars())
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    /// Helper: construct a Vec of (key, value) from an iterator of Option pairs,
    /// similar to what `std::env::vars()` would return but pure and isolated.
    fn env<'a>(
        vars: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    ) -> Vec<(String, String)> {
        vars.into_iter()
            .filter_map(|(k, v)| v.map(|v| (k.to_string(), v.to_string())))
            .collect()
    }

    /// Helper: empty env slice (no GITFORGE_ vars at all)
    fn empty_env() -> Vec<(String, String)> {
        Vec::new()
    }

    /// Helper: error message contains a substring (used for deterministic assertions)
    fn err_contains(err: &gitforge_common::Error, needle: &str) -> bool {
        err.message.contains(needle)
    }

    // ── Valid / complete ─────────────────────────────────────────────────────

    #[test]
    fn test_parse_from_iter_valid_complete() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://ci:42781")),
            ("GITFORGE_RUNNER_NAME", Some("prod-runner-01")),
            ("GITFORGE_RUNNER_CAPACITY", Some("4")),
            ("GITFORGE_HEARTBEAT_INTERVAL", Some("60")),
            ("GITFORGE_FETCH_INTERVAL", Some("10")),
            ("GITFORGE_SCHEDULER_TOKEN", Some("secret-token")),
        ]);
        let cfg = RunnerConfig::parse_from_iter(vars).expect("valid env should parse");
        assert_eq!(cfg.scheduler_url, "http://ci:42781");
        assert_eq!(cfg.name, "prod-runner-01");
        assert_eq!(cfg.capacity, 4);
        assert_eq!(cfg.heartbeat_interval_secs, 60);
        assert_eq!(cfg.fetch_interval_secs, 10);
        assert_eq!(cfg.scheduler_token.as_deref(), Some("secret-token"));
        assert_eq!(cfg.runner_type, "docker");
    }

    /// Registration token parsing (#357): explicit value wins, empty value
    /// means unset (falls back to the scheduler token), absent means unset.
    #[test]
    fn test_parse_registration_token() {
        let cfg = RunnerConfig::parse_from_iter(env([
            ("GITFORGE_SCHEDULER_URL", Some("http://ci:42781")),
            ("GITFORGE_SCHEDULER_TOKEN", Some("job-token")),
            ("GITFORGE_RUNNER_REGISTRATION_TOKEN", Some("reg-token")),
        ]))
        .unwrap();
        assert_eq!(cfg.registration_token.as_deref(), Some("reg-token"));

        let cfg = RunnerConfig::parse_from_iter(env([
            ("GITFORGE_SCHEDULER_URL", Some("http://ci:42781")),
            ("GITFORGE_RUNNER_REGISTRATION_TOKEN", Some("")),
        ]))
        .unwrap();
        assert!(cfg.registration_token.is_none());

        let cfg = RunnerConfig::parse_from_iter(env([(
            "GITFORGE_SCHEDULER_URL",
            Some("http://ci:42781"),
        )]))
        .unwrap();
        assert!(cfg.registration_token.is_none());
    }

    /// The scheduler refuses a registration that does not advertise the
    /// host-storage-lease capability, so the agent always offers it.
    #[test]
    fn test_registration_advertises_storage_lease_capability() {
        let cfg = RunnerConfig::parse_from_iter(env([(
            "GITFORGE_SCHEDULER_URL",
            Some("http://ci:42781"),
        )]))
        .unwrap();
        assert!(cfg
            .capabilities
            .iter()
            .any(|capability| capability == gitforge_common::HOST_STORAGE_LEASE_CAPABILITY));
    }

    /// Workload-surface labels (DRS-505) and the storage domain come from
    /// the environment; an unset label list means the runner advertises no
    /// special workload surface.
    #[test]
    fn test_parse_labels_and_storage_domain() {
        let cfg = RunnerConfig::parse_from_iter(env([
            ("GITFORGE_SCHEDULER_URL", Some("http://ci:42781")),
            ("GITFORGE_RUNNER_LABELS", Some("gpu, arm64 ,")),
            ("GITFORGE_STORAGE_DOMAIN", Some("fedora-nvme")),
        ]))
        .unwrap();
        assert_eq!(cfg.labels, vec!["gpu".to_string(), "arm64".to_string()]);
        assert_eq!(cfg.storage_domain, "fedora-nvme");

        let cfg = RunnerConfig::parse_from_iter(env([(
            "GITFORGE_SCHEDULER_URL",
            Some("http://ci:42781"),
        )]))
        .unwrap();
        assert!(cfg.labels.is_empty());
        assert_eq!(cfg.storage_domain, "default");
    }

    // ── Optional fields absent → defaults ───────────────────────────────────

    #[test]
    fn test_parse_from_iter_optional_defaults() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_RUNNER_NAME", None),
            ("GITFORGE_RUNNER_CAPACITY", None),
            ("GITFORGE_HEARTBEAT_INTERVAL", None),
            ("GITFORGE_FETCH_INTERVAL", None),
            ("GITFORGE_SCHEDULER_TOKEN", None),
        ]);
        let cfg = RunnerConfig::parse_from_iter(vars).expect("valid env should parse");
        assert_eq!(cfg.scheduler_url, "http://localhost:42781");
        assert_eq!(cfg.name, "runner");
        assert_eq!(cfg.capacity, 2);
        assert_eq!(cfg.heartbeat_interval_secs, 30);
        assert_eq!(cfg.fetch_interval_secs, 5);
        assert!(cfg.scheduler_token.is_none());
    }

    // ── Missing required GITFORGE_SCHEDULER_URL ─────────────────────────────

    #[test]
    fn test_parse_from_iter_missing_scheduler_url() {
        let vars = empty_env();
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("missing GITFORGE_SCHEDULER_URL should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_SCHEDULER_URL"));
    }

    #[test]
    fn test_parse_from_iter_empty_scheduler_url() {
        let vars = env([("GITFORGE_SCHEDULER_URL", Some(""))]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("empty GITFORGE_SCHEDULER_URL should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_SCHEDULER_URL"));
    }

    // ── Non-numeric GITFORGE_RUNNER_CAPACITY ───────────────────────────────

    #[test]
    fn test_parse_from_iter_invalid_capacity() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_RUNNER_CAPACITY", Some("not-a-number")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("invalid GITFORGE_RUNNER_CAPACITY should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_RUNNER_CAPACITY"));
    }

    // ── Non-numeric GITFORGE_HEARTBEAT_INTERVAL ────────────────────────────

    #[test]
    fn test_parse_from_iter_invalid_heartbeat_interval() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_HEARTBEAT_INTERVAL", Some("not-an-int")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("invalid GITFORGE_HEARTBEAT_INTERVAL should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_HEARTBEAT_INTERVAL"));
    }

    // ── GITFORGE_FETCH_INTERVAL negative ───────────────────────────────────

    #[test]
    fn test_parse_from_iter_negative_fetch_interval() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_FETCH_INTERVAL", Some("-5")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("negative GITFORGE_FETCH_INTERVAL should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_FETCH_INTERVAL"));
        assert!(err_contains(&err, "positive integer"));
    }

    // ── Zero values ─────────────────────────────────────────────────────────

    #[test]
    fn test_parse_from_iter_zero_capacity() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_RUNNER_CAPACITY", Some("0")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("zero GITFORGE_RUNNER_CAPACITY should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_RUNNER_CAPACITY"));
        assert!(err_contains(&err, "positive integer"));
    }

    #[test]
    fn test_parse_from_iter_negative_capacity() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_RUNNER_CAPACITY", Some("-3")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("negative GITFORGE_RUNNER_CAPACITY should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_RUNNER_CAPACITY"));
        assert!(err_contains(&err, "positive integer"));
    }

    #[test]
    fn test_parse_from_iter_zero_heartbeat_interval() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_HEARTBEAT_INTERVAL", Some("0")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("zero GITFORGE_HEARTBEAT_INTERVAL should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_HEARTBEAT_INTERVAL"));
        assert!(err_contains(&err, "positive integer"));
    }

    #[test]
    fn test_parse_from_iter_zero_fetch_interval() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_FETCH_INTERVAL", Some("0")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("zero GITFORGE_FETCH_INTERVAL should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_FETCH_INTERVAL"));
        assert!(err_contains(&err, "positive integer"));
    }

    // ── GITFORGE_JOB_HEARTBEAT_INTERVAL (#243) ──────────────────────────────

    #[test]
    fn test_parse_from_iter_job_heartbeat_interval() {
        // Explicit value is honored.
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_JOB_HEARTBEAT_INTERVAL", Some("10")),
        ]);
        let cfg = RunnerConfig::parse_from_iter(vars).expect("valid env should parse");
        assert_eq!(cfg.job_heartbeat_interval_secs, 10);

        // Absent falls back to the default; the scheduler-side fence grace
        // (300 s) tolerates many missed 15 s beats.
        let vars = env([("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781"))]);
        let cfg = RunnerConfig::parse_from_iter(vars).expect("valid env should parse");
        assert_eq!(cfg.job_heartbeat_interval_secs, 15);
    }

    #[test]
    fn test_parse_from_iter_zero_job_heartbeat_interval() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_JOB_HEARTBEAT_INTERVAL", Some("0")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("zero GITFORGE_JOB_HEARTBEAT_INTERVAL should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_JOB_HEARTBEAT_INTERVAL"));
        assert!(err_contains(&err, "positive integer"));
    }

    #[test]
    fn test_parse_from_iter_invalid_job_heartbeat_interval() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_JOB_HEARTBEAT_INTERVAL", Some("soon")),
        ]);
        let result = RunnerConfig::parse_from_iter(vars);
        let err = result.expect_err("invalid GITFORGE_JOB_HEARTBEAT_INTERVAL should fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_JOB_HEARTBEAT_INTERVAL"));
    }

    // ── Whitespace-only values (empty after trim) ────────────────────────────

    #[test]
    fn test_parse_from_iter_whitespace_only_values() {
        let vars = env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_RUNNER_NAME", Some("   ")),
            ("GITFORGE_RUNNER_CAPACITY", Some("  ")),
            ("GITFORGE_HEARTBEAT_INTERVAL", Some("  ")),
            ("GITFORGE_FETCH_INTERVAL", Some("  ")),
            ("GITFORGE_SCHEDULER_TOKEN", Some("   ")),
        ]);
        let cfg = RunnerConfig::parse_from_iter(vars)
            .expect("whitespace-only values should be treated as absent");
        assert_eq!(cfg.name, "runner");
        assert_eq!(cfg.capacity, 2);
        assert_eq!(cfg.heartbeat_interval_secs, 30);
        assert_eq!(cfg.fetch_interval_secs, 5);
        assert!(cfg.scheduler_token.is_none());
    }

    // ── Ignored keys (no effect) ────────────────────────────────────────────

    #[test]
    fn test_parse_from_iter_ignores_unknown_keys() {
        let mut vars = env([("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781"))]);
        // Add arbitrary non-GITFORGE_ vars — they must be ignored without error
        vars.push(("HOME".to_string(), "/home/test".to_string()));
        vars.push(("PATH".to_string(), "/usr/bin".to_string()));
        vars.push((
            "GITFORGE_UNKNOWN_VAR".to_string(),
            "should be ignored".to_string(),
        ));
        let cfg = RunnerConfig::parse_from_iter(vars).expect("unknown keys should be ignored");
        assert_eq!(cfg.scheduler_url, "http://localhost:42781");
    }

    // ── Default() still works ───────────────────────────────────────────────

    #[test]
    fn test_default_returns_safe_defaults() {
        let cfg = RunnerConfig::default();
        assert_eq!(cfg.scheduler_url, "http://localhost:42781");
        assert_eq!(cfg.name, "runner");
        assert_eq!(cfg.runner_type, "docker");
        assert_eq!(cfg.capacity, 2);
        assert_eq!(cfg.heartbeat_interval_secs, 30);
        assert_eq!(cfg.fetch_interval_secs, 5);
        assert!(cfg.scheduler_token.is_none());
    }

    #[test]
    fn test_standalone_policy_defaults_to_fail_closed() {
        let cfg = RunnerConfig::parse_from_iter(env(vec![(
            "GITFORGE_SCHEDULER_URL",
            Some("http://localhost:42781"),
        )]))
        .unwrap();
        assert!(!cfg.allow_standalone, "standalone fallback must be opt-in");
    }

    #[test]
    fn test_standalone_policy_accepts_allow_and_deny() {
        for (raw, expected) in [
            ("allow", true),
            ("ALLOW", true),
            ("true", true),
            ("1", true),
            ("deny", false),
            ("false", false),
            ("0", false),
        ] {
            let cfg = RunnerConfig::parse_from_iter(vec![
                (
                    "GITFORGE_SCHEDULER_URL".to_string(),
                    "http://localhost:42781".to_string(),
                ),
                ("GITFORGE_RUNNER_STANDALONE".to_string(), raw.to_string()),
            ])
            .unwrap_or_else(|err| panic!("valid value {raw} rejected: {err}"));
            assert_eq!(cfg.allow_standalone, expected, "value {raw}");
        }
    }

    #[test]
    fn test_standalone_policy_rejects_unknown_values() {
        let err = RunnerConfig::parse_from_iter(vec![
            (
                "GITFORGE_SCHEDULER_URL".to_string(),
                "http://localhost:42781".to_string(),
            ),
            (
                "GITFORGE_RUNNER_STANDALONE".to_string(),
                "maybe".to_string(),
            ),
        ])
        .unwrap_err();
        assert!(
            err.to_string().contains("GITFORGE_RUNNER_STANDALONE"),
            "unexpected error: {err}"
        );
    }

    // ── GITFORGE_REGISTER_ATTEMPTS / GITFORGE_REGISTER_BACKOFF_SECS ─────────

    #[test]
    fn test_parse_registration_retry_defaults() {
        let cfg = RunnerConfig::parse_from_iter(env([(
            "GITFORGE_SCHEDULER_URL",
            Some("http://localhost:42781"),
        )]))
        .unwrap();
        assert_eq!(cfg.register_attempts, 6);
        assert_eq!(cfg.register_backoff_secs, 1);
    }

    #[test]
    fn test_parse_registration_retry_overrides() {
        let cfg = RunnerConfig::parse_from_iter(env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_REGISTER_ATTEMPTS", Some("10")),
            ("GITFORGE_REGISTER_BACKOFF_SECS", Some("4")),
        ]))
        .unwrap();
        assert_eq!(cfg.register_attempts, 10);
        assert_eq!(cfg.register_backoff_secs, 4);
    }

    #[test]
    fn test_parse_registration_attempts_rejects_zero_and_negative() {
        for bad in ["0", "-1"] {
            let err = RunnerConfig::parse_from_iter(env([
                ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
                ("GITFORGE_REGISTER_ATTEMPTS", Some(bad)),
            ]))
            .expect_err("non-positive attempts must fail");
            assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
            assert!(err_contains(&err, "GITFORGE_REGISTER_ATTEMPTS"), "{err}");
            assert!(err_contains(&err, "positive integer"), "{err}");
        }
    }

    #[test]
    fn test_parse_registration_attempts_rejects_non_numeric() {
        let err = RunnerConfig::parse_from_iter(env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_REGISTER_ATTEMPTS", Some("many")),
        ]))
        .expect_err("non-numeric attempts must fail");
        assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
        assert!(err_contains(&err, "GITFORGE_REGISTER_ATTEMPTS"), "{err}");
        assert!(err_contains(&err, "valid integer"), "{err}");
    }

    #[test]
    fn test_parse_registration_backoff_rejects_negative_and_non_numeric() {
        for (bad, needle) in [("-3", "must not be negative"), ("soon", "valid integer")] {
            let err = RunnerConfig::parse_from_iter(env([
                ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
                ("GITFORGE_REGISTER_BACKOFF_SECS", Some(bad)),
            ]))
            .expect_err("invalid backoff must fail");
            assert_eq!(err.kind, gitforge_common::ErrorKind::InvalidInput);
            assert!(
                err_contains(&err, "GITFORGE_REGISTER_BACKOFF_SECS"),
                "{err}"
            );
            assert!(err_contains(&err, needle), "value {bad}: {err}");
        }
    }

    #[test]
    fn test_parse_registration_backoff_allows_zero() {
        // Zero backoff is meaningful: it retries immediately and is what the
        // retry tests use to stay fast.
        let cfg = RunnerConfig::parse_from_iter(env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_REGISTER_BACKOFF_SECS", Some("0")),
        ]))
        .unwrap();
        assert_eq!(cfg.register_backoff_secs, 0);
    }

    #[test]
    fn test_parse_registration_blank_values_use_defaults() {
        let cfg = RunnerConfig::parse_from_iter(env([
            ("GITFORGE_SCHEDULER_URL", Some("http://localhost:42781")),
            ("GITFORGE_REGISTER_ATTEMPTS", Some("  ")),
            ("GITFORGE_REGISTER_BACKOFF_SECS", Some("  ")),
        ]))
        .unwrap();
        assert_eq!(cfg.register_attempts, 6);
        assert_eq!(cfg.register_backoff_secs, 1);
    }
}

/// Job assignment from scheduler
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobAssignment {
    /// Job ID
    pub job_id: String,
    /// Job name
    pub name: String,
    /// Pipeline run ID
    pub pipeline_run_id: String,
    /// Commands to execute
    pub commands: Vec<String>,
    #[serde(default = "default_job_image")]
    pub image: String,
    /// Working directory
    pub working_dir: Option<String>,
    /// Maximum seconds allowed for each command. Defaults for old scheduler
    /// responses are applied during deserialization.
    #[serde(default = "default_job_timeout_secs")]
    pub timeout_secs: u64,
    /// Environment variables injected into every step exec. Defaults to
    /// empty so assignments from a pre-env scheduler still decode.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Host mounts the job's container needs. Defaults to empty so
    /// assignments from a pre-mount scheduler still decode.
    #[serde(default)]
    pub volumes: Vec<VolumeSpec>,
    /// Failure-injection request (M10). Defaults to `None` so assignments
    /// from a pre-fault scheduler still decode.
    #[serde(default)]
    pub fault: Option<gitforge_common::Fault>,
    /// The lease the scheduler minted for this job. The scheduler requires
    /// it back on the claim request, so it has to survive the assignment
    /// decode. Defaults to `None` so assignments from a pre-lease scheduler
    /// still decode; the claim then falls back to the legacy body.
    #[serde(default)]
    pub lease_token: Option<String>,
}

fn default_job_timeout_secs() -> u64 {
    300
}

fn default_job_image() -> String {
    "rust:latest".to_string()
}

/// Runner agent that fetches and executes jobs
#[derive(Clone)]
pub struct RunnerAgent {
    config: RunnerConfig,
    client: Client,
    runner: Option<Runner>,
    #[allow(dead_code)]
    sandbox: Arc<DockerSandbox>,
    executor: Arc<JobExecutor>,
    is_running: Arc<RwLock<bool>>,
    reconciler_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    background_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    control_task_abort_handles: Arc<Mutex<Vec<AbortHandle>>>,
    /// Set when the scheduler has been unreachable for the loss threshold.
    /// `run` surfaces this as an error so the service supervisor can restart
    /// and re-register the runner instead of leaving it apparently healthy.
    scheduler_lost: Arc<AtomicBool>,
    /// Authoritative active-job set shared with the reconciler. The reconciler
    /// holds this registry's lock across its Docker calls so admission cannot
    /// interleave between the snapshot and a remove decision.
    active_jobs: ActiveJobRegistry,
}

impl RunnerAgent {
    /// Create a new runner agent
    pub async fn new(config: RunnerConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::internal(format!("failed to create HTTP client: {e}")))?;

        let sandbox = DockerSandbox::connect_required().await?;
        let executor = JobExecutor::new(pool_identity(&config)).await?;
        // Local admission bound: the runner enforces its own advertised
        // capacity even when a stale scheduler over-assigns.
        let local_capacity = usize::try_from(config.capacity).unwrap_or(0);

        Ok(Self {
            config,
            client,
            runner: None,
            sandbox: Arc::new(sandbox),
            executor: Arc::new(executor),
            is_running: Arc::new(RwLock::new(false)),
            reconciler_task: Arc::new(Mutex::new(None)),
            background_tasks: Arc::new(Mutex::new(Vec::new())),
            control_task_abort_handles: Arc::new(Mutex::new(Vec::new())),
            scheduler_lost: Arc::new(AtomicBool::new(false)),
            active_jobs: ActiveJobRegistry::with_capacity(local_capacity),
        })
    }

    /// Register with the scheduler via HTTP.
    ///
    /// An unreachable scheduler is retried with exponential backoff — a
    /// runner started alongside a restarting control plane (compose race)
    /// must tolerate a listener that is not up yet. Credential and policy
    /// rejections are never retried: a bad token or a refused registration
    /// does not heal by asking again.
    pub async fn register(&mut self) -> Result<RunnerId> {
        let mut runner = Runner::new(
            self.config.name.clone(),
            gitforge_db::models::RunnerType::Docker,
            self.config.capacity,
        );

        let register_url = format!("{}/runners", self.config.scheduler_url);
        let request = serde_json::json!({
            "name": runner.name,
            "type": runner.runner_type,
            "capacity": runner.capacity,
            "capabilities": self.config.capabilities,
            "labels": self.config.labels,
            "storage_domain": self.config.storage_domain,
        });

        let attempts = self.config.register_attempts.max(1);
        let mut backoff = self.config.register_backoff_secs;

        for attempt in 1..=attempts {
            let mut register_request = self.client.post(&register_url).json(&request);
            // Registration authenticates with the dedicated registration
            // token; the scheduler job token is the fallback so a deployment
            // with one shared secret keeps working.
            let registration_token = self
                .config
                .registration_token
                .as_deref()
                .or(self.config.scheduler_token.as_deref());
            if let Some(token) = registration_token {
                register_request = register_request.bearer_auth(token);
            }
            match register_request.send().await {
                Ok(response) if response.status().is_success() => {
                    if let Ok(payload) = response.json::<serde_json::Value>().await {
                        if let Some(id) = payload["id"]
                            .as_str()
                            .and_then(|value| uuid::Uuid::parse_str(value).ok())
                        {
                            runner.id = RunnerId::from(id);
                        }
                    }
                    tracing::info!("registered runner {} with scheduler", runner.id);
                    self.runner = Some(runner.clone());
                    return Ok(runner.id);
                }
                Ok(response) => {
                    let status = response.status();
                    // Credentials do not heal by retrying.
                    if status == reqwest::StatusCode::UNAUTHORIZED
                        || status == reqwest::StatusCode::FORBIDDEN
                    {
                        return Err(Error::internal(format!(
                            "scheduler authentication rejected registration: {status}"
                        )));
                    }
                    // SERVICE_UNAVAILABLE means the scheduler is not ready to
                    // answer, which is exactly the transient case.
                    if status == reqwest::StatusCode::SERVICE_UNAVAILABLE && attempt < attempts {
                        tracing::warn!(
                            attempt,
                            attempts,
                            retry_in_secs = backoff,
                            %status,
                            "scheduler not ready; retrying registration"
                        );
                        wait_registration_backoff(&mut backoff).await;
                        continue;
                    }
                    if !self.config.allow_standalone {
                        return Err(Error::internal(format!(
                            "scheduler rejected registration with status {status}; \
                             refusing to run standalone (set GITFORGE_RUNNER_STANDALONE=allow \
                             to override)"
                        )));
                    }
                    tracing::warn!(
                        "scheduler returned {status} for registration, running in standalone mode"
                    );
                    break;
                }
                Err(error) => {
                    if attempt == attempts {
                        if !self.config.allow_standalone {
                            return Err(Error::internal(format!(
                                "failed to register with scheduler after {attempt} attempts: \
                                 {error}; refusing to run standalone \
                                 (set GITFORGE_RUNNER_STANDALONE=allow to override)"
                            )));
                        }
                        tracing::warn!(
                            "failed to register with scheduler after {attempt} attempts: {error}. \
                             Running in standalone mode."
                        );
                        break;
                    }
                    tracing::warn!(
                        attempt,
                        attempts,
                        retry_in_secs = backoff,
                        %error,
                        "scheduler unreachable; retrying registration"
                    );
                    wait_registration_backoff(&mut backoff).await;
                }
            }
        }

        self.runner = Some(runner.clone());
        Ok(runner.id)
    }

    /// Start the runner agent loop
    pub async fn run(&self) -> Result<()> {
        *self.is_running.write().await = true;

        let runner = self
            .runner
            .as_ref()
            .ok_or_else(|| Error::internal("runner not registered"))?;

        let runner_id = runner.id;
        tracing::info!("runner {} starting", runner_id);

        // Scheduler pause state, refreshed from every heartbeat response.
        // The fetch loop stops claiming new work while paused; running jobs
        // are left to finish rather than killed.
        let admission_paused = Arc::new(AtomicBool::new(false));

        // Start heartbeat loop
        let heartbeat_runner_id = runner_id;
        let heartbeat_interval = self.config.heartbeat_interval_secs;
        let heartbeat_client = self.client.clone();
        let heartbeat_url = self.config.scheduler_url.clone();
        let heartbeat_token = self.config.scheduler_token.clone();
        let is_running = self.is_running.clone();
        let scheduler_lost = self.scheduler_lost.clone();
        let heartbeat_paused = admission_paused.clone();
        let heartbeat_active_jobs = self.active_jobs.clone();
        let heartbeat_sandbox = self.sandbox.clone();
        let heartbeat_handle = tokio::spawn(async move {
            let mut ticker = interval(Duration::from_secs(heartbeat_interval));
            let mut guard = HeartbeatGuard::default();
            // Drain attestation: the scheduler answers each beat with its
            // pause generation, and a paused runner reports the work it still
            // holds on a following beat. The ack is kept until the scheduler
            // confirms it, so a lost request is retried.
            let mut pending_drain_ack: Option<serde_json::Value> = None;
            loop {
                ticker.tick().await;
                if !*is_running.read().await {
                    tracing::debug!("heartbeat loop stopping");
                    break;
                }
                tracing::debug!("runner {} sending heartbeat", heartbeat_runner_id);
                let url = format!("{heartbeat_url}/runners/{heartbeat_runner_id}/heartbeat");
                let mut heartbeat_request = heartbeat_client.post(&url);
                if let Some(token) = &heartbeat_token {
                    heartbeat_request = heartbeat_request.bearer_auth(token);
                }
                if let Some(ack) = pending_drain_ack.clone() {
                    heartbeat_request =
                        heartbeat_request.json(&serde_json::json!({ "drain_ack": ack }));
                }
                let outcome = match heartbeat_request.send().await {
                    Ok(response) => {
                        let status = response.status();
                        if status.is_success() {
                            // The scheduler reports its pause state on every
                            // beat. Honor it before claiming more work; a
                            // failed parse leaves the previous state.
                            if let Ok(body) = response.json::<serde_json::Value>().await {
                                let paused = body
                                    .get("paused")
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                heartbeat_paused.store(paused, Ordering::SeqCst);
                                if paused {
                                    let generation = body
                                        .get("pause_generation")
                                        .and_then(serde_json::Value::as_i64)
                                        .unwrap_or(0);
                                    let accepted = body
                                        .get("drain_ack_accepted")
                                        .and_then(serde_json::Value::as_bool)
                                        == Some(true);
                                    let pending_generation = pending_drain_ack
                                        .as_ref()
                                        .and_then(|ack| ack.get("generation"))
                                        .and_then(serde_json::Value::as_i64);
                                    if accepted {
                                        pending_drain_ack = None;
                                    } else if pending_generation != Some(generation) {
                                        let active_job_ids: Vec<String> = heartbeat_active_jobs
                                            .snapshot()
                                            .await
                                            .to_set()
                                            .into_iter()
                                            .collect();
                                        match heartbeat_sandbox
                                            .owned_container_ids(&active_job_ids)
                                            .await
                                        {
                                            Ok(owned_container_ids) => {
                                                pending_drain_ack = Some(serde_json::json!({
                                                    "generation": generation,
                                                    "active_job_ids": active_job_ids,
                                                    "owned_container_ids": owned_container_ids,
                                                }));
                                            }
                                            Err(error) => tracing::warn!(
                                                %error,
                                                "drain acknowledgement deferred: cannot enumerate owned containers"
                                            ),
                                        }
                                    }
                                } else {
                                    // Resumed: nothing left to attest.
                                    pending_drain_ack = None;
                                }
                            }
                            HeartbeatOutcome::Delivered
                        } else if matches!(status.as_u16(), 401 | 403 | 404) {
                            HeartbeatOutcome::IdentityRejected(status.as_u16())
                        } else {
                            HeartbeatOutcome::Unreachable(Some(status.as_u16()))
                        }
                    }
                    Err(_) => HeartbeatOutcome::Unreachable(None),
                };
                let failed = !matches!(outcome, HeartbeatOutcome::Delivered);
                match guard.observe(outcome) {
                    HeartbeatAction::Continue => {
                        if failed {
                            tracing::trace!(
                                "heartbeat failed; runner stays up ({})",
                                guard.describe()
                            );
                        }
                    }
                    HeartbeatAction::StopForReRegistration => {
                        tracing::error!(
                            rejections = guard.identity_rejections,
                            "scheduler rejected runner identity; stopping for re-registration"
                        );
                        scheduler_lost.store(true, Ordering::SeqCst);
                        *is_running.write().await = false;
                        break;
                    }
                }
            }
        });
        self.control_task_abort_handles
            .lock()
            .await
            .push(heartbeat_handle.abort_handle());
        self.background_tasks.lock().await.push(heartbeat_handle);

        let active_jobs = self.active_jobs.clone();

        // Spawn the abandoned-container reconciler: one pass at startup
        // (covers a supervisor interruption/restart) plus a bounded
        // periodic schedule. Startup behavior is census-only unless the
        // service explicitly enables deletion via GITFORGE_RECONCILE_DELETE.
        self.spawn_reconciler(active_jobs.clone()).await;

        // Spawn the warm-pool reaper: it reclaims the pooled containers a
        // previous runner process left behind when it died or restarted.
        // The pool lives only in memory, so its containers outlive the
        // process that made them and nothing else in the tree can reach
        // them (GF-17).
        self.spawn_pool_reaper().await;

        // Start job fetch loop
        let fetch_interval = self.config.fetch_interval_secs;
        let fetch_client = self.client.clone();
        let fetch_url = self.config.scheduler_url.clone();
        let fetch_runner_id = runner_id;
        let fetch_token = self.config.scheduler_token.clone();
        let job_heartbeat_interval = self.config.job_heartbeat_interval_secs;
        let is_running = self.is_running.clone();
        let executor = self.executor.clone();
        let active_jobs_for_loop = active_jobs.clone();
        let fetch_paused = admission_paused.clone();
        let background_tasks = self.background_tasks.clone();
        let fetch_handle = tokio::spawn(async move {
            let mut ticker = interval(Duration::from_secs(fetch_interval));
            loop {
                ticker.tick().await;
                if !*is_running.read().await {
                    tracing::debug!("job fetch loop stopping");
                    break;
                }
                tracing::debug!("runner checking for jobs...");

                let jobs_url = format!("{fetch_url}/jobs/pending?runner_id={fetch_runner_id}");
                let mut fetch_request = fetch_client.get(&jobs_url);
                if let Some(token) = &fetch_token {
                    fetch_request = fetch_request.bearer_auth(token);
                }
                match fetch_request.send().await {
                    Ok(response) => {
                        if response.status().is_success() {
                            if let Ok(jobs) = response.json::<Vec<JobAssignment>>().await {
                                if fetch_paused.load(Ordering::SeqCst) {
                                    tracing::debug!(
                                        "runner paused by scheduler; not claiming new jobs"
                                    );
                                    continue;
                                }
                                for job in jobs {
                                    if active_jobs_for_loop.is_at_capacity().await {
                                        tracing::debug!(
                                            "runner at local capacity; leaving remaining assignments for a later poll"
                                        );
                                        break;
                                    }
                                    tracing::debug!(
                                        "received job assignment: {} ({})",
                                        job.name,
                                        job.job_id
                                    );
                                    // Do not claim a job that this process is
                                    // already executing. Claiming first would
                                    // rotate the durable lease and fence the
                                    // original execution, causing its live-log
                                    // and completion requests to return 409.
                                    if active_jobs_for_loop.is_active(&job.job_id).await {
                                        tracing::debug!(
                                            "job {} is already executing locally; ignoring duplicate assignment",
                                            job.job_id
                                        );
                                        continue;
                                    }
                                    let Some(lease_token) = Self::claim_job(
                                        &fetch_client,
                                        &fetch_url,
                                        &job.job_id,
                                        fetch_runner_id,
                                        fetch_token.as_deref(),
                                        job.lease_token.as_deref(),
                                    )
                                    .await
                                    else {
                                        tracing::warn!("unable to claim job {}", job.job_id);
                                        continue;
                                    };
                                    if !active_jobs_for_loop.try_claim(&job.job_id).await {
                                        tracing::warn!("job {} is already executing locally; skipping duplicate assignment", job.job_id);
                                        continue;
                                    }
                                    tracing::info!(
                                        "accepted job assignment: {} ({})",
                                        job.name,
                                        job.job_id
                                    );
                                    // Execute concurrently so the fetch loop
                                    // remains responsive and cancellation can
                                    // be observed while the sandbox runs.
                                    let executor = executor.clone();
                                    let client = fetch_client.clone();
                                    let url = fetch_url.clone();
                                    let token = fetch_token.clone();
                                    let active_jobs = active_jobs_for_loop.clone();
                                    let active_job_id = job.job_id.clone();
                                    let job_handle = tokio::spawn(async move {
                                        let channel = JobChannel {
                                            client: &client,
                                            scheduler_url: &url,
                                            scheduler_token: token.as_deref(),
                                            job_heartbeat_interval_secs: job_heartbeat_interval,
                                        };
                                        Self::execute_job(
                                            &executor,
                                            &job,
                                            &channel,
                                            fetch_runner_id,
                                            &lease_token,
                                        )
                                        .await;
                                        active_jobs.release(&active_job_id).await;
                                    });
                                    background_tasks.lock().await.push(job_handle);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::trace!("job fetch failed: {}", e);
                    }
                }
            }
        });
        self.control_task_abort_handles
            .lock()
            .await
            .push(fetch_handle.abort_handle());
        self.background_tasks.lock().await.push(fetch_handle);

        // Keep running until stopped
        while *self.is_running.read().await {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        if self.scheduler_lost.load(Ordering::SeqCst) {
            return Err(Error::internal(
                "runner lost contact with the scheduler and stopped for re-registration",
            ));
        }

        Ok(())
    }

    /// Spawn the background warm-pool reaper loop.
    ///
    /// The reaper owns the pool's orphans: containers that carry this
    /// pool's owner label but a generation from a process that is gone.
    /// It never touches the current process's own pool, and it never
    /// touches a container whose creating process is still alive.
    async fn spawn_pool_reaper(&self) {
        let identity = self.executor.pool_identity().clone();
        let policy = PoolPolicy {
            ttl: crate::executor::pool_ttl(),
            ..PoolPolicy::default()
        };
        let interval_secs = match std::env::var("GITFORGE_POOL_REAP_INTERVAL_SECS") {
            Ok(raw) => match raw.trim().parse::<u64>() {
                Ok(secs) if secs > 0 => secs,
                _ => {
                    tracing::warn!(
                        "GITFORGE_POOL_REAP_INTERVAL_SECS is not a positive number of seconds; using the default"
                    );
                    300
                }
            },
            Err(_) => 300,
        };
        let handle = tokio::spawn(run_pool_reaper_loop(identity, policy, interval_secs));
        self.background_tasks.lock().await.push(handle);
    }

    /// Spawn the background abandoned-container reconciler loop.
    ///
    /// Env policy (documented defaults keep startup safe):
    /// - `GITFORGE_RECONCILE_DELETE`: `1`/`true` enables removal; anything
    ///   else keeps the reconciler census-only (default).
    /// - `GITFORGE_RECONCILE_GRACE_SECS`: minimum non-running age before a
    ///   candidate is eligible (default 3600; must be positive).
    /// - `GITFORGE_RECONCILE_INTERVAL_SECS`: periodic pass interval
    ///   (default 300).
    /// - `GITFORGE_RECONCILE_RECEIPT`: optional path for a JSON receipt.
    ///
    /// Every pass correlates against the authoritative local active-job
    /// set, so a container belonging to a job this runner is executing is
    /// always retained. A policy failure is logged and the loop is not
    /// started: the reconciler must never guess.
    async fn spawn_reconciler(&self, active_jobs: ActiveJobRegistry) {
        let mut config = match load_reconciler_config_from_env() {
            Ok(config) => config,
            Err(error) => {
                tracing::error!(%error, "abandoned-container reconciler NOT started");
                return;
            }
        };
        config.store = self.store_lookup();
        let handle = tokio::spawn(run_reconciler_loop(active_jobs, config));
        *self.reconciler_task.lock().await = Some(handle);
    }

    /// The store lookup the reconciler uses: the scheduler's bulk
    /// job-existence endpoint, reached with the credential the runner
    /// already presents for every other scheduler call.
    ///
    /// Absent when the runner has no scheduler credential: the
    /// store-backed rule then has no store to consult and retains every
    /// container it could have reached.
    fn store_lookup(&self) -> Option<StoreLookup> {
        let token = self.config.scheduler_token.as_deref()?;
        if token.is_empty() {
            return None;
        }
        Some(StoreLookup {
            scheduler_url: self.config.scheduler_url.clone(),
            scheduler_token: Arc::from(token),
        })
    }

    /// Stop the runner agent
    /// If force is true, cancel all running jobs immediately.
    /// Otherwise, wait for jobs to complete gracefully.
    pub async fn stop(&self, force: bool) {
        let _ = self.stop_with_timeout(force, Duration::from_secs(30)).await;
    }

    /// Stop the runner and bound how long shutdown may wait for owned tasks.
    ///
    /// Returns `true` only when every owned task settled before the deadline.
    /// Remaining tasks are explicitly aborted and awaited on timeout.
    pub async fn stop_with_timeout(&self, force: bool, timeout: Duration) -> bool {
        *self.is_running.write().await = false;

        if let Some(handle) = self.reconciler_task.lock().await.take() {
            handle.abort();
            let _ = handle.await;
            tracing::debug!("abandoned-container reconciler stopped");
        }

        if force {
            tracing::info!("force stopping - cancelling all active jobs");
            self.executor.cancel_all_jobs().await;
        }

        self.abort_control_tasks().await;
        let settled = self.join_background_tasks_until(timeout).await;

        let runner_id = self.runner.as_ref().map_or_default(|r| r.id.to_string());
        tracing::info!(runner_id = %runner_id, settled, "runner stopped");
        settled
    }

    async fn abort_control_tasks(&self) {
        let handles = {
            let mut owned = self.control_task_abort_handles.lock().await;
            std::mem::take(&mut *owned)
        };
        for handle in handles {
            handle.abort();
        }
    }

    /// Join every owned task until the monotonic deadline. If the deadline is
    /// reached, abort and await every remaining task before returning.
    async fn join_background_tasks_until(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut handles = {
            let mut owned = self.background_tasks.lock().await;
            std::mem::take(&mut *owned)
        };
        while let Some(mut handle) = handles.pop() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                handle.abort();
                let _ = handle.await;
                for pending in handles {
                    pending.abort();
                    let _ = pending.await;
                }
                return false;
            }
            tokio::select! {
                result = &mut handle => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "owned runner task failed during shutdown");
                    }
                }
                () = tokio::time::sleep(remaining) => {
                    handle.abort();
                    let _ = handle.await;
                    for pending in handles {
                        pending.abort();
                        let _ = pending.await;
                    }
                    return false;
                }
            }
        }
        true
    }

    /// Wait for all active jobs to complete within the given timeout
    pub async fn wait_for_jobs_complete(&self, timeout_duration: tokio::time::Duration) -> bool {
        self.executor.wait_for_jobs_complete(timeout_duration).await
    }

    /// Check if agent is running
    pub async fn is_running(&self) -> bool {
        *self.is_running.read().await
    }

    /// Execute a job assignment
    async fn claim_job(
        client: &Client,
        scheduler_url: &str,
        job_id: &str,
        runner_id: RunnerId,
        scheduler_token: Option<&str>,
        lease_token: Option<&str>,
    ) -> Option<String> {
        let url = format!("{scheduler_url}/jobs/{job_id}/claim");
        // The scheduler compares the claimed lease against the one it
        // minted for the job. A scheduler that predates the lease contract
        // issues no lease, and the claim falls back to the legacy body.
        let mut body = serde_json::json!({"runner_id": runner_id.to_string()});
        if let Some(lease) = lease_token {
            body["lease_token"] = serde_json::Value::String(lease.to_owned());
        }
        let mut request = client.post(url).json(&body);
        if let Some(token) = scheduler_token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response
            .json::<serde_json::Value>()
            .await
            .ok()?
            .get("lease_token")
            .and_then(|token| token.as_str())
            .map(ToOwned::to_owned)
    }

    /// Execute a job assignment
    async fn execute_job(
        executor: &Arc<JobExecutor>,
        assignment: &JobAssignment,
        channel: &JobChannel<'_>,
        runner_id: RunnerId,
        lease_token: &str,
    ) {
        let JobChannel {
            client,
            scheduler_url,
            scheduler_token,
            job_heartbeat_interval_secs,
        } = *channel;
        let job_id = match uuid::Uuid::parse_str(&assignment.job_id) {
            Ok(id) => JobId::from(id),
            Err(_) => {
                tracing::error!("invalid job_id: {}", assignment.job_id);
                return;
            }
        };

        // Convert assignment to ExecutableJob
        let pipeline_run_id = uuid::Uuid::parse_str(&assignment.pipeline_run_id)
            .map_or_else(|_| PipelineRunId::new(), PipelineRunId::from);

        let executable = ExecutableJob {
            job_id,
            pipeline_run_id,
            repository_id: None,
            base_sha: None,
            image: assignment.image.clone(),
            steps: assignment
                .commands
                .iter()
                .map(|cmd| JobStep {
                    name: "run".to_string(),
                    run: cmd.clone(),
                    env: None,
                    working_directory: assignment.working_dir.clone(),
                })
                .collect(),
            env: assignment.env.clone(),
            volumes: assignment.volumes.clone(),
            working_dir: assignment.working_dir.clone(),
            timeout_secs: assignment.timeout_secs.clamp(5, 24 * 60 * 60),
            fault: assignment.fault,
        };

        tracing::info!("executing job {} in container", assignment.job_id);

        let started_url = format!("{}/jobs/{}/started", scheduler_url, assignment.job_id);
        let mut started_request = client.post(&started_url).json(&serde_json::json!({
            "runner_id": runner_id.to_string(),
            "lease_token": lease_token,
        }));
        if let Some(token) = scheduler_token {
            started_request = started_request.bearer_auth(token);
        }
        let started = match started_request.send().await {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    true
                } else {
                    let body = response.text().await.unwrap_or_default();
                    tracing::error!(
                        job_id = %assignment.job_id,
                        %status,
                        response = %body,
                        "failed to mark job started"
                    );
                    false
                }
            }
            Err(error) => {
                tracing::error!(
                    job_id = %assignment.job_id,
                    error = %error,
                    "failed to reach scheduler while marking job started"
                );
                false
            }
        };
        if !started {
            return;
        }

        // Set when the scheduler says the job's durable outcome was already
        // decided while this execution was still running: an operator
        // cancellation, or restart recovery failing the in-flight row. The
        // lease is gone in both cases, so post-execution reporting can only
        // produce rejected requests.
        let orphaned = Arc::new(AtomicBool::new(false));
        let cancellation_executor = executor.clone();
        let cancellation_watch = tokio::spawn(run_cancellation_watch(
            CancellationWatchConfig {
                client: client.clone(),
                scheduler_url: scheduler_url.to_string(),
                job_id: assignment.job_id.clone(),
                token: scheduler_token.map(ToOwned::to_owned),
                orphaned: orphaned.clone(),
            },
            Duration::from_secs(1),
            move |job_id| {
                let executor = cancellation_executor.clone();
                async move { executor.cancel(&job_id).await }
            },
        ));

        // Per-job liveness proof (#243): renew the job's fence grace while
        // this execution is driven. The scheduler fences a running job only
        // after THIS channel goes quiet for the whole grace window, so a
        // starved runner-global heartbeat can no longer fail a healthy build.
        let job_heartbeat_watch = tokio::spawn(run_job_lease_heartbeat(
            client.clone(),
            scheduler_url.to_string(),
            assignment.job_id.clone(),
            runner_id,
            lease_token.to_string(),
            scheduler_token.map(ToOwned::to_owned),
            Duration::from_secs(job_heartbeat_interval_secs.max(1)),
        ));

        // Execute the job. Output is sent to the scheduler while the sandbox
        // is running; the bounded sink applies network backpressure and never
        // changes the job's success result if observability is degraded.
        let live_logs = Arc::new(LiveLogSink::new(
            client,
            scheduler_url,
            &assignment.job_id,
            runner_id,
            lease_token,
            scheduler_token,
        ));
        let result = executor
            .execute_with_output(executable, Some(live_logs.clone()))
            .await;
        cancellation_watch.abort();
        job_heartbeat_watch.abort();

        tracing::info!(
            "job {} completed: success={}, exit_code={}",
            assignment.job_id,
            result.success,
            result.exit_code
        );

        if orphaned.load(std::sync::atomic::Ordering::Relaxed) {
            // The scheduler finalized this job while we were executing it
            // (operator cancellation, or restart recovery re-queuing the
            // row and failing the in-flight execution). The lease no longer
            // exists, so log chunks, artifacts, and a completion POST would
            // all be rejected 409; stop here instead of writing noise.
            tracing::warn!(
                job_id = %assignment.job_id,
                "job outcome was decided by the scheduler mid-execution; \
                 skipping log, artifact, and completion reporting"
            );
            return;
        }

        let protocol = RunnerProtocol {
            client,
            scheduler_url,
            job_id: &assignment.job_id,
            runner_id,
            lease_token,
            scheduler_token,
        };
        if !live_logs.sent_any() || live_logs.failed() {
            // Nothing — or not everything — reached the scheduler live, so
            // re-upload the full step output while the lease is still valid.
            // Chunks append by sequence; a degraded stream may duplicate the
            // prefix it did deliver, which beats a silently truncated log.
            if let Err(error) = report_log_chunks(&protocol, &result.step_results).await {
                tracing::warn!(%error, job_id = %assignment.job_id, "failed to stream job logs");
            }
        }

        let uploaded_artifacts = match report_artifacts(
            &protocol,
            result.workspace_path.as_deref(),
            &result.artifacts,
        )
        .await
        {
            Ok(artifacts) => artifacts,
            Err(error) => {
                tracing::warn!(%error, job_id = %assignment.job_id, "failed to upload job artifacts");
                result
                    .artifacts
                    .iter()
                    .filter_map(|artifact| serde_json::to_value(artifact).ok())
                    .collect()
            }
        };

        // Report completion to scheduler with full results
        let complete_url = format!("{}/jobs/{}/complete", scheduler_url, assignment.job_id);

        // Build step results for reporting
        let step_results_json: Vec<serde_json::Value> = result
            .step_results
            .iter()
            .map(|sr| {
                serde_json::json!({
                    "exit_code": sr.exit_code,
                    // Output is already streamed to the durable log ledger.
                    // Keep the completion receipt bounded so a scanner that
                    // emits megabytes cannot make the completion request fail
                    // and leave the assignment eligible for re-execution.
                    "stdout": bounded_receipt_text(&sr.stdout),
                    "stderr": bounded_receipt_text(&sr.stderr),
                })
            })
            .collect();

        let mut complete_request = serde_json::json!({
            "contract_version": "harness.job.v1",
            "runner_id": runner_id.to_string(),
            "lease_token": lease_token,
            "success": result.success,
            "exit_code": result.exit_code,
            "error": result.error,
            "step_results": step_results_json,
            "artifacts": uploaded_artifacts,
        });
        // The backend, not the commit, failed this job: say so explicitly
        // so the durable row lands as infrastructure_failure (R6.3), not as
        // a code failure. The scheduler already accepts `timed_out`; the
        // runner used to grade its own deadline kill as `failed`, which the
        // durable watchdog then could not distinguish from a real red X.
        // Omitted for ordinary outcomes; the scheduler's default mapping
        // keeps the wire contract backward compatible.
        if result.infrastructure_failure {
            complete_request["outcome"] = serde_json::json!("infrastructure_failure");
        } else if result.timed_out {
            complete_request["outcome"] = serde_json::json!("timed_out");
        }

        let mut complete_request_builder = client.post(&complete_url).json(&complete_request);
        if let Some(token) = scheduler_token {
            complete_request_builder = complete_request_builder.bearer_auth(token);
        }
        match complete_request_builder.send().await {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                tracing::error!(
                    job_id = %assignment.job_id,
                    runner_id = %runner_id,
                    status = %status,
                    response_body = %body,
                    "scheduler rejected job completion"
                );
            }
            Err(error) => tracing::error!("failed to report job completion: {}", error),
        }
    }
}

/// Probe configuration for the per-job cancellation watch. Pulled out of
/// `execute_assignment` so the decided-outcome lifecycle can be exercised in
/// tests against a scripted scheduler.
pub(crate) struct CancellationWatchConfig {
    pub client: Client,
    pub scheduler_url: String,
    pub job_id: String,
    pub token: Option<String>,
    pub orphaned: Arc<AtomicBool>,
}

/// Scheduler contact details for one job execution. Grouped so the spawned
/// execution takes its scheduler identity in one argument instead of a
/// growing parameter list.
#[derive(Debug, Clone, Copy)]
struct JobChannel<'a> {
    client: &'a Client,
    scheduler_url: &'a str,
    scheduler_token: Option<&'a str>,
    /// Per-job lease-heartbeat cadence (#243).
    job_heartbeat_interval_secs: u64,
}

/// Background loop body for the cancellation watch. Extracted from
/// `execute_assignment` so the probe→stop lifecycle can be exercised in
/// tests without a real sandbox.
///
/// The scheduler owns the durable outcome: an operator cancellation and a
/// restart-recovery failure both surface here as `cancelled: true`, because
/// in both cases the lease is gone and finishing the execution can only
/// produce requests the scheduler rejects. Three consecutive probe failures
/// also stop the sandbox — a scheduler that cannot be asked about the job
/// must not leave it running unobserved — but do not mark the execution
/// orphaned, since the outcome is unknown rather than decided.
pub(crate) async fn run_cancellation_watch<S, Fut>(
    config: CancellationWatchConfig,
    probe_interval: Duration,
    stop_sandbox: S,
) where
    S: Fn(JobId) -> Fut,
    Fut: std::future::Future<Output = Result<()>> + Send,
{
    let CancellationWatchConfig {
        client,
        scheduler_url,
        job_id,
        token,
        orphaned,
    } = config;
    let endpoint = format!("{scheduler_url}/jobs/{job_id}/cancelled");
    let mut probe_failures = 0u8;
    loop {
        tokio::time::sleep(probe_interval).await;
        let mut request = client.get(&endpoint);
        if let Some(token) = &token {
            request = request.bearer_auth(token);
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => {
                probe_failures = 0;
                let cancelled = response
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|payload| payload["cancelled"].as_bool())
                    .unwrap_or(false);
                if cancelled {
                    orphaned.store(true, Ordering::Relaxed);
                    if let Ok(uuid) = uuid::Uuid::parse_str(&job_id) {
                        let job_id = JobId::from(uuid);
                        if let Err(error) = stop_sandbox(job_id).await {
                            tracing::warn!(%error, %job_id, "failed to destroy cancelled sandbox");
                        }
                    }
                    break;
                }
            }
            Ok(response) => {
                probe_failures = probe_failures.saturating_add(1);
                tracing::warn!(status = %response.status(), attempt = probe_failures, "job cancellation probe rejected");
            }
            Err(error) => {
                probe_failures = probe_failures.saturating_add(1);
                tracing::warn!(%error, attempt = probe_failures, "job cancellation probe failed");
            }
        }
        if probe_failures >= 3 {
            tracing::error!(
                "cancellation probe unavailable repeatedly; stopping local job sandbox"
            );
            if let Ok(uuid) = uuid::Uuid::parse_str(&job_id) {
                let _ = stop_sandbox(JobId::from(uuid)).await;
            }
            break;
        }
    }
}

/// Background loop body for the per-job lease heartbeat (issue #243).
/// Extracted from `execute_job` so the renew→reject lifecycle can be
/// exercised in tests without a real sandbox.
///
/// Each accepted beat is the scheduler's proof this execution is alive; the
/// scheduler fences a running job only after this channel goes quiet for the
/// full fence-grace window. A `409` means the durable lease was rotated or
/// revoked (duplicate claim, operator cancellation, restart fencing) — the
/// execution is already decided, so stop renewing. Transport failures are
/// logged and retried on the next tick: the grace window tolerates missed
/// beats, and this loop must never be the reason a healthy build fails.
pub(crate) async fn run_job_lease_heartbeat(
    client: Client,
    scheduler_url: String,
    job_id: String,
    runner_id: RunnerId,
    lease_token: String,
    token: Option<String>,
    beat_interval: Duration,
) {
    let endpoint = format!("{scheduler_url}/jobs/{job_id}/heartbeat");
    let mut ticker = interval(beat_interval);
    loop {
        ticker.tick().await;
        let mut request = client.post(&endpoint).json(&serde_json::json!({
            "runner_id": runner_id.to_string(),
            "lease_token": lease_token,
        }));
        if let Some(token) = &token {
            request = request.bearer_auth(token);
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => {}
            Ok(response) if response.status() == reqwest::StatusCode::CONFLICT => {
                tracing::warn!(
                    job_id = %job_id,
                    "job lease rejected; stopping job heartbeat"
                );
                break;
            }
            Ok(response) => {
                tracing::warn!(
                    status = %response.status(),
                    job_id = %job_id,
                    "job lease heartbeat rejected"
                );
            }
            Err(error) => {
                tracing::warn!(%error, job_id = %job_id, "job lease heartbeat failed");
            }
        }
    }
}

/// Resolved configuration for the reconciler background loop. Pulled out of
/// `spawn_reconciler` so it is fully unit-testable without touching the
/// process environment.
#[derive(Debug, Clone)]
pub(crate) struct ReconcilerLoopConfig {
    policy: ReconcilerPolicy,
    interval: Duration,
    receipt_path: Option<PathBuf>,
    /// Where to ask the store about job ids, and with what credential.
    /// Absent means the store-backed rule has no store to consult and
    /// retains every container it could have reached.
    store: Option<StoreLookup>,
}

/// The store lookup the reconciler uses: the scheduler's bulk
/// job-existence endpoint.
///
/// The scheduler owns the authoritative store, so the runner asks it
/// rather than reading the database itself.
#[derive(Clone)]
pub(crate) struct StoreLookup {
    scheduler_url: String,
    scheduler_token: Arc<str>,
}

/// The credential is redacted: a derived `Debug` would put the bearer
/// token into every log line that formats a loop config.
impl fmt::Debug for StoreLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreLookup")
            .field("scheduler_url", &self.scheduler_url)
            .field("scheduler_token", &"<redacted>")
            .finish()
    }
}

/// Outcome of a single receipt write. Used by tests and the production loop
/// to record the result of each persistence attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReceiptWriteOutcome {
    Written,
    WriteFailed(String),
    RenameFailed(String),
    SerializeFailed(String),
}

/// Read the reconciler env-var configuration and validate it.
fn load_reconciler_config_from_env() -> std::result::Result<ReconcilerLoopConfig, String> {
    let deletion_enabled = std::env::var("GITFORGE_RECONCILE_DELETE")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let grace_secs: u64 = std::env::var("GITFORGE_RECONCILE_GRACE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600);
    let interval_secs: u64 = std::env::var("GITFORGE_RECONCILE_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    // The store-backed legacy-orphan rule is armed explicitly: a
    // reconciler that removes a running container on the strength of a
    // store lookup must be a decision somebody took, not a default.
    let orphan_reclaim_enabled = std::env::var("GITFORGE_RECONCILE_ORPHANS")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let orphan_ttl_secs: u64 = std::env::var("GITFORGE_RECONCILE_ORPHAN_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600);
    let receipt_path = match std::env::var("GITFORGE_RECONCILE_RECEIPT") {
        Ok(raw) => match validate_reconciler_receipt_path(&raw) {
            Ok(path) => Some(path),
            Err(error) => {
                return Err(format!("invalid receipt path: {error}"));
            }
        },
        Err(_) => None,
    };

    if deletion_enabled && receipt_path.is_none() {
        return Err("deletion requires a receipt path".to_string());
    }

    let policy = ReconcilerPolicy {
        deletion_enabled,
        grace: Duration::from_secs(grace_secs),
        orphan_reclaim_enabled,
        orphan_ttl: Duration::from_secs(orphan_ttl_secs),
        ..ReconcilerPolicy::default()
    };
    policy
        .validate()
        .map_err(|e| format!("policy validation failed: {e}"))?;
    Ok(ReconcilerLoopConfig {
        policy,
        interval: Duration::from_secs(interval_secs.max(30)),
        receipt_path,
        store: None,
    })
}

/// Persist a reconcile receipt atomically: write to `<path>.tmp` then rename
/// onto the configured destination. Failures are observable — every error
/// path is returned as [`ReceiptWriteOutcome`] so callers can log and tests
/// can assert.
pub(crate) async fn write_reconciler_receipt(
    report: &ReconcileReport,
    path: &Path,
) -> ReceiptWriteOutcome {
    let json = match serde_json::to_string_pretty(report) {
        Ok(json) => json,
        Err(error) => return ReceiptWriteOutcome::SerializeFailed(error.to_string()),
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(error) = fs::write(&tmp, json).await {
        return ReceiptWriteOutcome::WriteFailed(error.to_string());
    }
    if let Err(error) = fs::rename(&tmp, path).await {
        return ReceiptWriteOutcome::RenameFailed(error.to_string());
    }
    ReceiptWriteOutcome::Written
}

/// Background loop body. Extracted from `spawn_reconciler` so the
/// cancellation/restart lifecycle can be exercised in tests without
/// touching the process environment.
/// Reclaim the warm-pool containers a previous runner process orphaned.
///
/// The pass is bounded by the policy's blast radius and is idempotent: a
/// container that is already gone counts as reclaimed.
pub(crate) async fn run_pool_reaper_loop(
    identity: PoolIdentity,
    policy: PoolPolicy,
    interval_secs: u64,
) {
    let source = match DockerContainerSource::connect_with_timeout(POOL_REAPER_CALL_TIMEOUT).await {
        Ok(source) => source,
        Err(error) => {
            tracing::warn!("warm-pool reaper unavailable: {}", error);
            return;
        }
    };
    // The owner's liveness is injected, not read from process-global state
    // inside the decision: the reaper passes the resolver in, so the
    // decision is testable without touching the process table.
    let owner_state: Box<dyn Fn(u32) -> Option<bool> + Send + Sync> =
        Box::new(|pid: u32| gitforge_sandbox::process_alive(pid));
    let mut ticker = interval(Duration::from_secs(interval_secs));
    loop {
        // Startup pass runs immediately, then bounded periodic.
        ticker.tick().await;
        let now_ms = chrono::Utc::now().timestamp_millis();
        match reclaim_orphaned_pool_containers(&source, &identity, &policy, now_ms, &owner_state)
            .await
        {
            Ok(report) => {
                if !report.reclaimed.is_empty() || !report.failed.is_empty() {
                    tracing::info!(
                        reclaimed = report.reclaimed.len(),
                        failed = report.failed.len(),
                        retained = report.retained.len(),
                        bounded = report.bounded,
                        "warm-pool reclaim pass complete"
                    );
                }
                for (id, reason) in &report.failed {
                    tracing::warn!("failed to reclaim pooled container {}: {}", id, reason);
                }
            }
            Err(error) => tracing::warn!("warm-pool reclaim pass failed: {}", error),
        }
    }
}

/// Bounded timeout for every Docker call the reaper makes.
const POOL_REAPER_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The identity that owns this runner's warm pool.
///
/// The owner separates pools that belong to different runners on the same
/// host; the generation separates the containers this process created from
/// the ones a previous process left behind.
fn pool_identity(config: &RunnerConfig) -> PoolIdentity {
    let host = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|name| name.trim().to_string())
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown-host".to_string());
    let owner = format!("{}@{}", config.name, host);
    // A fresh UUID per process: two processes of the same runner never
    // share a generation, so neither can reclaim the other's pool.
    let generation = JobId::new().to_string();
    PoolIdentity::new(owner, generation)
}

/// Resolve job existence through the scheduler's bulk endpoint.
///
/// The scheduler owns the authoritative store, so the runner asks it
/// rather than reading the database itself. Every failure — an
/// unreachable scheduler, a rejected credential, an unparsable answer —
/// leaves every id `unknown`, which retains the containers.
struct SchedulerJobExistence {
    client: Client,
    url: String,
    token: Arc<str>,
}

impl SchedulerJobExistence {
    fn new(store: &StoreLookup) -> Result<Self> {
        let client = Client::builder()
            .timeout(STORE_LOOKUP_TIMEOUT)
            .build()
            .map_err(|e| Error::internal(format!("failed to create store-lookup client: {e}")))?;
        let url = format!(
            "{}/jobs/existence",
            store.scheduler_url.trim_end_matches('/')
        );
        Ok(Self {
            client,
            url,
            token: store.scheduler_token.clone(),
        })
    }
}

/// Bounded timeout for one store lookup. The lookup is on the reconcile
/// pass's critical path, so a hung scheduler delays the pass instead of
/// stalling it forever.
const STORE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

#[async_trait::async_trait]
impl JobExistenceResolver for SchedulerJobExistence {
    async fn resolve(&self, job_ids: &[String]) -> HashMap<String, JobRowState> {
        let mut states: HashMap<String, JobRowState> = job_ids
            .iter()
            .map(|job_id| (job_id.clone(), JobRowState::Unknown))
            .collect();
        if job_ids.is_empty() {
            return states;
        }
        let response = self
            .client
            .post(&self.url)
            .bearer_auth(self.token.as_ref())
            .json(&JobExistenceRequest {
                job_ids: job_ids.to_vec(),
            })
            .send()
            .await;
        let Ok(response) = response else {
            tracing::warn!("store lookup failed; every job id stays unknown");
            return states;
        };
        if !response.status().is_success() {
            tracing::warn!(
                status = %response.status(),
                "store lookup was refused; every job id stays unknown"
            );
            return states;
        }
        let Ok(body) = response.json::<JobExistenceResponse>().await else {
            tracing::warn!("store lookup answer was unparsable; every job id stays unknown");
            return states;
        };
        for (job_id, state) in body.states {
            states.insert(job_id, state);
        }
        states
    }
}

pub(crate) async fn run_reconciler_loop(
    active_jobs: ActiveJobRegistry,
    config: ReconcilerLoopConfig,
) {
    let source = match DockerContainerSource::connect_with_timeout(config.policy.call_timeout).await
    {
        Ok(source) => Arc::new(source),
        Err(e) => {
            tracing::warn!("abandoned-container reconciler unavailable: {}", e);
            return;
        }
    };
    let orphan_rule_armed = config.policy.orphan_reclaim_enabled;
    let mut reconciler = Reconciler::new(source, config.policy);
    if orphan_rule_armed {
        match config.store.as_ref().map(SchedulerJobExistence::new) {
            Some(Ok(resolver)) => {
                reconciler = reconciler.with_resolver(Arc::new(resolver));
            }
            Some(Err(error)) => tracing::warn!(
                %error,
                "store lookup unavailable; the legacy-orphan rule retains every container"
            ),
            None => tracing::warn!(
                "the legacy-orphan rule is armed but no store lookup is configured; every container is retained"
            ),
        }
    }
    let mut ticker = interval(config.interval);
    loop {
        // Startup pass runs immediately, then bounded periodic.
        ticker.tick().await;
        let now = gitforge_sandbox::reconciler::Now {
            now_ms: chrono::Utc::now().timestamp_millis(),
        };
        match reconciler.reconcile(&active_jobs, now).await {
            Ok(report) => {
                tracing::info!(
                    candidates = report.candidates_seen,
                    eligible = report.eligible,
                    removed = report.removed,
                    already_gone = report.already_gone,
                    failed = report.failed,
                    deletion_enabled = report.policy_deletion_enabled,
                    legacy_orphans = report.legacy_orphans,
                    store_requested = report.store_requested,
                    store_answered = report.store_answered,
                    "abandoned-container reconcile pass complete"
                );
                if let Some(path) = &config.receipt_path {
                    let outcome = write_reconciler_receipt(&report, path).await;
                    match outcome {
                        ReceiptWriteOutcome::Written => {
                            tracing::debug!("reconciler receipt written to {}", path.display())
                        }
                        ReceiptWriteOutcome::WriteFailed(error)
                        | ReceiptWriteOutcome::RenameFailed(error) => tracing::warn!(
                            %error,
                            "reconciler receipt write failed for {}",
                            path.display()
                        ),
                        ReceiptWriteOutcome::SerializeFailed(error) => {
                            tracing::warn!(%error, "reconciler receipt serialization failed")
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!("abandoned-container reconcile pass failed: {}", e);
            }
        }
    }
}

/// Validate the optional reconciler receipt destination before starting the
/// background task.  Receipt paths are operator configuration, but accepting
/// arbitrary relative paths or symlinked parents would let a typo redirect
/// writes outside the service's artifact area.  The parent must already exist
/// so startup does not create directories as a side effect.
fn validate_reconciler_receipt_path(raw: &str) -> std::result::Result<PathBuf, String> {
    let path = PathBuf::from(raw.trim());
    if !path.is_absolute() {
        return Err("path must be absolute".to_string());
    }
    if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
        return Err("path must have a .json extension".to_string());
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err("path must not contain parent-directory components".to_string());
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| "path must have a parent directory".to_string())?;
    let metadata = std::fs::symlink_metadata(parent)
        .map_err(|error| format!("receipt parent is not accessible: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("receipt parent must be an existing real directory".to_string());
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if metadata.file_type().is_symlink() {
            return Err("receipt destination must not be a symlink".to_string());
        }
    }
    Ok(path)
}

// 64KB cut off mid-line during a cargo build and hid the actual error text
// (2026-10-11: three afternoon flakes were undiagnosable because the failing
// message sat beyond the cap - EPERM/E0463 clues lived at line >64KB). 512KB
// still bounds receipt size while keeping full compile-error context.
const MAX_RECEIPT_STREAM_BYTES: usize = 512 * 1024;

fn bounded_receipt_text(value: &str) -> String {
    if value.len() <= MAX_RECEIPT_STREAM_BYTES {
        return value.to_owned();
    }
    let mut end = MAX_RECEIPT_STREAM_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[output truncated; full output is available in the job log ledger]",
        &value[..end]
    )
}

#[cfg(test)]
mod receipt_tests {
    use super::{bounded_receipt_text, validate_reconciler_receipt_path, MAX_RECEIPT_STREAM_BYTES};

    #[test]
    fn receipt_output_is_bounded_and_marked() {
        let output = "x".repeat(MAX_RECEIPT_STREAM_BYTES + 100);
        let receipt = bounded_receipt_text(&output);
        assert!(receipt.len() < MAX_RECEIPT_STREAM_BYTES + 100);
        assert!(receipt.contains("output truncated"));
    }

    #[test]
    fn receipt_output_preserves_small_output() {
        assert_eq!(bounded_receipt_text("ok"), "ok");
    }

    #[test]
    fn receipt_path_rejects_relative_traversal_and_wrong_extension() {
        for path in [
            "receipt.json",
            "/var/lib/gitforge/../escape.json",
            "/var/lib/gitforge/receipt",
        ] {
            assert!(
                validate_reconciler_receipt_path(path).is_err(),
                "accepted {path}"
            );
        }
    }

    #[test]
    fn receipt_path_requires_existing_real_parent() {
        let path = format!(
            "/nas/Temp/work/reconciler-receipt-test-{}/receipt.json",
            std::process::id()
        );
        assert!(validate_reconciler_receipt_path(&path).is_err());
    }
}

#[cfg(test)]
mod reconciler_loop_tests {
    use super::*;
    use gitforge_sandbox::ReconcileReport;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn tempdir() -> TempDir {
        tempfile::tempdir().expect("tempdir must succeed")
    }

    #[tokio::test]
    async fn receipt_write_succeeds_into_existing_parent() {
        let dir = tempdir();
        let path = dir.path().join("receipt.json");
        let report = ReconcileReport {
            runtime: "docker".into(),
            policy_deletion_enabled: true,
            policy_grace_secs: 60,
            active_job_count: 0,
            active_jobs_hash: "0000000000000000".into(),
            candidates_seen: 2,
            eligible: 1,
            removed: 1,
            already_gone: 0,
            failed: 0,
            store_requested: 0,
            store_answered: 0,
            legacy_orphans: 0,
            entries: Vec::new(),
        };

        let outcome = write_reconciler_receipt(&report, &path).await;
        assert_eq!(outcome, ReceiptWriteOutcome::Written);
        let written = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(written.contains("\"runtime\": \"docker\""));
        assert!(written.contains("\"removed\": 1"));
        // No `.tmp` sibling left behind on success.
        assert!(!dir.path().join("receipt.json.tmp").exists());
    }

    #[tokio::test]
    async fn receipt_write_failure_is_observable_for_missing_parent() {
        let dir = tempdir();
        let path = dir.path().join("does-not-exist").join("receipt.json");
        let report = ReconcileReport::default();
        let outcome = write_reconciler_receipt(&report, &path).await;
        match outcome {
            ReceiptWriteOutcome::WriteFailed(_) => {}
            other => panic!("expected WriteFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn receipt_overwrite_is_atomic_via_rename() {
        let dir = tempdir();
        let path = dir.path().join("receipt.json");
        let first = ReconcileReport {
            runtime: "docker".into(),
            policy_deletion_enabled: false,
            candidates_seen: 1,
            ..Default::default()
        };
        assert_eq!(
            write_reconciler_receipt(&first, &path).await,
            ReceiptWriteOutcome::Written
        );
        let second = ReconcileReport {
            runtime: "docker".into(),
            policy_deletion_enabled: true,
            candidates_seen: 7,
            ..Default::default()
        };
        assert_eq!(
            write_reconciler_receipt(&second, &path).await,
            ReceiptWriteOutcome::Written
        );
        let written = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(written.contains("\"candidates_seen\": 7"));
    }

    /// Restart reconciliation seam: spawning the reconciler twice must
    /// produce two independent tasks, not a single running instance
    /// observed twice. This is the lightweight proof that `stop()` then a
    /// fresh `spawn_reconciler` does not leak the original task handle.
    #[tokio::test]
    async fn reconciler_task_field_supports_stop_and_restart_without_leak() {
        let slot: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
        let registry = ActiveJobRegistry::new();

        // First incarnation.
        let config = ReconcilerLoopConfig {
            policy: ReconcilerPolicy {
                deletion_enabled: false,
                ..ReconcilerPolicy::default()
            },
            interval: Duration::from_secs(60),
            receipt_path: None,
            store: None,
        };
        let registry_one = registry.clone();
        let first = tokio::spawn(run_reconciler_loop(registry_one, config.clone()));
        {
            let mut guard = slot.lock().await;
            *guard = Some(first);
        }
        // Stop the first task by aborting and joining.
        let first_handle = slot.lock().await.take().expect("first handle");
        first_handle.abort();
        let _ = first_handle.await;

        // Restart: spawn a second task and store it in the same slot. The
        // slot must not still hold the aborted handle.
        assert!(slot.lock().await.is_none());
        let registry_two = registry.clone();
        let second = tokio::spawn(run_reconciler_loop(registry_two, config));
        *slot.lock().await = Some(second);

        // Only one task is currently tracked.
        let handle = slot.lock().await.take().expect("second handle");
        assert!(!handle.is_finished(), "second task must be live");
        handle.abort();
        let _ = handle.await;
    }

    #[test]
    fn receipt_path_validation_accepts_tmpdir_parent() {
        let dir = tempdir();
        let path: PathBuf = dir.path().join("nested").join("receipt.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(validate_reconciler_receipt_path(path.to_str().unwrap()).is_ok());
    }
}

struct LiveLogSink {
    client: Client,
    endpoint: String,
    runner_id: RunnerId,
    lease_token: String,
    scheduler_token: Option<String>,
    sent_chunks: std::sync::atomic::AtomicUsize,
    failed_delivery: std::sync::atomic::AtomicBool,
}

impl LiveLogSink {
    fn new(
        client: &Client,
        scheduler_url: &str,
        job_id: &str,
        runner_id: RunnerId,
        lease_token: &str,
        scheduler_token: Option<&str>,
    ) -> Self {
        Self {
            client: client.clone(),
            endpoint: format!("{scheduler_url}/jobs/{job_id}/logs"),
            runner_id,
            lease_token: lease_token.to_string(),
            scheduler_token: scheduler_token.map(ToOwned::to_owned),
            sent_chunks: std::sync::atomic::AtomicUsize::new(0),
            failed_delivery: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn sent_any(&self) -> bool {
        self.sent_chunks.load(std::sync::atomic::Ordering::Relaxed) > 0
    }

    fn failed(&self) -> bool {
        self.failed_delivery
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl OutputSink for LiveLogSink {
    async fn on_output(&self, stream: OutputStream, chunk: Vec<u8>) -> gitforge_common::Result<()> {
        let label = match stream {
            OutputStream::Stdout => "stdout",
            OutputStream::Stderr => "stderr",
        };
        let text = String::from_utf8_lossy(&chunk);
        for part in utf8_chunks(&text, 60 * 1024) {
            let mut request = self.client.post(&self.endpoint).json(&serde_json::json!({
                "contract_version": "harness.job.v1",
                "runner_id": self.runner_id.to_string(),
                "lease_token": self.lease_token,
                "chunk": format!("[{label}]\n{part}"),
            }));
            if let Some(token) = &self.scheduler_token {
                request = request.bearer_auth(token);
            }
            match request.send().await {
                Ok(response) if response.status().is_success() => {
                    self.sent_chunks
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(response) => {
                    self.failed_delivery
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    tracing::warn!(status = %response.status(), "scheduler rejected live log chunk");
                }
                Err(error) => {
                    self.failed_delivery
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    tracing::warn!(%error, "live log delivery failed");
                }
            }
        }
        Ok(())
    }
}

/// Upload final step output in bounded, UTF-8-safe chunks before completion.
/// The scheduler persists each chunk under the runner lease; this provides a
/// durable tail immediately before the terminal receipt while the sandbox
/// streaming interface is still being expanded.
struct RunnerProtocol<'a> {
    client: &'a Client,
    scheduler_url: &'a str,
    job_id: &'a str,
    runner_id: RunnerId,
    lease_token: &'a str,
    scheduler_token: Option<&'a str>,
}

async fn report_log_chunks(
    protocol: &RunnerProtocol<'_>,
    step_results: &[StepResult],
) -> anyhow::Result<()> {
    let endpoint = format!("{}/jobs/{}/logs", protocol.scheduler_url, protocol.job_id);
    for (index, result) in step_results.iter().enumerate() {
        let mut output = String::new();
        if !result.stdout.is_empty() {
            output.push_str(&format!("[step {index} stdout]\n{}\n", result.stdout));
        }
        if !result.stderr.is_empty() {
            output.push_str(&format!("[step {index} stderr]\n{}\n", result.stderr));
        }
        // One HTTP request per step: the runner batches every chunk of the
        // step into a single `chunks` payload, so the scheduler performs one
        // lease check + one transaction for the whole step instead of one
        // per ~60KB chunk.
        let chunks: Vec<String> = utf8_chunks(&output, 60 * 1024)
            .into_iter()
            .map(str::to_string)
            .collect();
        if chunks.is_empty() {
            continue;
        }
        let mut request = protocol.client.post(&endpoint).json(&serde_json::json!({
            "contract_version": "harness.job.v1",
            "runner_id": protocol.runner_id.to_string(),
            "lease_token": protocol.lease_token,
            "chunk": "",
            "chunks": chunks,
        }));
        if let Some(token) = protocol.scheduler_token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            anyhow::bail!("scheduler rejected log append: {}", response.status());
        }
    }
    Ok(())
}

fn utf8_chunks(value: &str, max_bytes: usize) -> Vec<&str> {
    if value.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < value.len() {
        let mut end = (start + max_bytes).min(value.len());
        while end > start && !value.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = value[start..]
                .char_indices()
                .nth(1)
                .map_or(value.len(), |(offset, _)| start + offset);
        }
        chunks.push(&value[start..end]);
        start = end;
    }
    chunks
}

async fn report_artifacts(
    protocol: &RunnerProtocol<'_>,
    workspace_path: Option<&str>,
    artifacts: &[ArtifactReceipt],
) -> anyhow::Result<Vec<serde_json::Value>> {
    let Some(workspace_path) = workspace_path else {
        return Ok(Vec::new());
    };
    if artifacts.is_empty() {
        return Ok(Vec::new());
    }
    let artifact_root = fs::canonicalize(Path::new(workspace_path).join("artifacts")).await?;
    let endpoint = format!(
        "{}/jobs/{}/artifacts",
        protocol.scheduler_url, protocol.job_id
    );
    let mut uploaded = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let path = artifact_root.join(&artifact.name);
        let canonical = fs::canonicalize(&path).await?;
        if !canonical.starts_with(&artifact_root) {
            anyhow::bail!("artifact path escapes artifact directory");
        }
        let data = fs::read(&canonical).await?;
        let checksum = sha256_hex(&data);
        if checksum != artifact.sha256 {
            anyhow::bail!("artifact checksum changed before upload: {}", artifact.name);
        }
        let mut request = protocol
            .client
            .post(&endpoint)
            .header("x-runner-id", protocol.runner_id.to_string())
            .header("x-lease-token", protocol.lease_token)
            .header("x-artifact-name", &artifact.name)
            .header("x-artifact-sha256", &checksum)
            .body(data);
        if let Some(token) = protocol.scheduler_token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            anyhow::bail!("scheduler rejected artifact upload: {}", response.status());
        }
        uploaded.push(response.json::<serde_json::Value>().await?);
    }
    Ok(uploaded)
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// How a single runner-heartbeat attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeartbeatOutcome {
    /// The scheduler acknowledged the runner.
    Delivered,
    /// The scheduler answered and rejected this runner's identity
    /// (401/403/404): the registration row is gone or the token was
    /// revoked. Only re-registration fixes this; retrying cannot.
    IdentityRejected(u16),
    /// The scheduler could not be reached (transport error) or answered
    /// with a transient failure (5xx, 429). The outage may end on any
    /// later tick, so the runner must survive it.
    Unreachable(Option<u16>),
}

/// What the heartbeat loop should do after an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeartbeatAction {
    /// Keep the agent running.
    Continue,
    /// Stop the agent so the supervisor restarts it into registration.
    StopForReRegistration,
}

/// Consecutive identity rejections that stop the agent. A rejected
/// registration cannot heal in place — re-registration is the only fix,
/// and the supervisor provides it on restart.
const MAX_CONSECUTIVE_IDENTITY_REJECTIONS: u32 = 10;

/// How often an ongoing unreachable streak is re-logged at warn level.
/// Per-tick tracing stays at trace so a long outage does not flood the
/// journal, but a multi-hour silence must stay visible somewhere.
const UNREACHABLE_WARN_EVERY: u32 = 10;

/// Failure bookkeeping for the runner heartbeat loop.
///
/// The two failure classes get opposite treatments, mirroring the law the
/// job-lease heartbeat already follows ("transport failures and 5xx are
/// not decisions"). Identity rejections count toward stopping the agent
/// for re-registration. Unreachable streaks NEVER stop the agent: the
/// scheduler already marks a heartbeats-lost runner offline and
/// re-enqueues its jobs (`Scheduler::process_queue`), so a
/// disconnected-but-alive runner is safe to leave running — when contact
/// returns, the next heartbeat succeeds and the runner resumes without a
/// restart. Killing the agent on transport loss turned every scheduler
/// outage into a crash-loop that needed a human to end (the .202 runner
/// sat dead for hours after a firewall change on 2026-10-08 while its
/// supervisor kept restarting it).
#[derive(Default)]
struct HeartbeatGuard {
    identity_rejections: u32,
    unreachable_streak: u32,
}

impl HeartbeatGuard {
    /// Record one attempt and decide what the loop does next. Only a
    /// delivered heartbeat resets the identity count: an unreachable
    /// attempt between two rejections is not evidence the identity
    /// became valid again.
    fn observe(&mut self, outcome: HeartbeatOutcome) -> HeartbeatAction {
        match outcome {
            HeartbeatOutcome::Delivered => {
                self.identity_rejections = 0;
                self.unreachable_streak = 0;
                HeartbeatAction::Continue
            }
            HeartbeatOutcome::IdentityRejected(status) => {
                self.identity_rejections += 1;
                self.unreachable_streak = 0;
                if self.identity_rejections >= MAX_CONSECUTIVE_IDENTITY_REJECTIONS {
                    HeartbeatAction::StopForReRegistration
                } else {
                    tracing::trace!("heartbeat rejected with HTTP {status}");
                    HeartbeatAction::Continue
                }
            }
            HeartbeatOutcome::Unreachable(status) => {
                self.unreachable_streak += 1;
                if self
                    .unreachable_streak
                    .is_multiple_of(UNREACHABLE_WARN_EVERY)
                {
                    match status {
                        Some(status) => tracing::warn!(
                            streak = self.unreachable_streak,
                            "scheduler unreachable (HTTP {status}); runner stays up for recovery"
                        ),
                        None => tracing::warn!(
                            streak = self.unreachable_streak,
                            "scheduler unreachable (transport error); runner stays up for recovery"
                        ),
                    }
                }
                HeartbeatAction::Continue
            }
        }
    }

    fn describe(&self) -> String {
        format!(
            "identity rejections: {}, unreachable streak: {}",
            self.identity_rejections, self.unreachable_streak
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docker_daemon_available() -> bool {
        std::path::Path::new("/var/run/docker.sock").exists()
            || std::env::var_os("DOCKER_HOST").is_some()
    }

    #[test]
    fn test_utf8_chunks_preserve_boundaries() {
        let value = "ééé";
        let chunks = utf8_chunks(value, 3);
        assert_eq!(chunks.concat(), value);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 3));
    }

    #[tokio::test]
    async fn test_runner_creation() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig::default();
        let agent = RunnerAgent::new(config).await.unwrap();
        assert!(agent.runner.is_none());
    }

    #[test]
    fn pool_identity_separates_runners_and_generations() {
        let config = RunnerConfig {
            name: "runner-a".to_string(),
            ..RunnerConfig::default()
        };
        let first = pool_identity(&config);
        let second = pool_identity(&config);
        // Same runner, same owner: the owner is what lets one runner
        // reclaim its own orphans.
        assert_eq!(first.owner, second.owner);
        assert!(first.owner.starts_with("runner-a@"));
        // Different generation: a container from one process is never
        // mistaken for the current process's own container.
        assert_ne!(first.generation, second.generation);
        // The creating process is the current one.
        assert_eq!(first.pid, std::process::id());

        let other_config = RunnerConfig {
            name: "runner-b".to_string(),
            ..RunnerConfig::default()
        };
        let other = pool_identity(&other_config);
        assert_ne!(other.owner, first.owner);
    }

    #[tokio::test]
    async fn test_runner_config_default() {
        let config = RunnerConfig::default();
        assert_eq!(config.name, "runner");
        assert_eq!(config.capacity, 2);
        assert_eq!(config.heartbeat_interval_secs, 30);
        assert_eq!(config.fetch_interval_secs, 5);
    }

    #[tokio::test]
    async fn test_runner_register_no_scheduler() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        // Registration failure is fatal by default: a runner must not appear
        // healthy when it cannot reach the scheduler that assigns it work.
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://localhost:99999".to_string(), // Invalid URL
            register_attempts: 1, // no retries: keeps this test instantaneous
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(config).await.unwrap();
        let result = agent.register().await;
        assert!(
            result.is_err(),
            "fail-closed default must reject standalone"
        );
        assert!(agent.runner.is_none());
    }

    #[tokio::test]
    async fn test_runner_register_unreachable_scheduler_allows_standalone() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        // Legacy standalone fallback remains available behind an explicit
        // policy opt-in.
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://localhost:99999".to_string(),
            register_attempts: 1, // no retries: keeps this test instantaneous
            allow_standalone: true,
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(config).await.unwrap();
        let result = agent.register().await;
        assert!(result.is_ok());
        assert!(agent.runner.is_some());
    }

    // ── Registration retry/backoff ──────────────────────────────────────────

    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Reason phrases for the statuses served by [`spawn_status_server`].
    /// reqwest parses the numeric status only, but a well-formed response
    /// needs a phrase.
    fn reason_phrase(status: u16) -> &'static str {
        match status {
            201 => "Created",
            401 => "Unauthorized",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Status",
        }
    }

    /// Serve a scripted sequence of HTTP statuses from a local listener and
    /// count accepted connections. The last status repeats for any further
    /// connections. Every response body is `{"id":"<uuid>"}` so a success
    /// status also exercises runner-id adoption.
    async fn spawn_status_server(statuses: &[u16]) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener binds");
        let addr = listener.local_addr().expect("local addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = connections.clone();
        let statuses = statuses.to_vec();
        assert!(!statuses.is_empty(), "at least one status is required");
        tokio::spawn(async move {
            let mut served = 0usize;
            while let Ok((mut socket, _)) = listener.accept().await {
                let status = statuses[served.min(statuses.len() - 1)];
                served += 1;
                counter.fetch_add(1, Ordering::Relaxed);
                // Drain the request head before answering so the client's
                // write never races our response.
                let mut head = [0u8; 2048];
                let _ = socket.read(&mut head).await;
                let body = format!("{{\"id\":\"{}\"}}", uuid::Uuid::new_v4());
                let response = format!(
                    "HTTP/1.1 {status} {}\r\n\
                     Content-Type: application/json\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\
                     \r\n{body}",
                    reason_phrase(status),
                    body.len(),
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{addr}"), connections)
    }

    #[tokio::test]
    async fn test_registration_retries_unavailable_scheduler_then_succeeds() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        // The compose race: the scheduler is up but not ready (503) while the
        // runner is already registering. Registration must retry with backoff
        // and adopt the runner id once the scheduler accepts.
        let (url, connections) = spawn_status_server(&[503, 503, 201]).await;
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: url,
            register_attempts: 5,
            register_backoff_secs: 0,
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(config).await.unwrap();
        let runner_id = agent
            .register()
            .await
            .expect("registration must outlive 503s");
        assert!(agent.runner.is_some());
        assert_eq!(connections.load(Ordering::Relaxed), 3);
        assert_eq!(agent.runner.as_ref().map(|r| r.id), Some(runner_id));
    }

    #[tokio::test]
    async fn test_registration_auth_rejection_is_not_retried() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        // A rejected token does not heal by asking again: exactly one attempt
        // is made and the error names the authentication failure.
        let (url, connections) = spawn_status_server(&[401]).await;
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: url,
            register_attempts: 5,
            register_backoff_secs: 0,
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(config).await.unwrap();
        let error = agent
            .register()
            .await
            .expect_err("auth rejection must fail closed");
        assert!(
            error.to_string().contains("authentication rejected"),
            "unexpected error: {error}"
        );
        assert_eq!(connections.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_registration_exhausts_transport_retries() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        // Nothing listens on the reserved port, so every attempt is a
        // transport error; the surfaced error must report the exhausted
        // attempt count.
        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("reserve a port");
        let port = reserved.local_addr().expect("local addr").port();
        drop(reserved);

        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: format!("http://127.0.0.1:{port}"),
            register_attempts: 3,
            register_backoff_secs: 0,
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(config).await.unwrap();
        let error = agent
            .register()
            .await
            .expect_err("unreachable scheduler must exhaust retries");
        assert!(
            error.to_string().contains("after 3 attempts"),
            "unexpected error: {error}"
        );
        assert!(agent.runner.is_none());
    }

    #[tokio::test]
    async fn test_registration_policy_rejection_falls_back_only_when_allowed() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        // A 500 is a scheduler refusal, not "not ready yet": it is never
        // retried, it fails closed by default, and standalone fallback
        // requires the explicit opt-in.
        let (url, connections) = spawn_status_server(&[500]).await;

        let deny = RunnerConfig {
            scheduler_url: url.clone(),
            register_attempts: 5,
            register_backoff_secs: 0,
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(deny).await.unwrap();
        let error = agent.register().await.expect_err("500 must fail closed");
        assert!(
            error.to_string().contains("refusing to run standalone"),
            "unexpected error: {error}"
        );
        assert_eq!(connections.load(Ordering::Relaxed), 1);

        let allow = RunnerConfig {
            scheduler_url: url,
            register_attempts: 5,
            register_backoff_secs: 0,
            allow_standalone: true,
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(allow).await.unwrap();
        agent
            .register()
            .await
            .expect("standalone opt-in tolerates a rejected registration");
        assert!(agent.runner.is_some());
        assert_eq!(connections.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_next_registration_backoff_doubles_and_caps() {
        assert_eq!(next_registration_backoff(0), 0);
        assert_eq!(next_registration_backoff(1), 2);
        assert_eq!(next_registration_backoff(2), 4);
        assert_eq!(next_registration_backoff(25), 30);
        assert_eq!(next_registration_backoff(30), 30);
        assert_eq!(next_registration_backoff(u64::MAX), 30);
    }

    #[tokio::test]
    async fn test_runner_agent_stop() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig::default();
        let agent = RunnerAgent::new(config).await.unwrap();
        agent.stop(false).await;
        // No panic means success
    }

    #[test]
    fn test_runner_config_custom_values() {
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://custom:8081".to_string(),
            name: "custom-runner".to_string(),
            runner_type: "kubernetes".to_string(),
            capacity: 5,
            heartbeat_interval_secs: 60,
            fetch_interval_secs: 10,
            scheduler_token: None,
            register_attempts: 3,
            register_backoff_secs: 2,
            allow_standalone: false,
            job_heartbeat_interval_secs: 15,
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
            storage_domain: "default".to_string(),
        };
        assert_eq!(config.name, "custom-runner");
        assert_eq!(config.capacity, 5);
        assert_eq!(config.heartbeat_interval_secs, 60);
        assert_eq!(config.fetch_interval_secs, 10);
        assert_eq!(config.register_attempts, 3);
        assert_eq!(config.register_backoff_secs, 2);
    }

    #[test]
    fn test_job_assignment_serialization() {
        let assignment = JobAssignment {
            job_id: "job-123".to_string(),
            name: "build".to_string(),
            pipeline_run_id: "run-456".to_string(),
            commands: vec!["cargo build".to_string(), "cargo test".to_string()],
            image: "rust:latest".to_string(),
            working_dir: Some("/workspace".to_string()),
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };

        let json = serde_json::to_string(&assignment).unwrap();
        let deserialized: JobAssignment = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.job_id, "job-123");
        assert_eq!(deserialized.commands.len(), 2);
    }

    #[test]
    fn test_job_assignment_carries_volumes() {
        let assignment = JobAssignment {
            job_id: "job-1".to_string(),
            name: "build".to_string(),
            pipeline_run_id: "run-1".to_string(),
            commands: vec!["cargo build".to_string()],
            image: "dsc-ci-rust:10".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: vec![gitforge_common::VolumeSpec {
                volume_type: Some(gitforge_common::VolumeType::Bind),
                source: Some("{cache_root}/cargo/{image}".to_string()),
                destination: "/cargo-target".to_string(),
                read_only: false,
                size: None,
            }],
            fault: None,
            lease_token: None,
        };

        let json = serde_json::to_string(&assignment).unwrap();
        let decoded: JobAssignment = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.volumes.len(), 1);
        assert_eq!(decoded.volumes[0].destination, "/cargo-target");
    }

    #[test]
    fn test_legacy_job_assignment_without_volumes_decodes_empty() {
        let assignment: JobAssignment = serde_json::from_str(
            r#"{
                "job_id": "job-1",
                "name": "build",
                "pipeline_run_id": "run-1",
                "commands": ["cargo build"]
            }"#,
        )
        .unwrap();
        assert!(assignment.volumes.is_empty());
    }

    #[test]
    fn test_legacy_job_assignment_defaults_timeout() {
        let assignment: JobAssignment = serde_json::from_str(
            r#"{
                "job_id":"legacy-job",
                "name":"test",
                "pipeline_run_id":"run-legacy",
                "commands":["true"],
                "image":"rust:latest",
                "working_dir":null
            }"#,
        )
        .unwrap();

        assert_eq!(assignment.timeout_secs, 300);
    }

    #[test]
    fn test_job_assignment_without_working_dir() {
        let assignment = JobAssignment {
            job_id: "job-456".to_string(),
            name: "test".to_string(),
            pipeline_run_id: "run-789".to_string(),
            commands: vec!["cargo test".to_string()],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        assert!(assignment.working_dir.is_none());
    }

    #[test]
    fn test_runner_config_debug() {
        let config = RunnerConfig::default();
        let debug_str = format!("{config:?}");
        assert!(debug_str.contains("runner"));
    }

    #[test]
    fn test_job_assignment_debug() {
        let assignment = JobAssignment {
            job_id: "job-123".to_string(),
            name: "build".to_string(),
            pipeline_run_id: "run-456".to_string(),
            commands: vec!["cargo build".to_string()],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        let debug_str = format!("{assignment:?}");
        assert!(debug_str.contains("job-123"));
    }

    #[test]
    fn test_runner_config_clone() {
        let config = RunnerConfig::default();
        let cloned = config.clone();
        assert_eq!(cloned.name, config.name);
        assert_eq!(cloned.capacity, config.capacity);
    }

    #[test]
    fn test_runner_config_partial_eq() {
        let config1 = RunnerConfig::default();
        let config2 = RunnerConfig::default();
        assert_eq!(config1.name, config2.name);
        assert_eq!(config1.capacity, config2.capacity);
    }

    #[test]
    fn test_job_assignment_serde_roundtrip() {
        let assignment = JobAssignment {
            job_id: "job-123".to_string(),
            name: "build".to_string(),
            pipeline_run_id: "run-456".to_string(),
            commands: vec!["cargo build".to_string(), "cargo test".to_string()],
            image: "rust:latest".to_string(),
            working_dir: Some("/workspace".to_string()),
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };

        // Test JSON serialization
        let json = serde_json::to_string(&assignment).unwrap();
        assert!(json.contains("job-123"));
        assert!(json.contains("build"));

        // Test deserialization
        let deserialized: JobAssignment = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.job_id, assignment.job_id);
        assert_eq!(deserialized.name, assignment.name);
        assert_eq!(deserialized.commands, assignment.commands);
        assert_eq!(deserialized.working_dir, assignment.working_dir);
    }

    #[test]
    fn test_job_assignment_empty_commands() {
        let assignment = JobAssignment {
            job_id: "job-empty".to_string(),
            name: "noop".to_string(),
            pipeline_run_id: "run-001".to_string(),
            commands: vec![],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        assert!(assignment.commands.is_empty());
        assert!(assignment.working_dir.is_none());
    }

    #[test]
    fn test_job_assignment_multiple_commands() {
        let commands = vec![
            "cargo fetch".to_string(),
            "cargo build --release".to_string(),
            "cargo test".to_string(),
            "cargo clippy".to_string(),
        ];
        let assignment = JobAssignment {
            job_id: "job-multi".to_string(),
            name: "full-pipeline".to_string(),
            pipeline_run_id: "run-002".to_string(),
            commands,
            image: "rust:latest".to_string(),
            working_dir: Some("/project".to_string()),
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        assert_eq!(assignment.commands.len(), 4);
    }

    #[tokio::test]
    async fn test_runner_agent_not_registered() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        // Agent without registration should have runner as None
        let config = RunnerConfig::default();
        let agent = RunnerAgent::new(config).await.unwrap();
        assert!(agent.runner.is_none());
    }

    #[tokio::test]
    async fn test_runner_register_sets_runner() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://localhost:99999".to_string(),
            allow_standalone: true,
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(config).await.unwrap();

        let result = agent.register().await;
        assert!(result.is_ok());
        assert!(agent.runner.is_some());

        // Verify runner has correct properties
        let runner = agent.runner.as_ref().unwrap();
        assert_eq!(runner.name, "runner");
        assert_eq!(runner.capacity, 2);
    }

    #[test]
    fn test_runner_config_all_fields() {
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://example.com:8081".to_string(),
            name: "test-runner".to_string(),
            runner_type: "firecracker".to_string(),
            capacity: 8,
            heartbeat_interval_secs: 15,
            fetch_interval_secs: 3,
            scheduler_token: None,
            register_attempts: 2,
            register_backoff_secs: 1,
            allow_standalone: false,
            job_heartbeat_interval_secs: 15,
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
            storage_domain: "default".to_string(),
        };

        assert_eq!(config.scheduler_url, "http://example.com:8081");
        assert_eq!(config.name, "test-runner");
        assert_eq!(config.runner_type, "firecracker");
        assert_eq!(config.capacity, 8);
        assert_eq!(config.heartbeat_interval_secs, 15);
        assert_eq!(config.fetch_interval_secs, 3);
    }

    #[test]
    fn test_runner_config_default_is_docker() {
        let config = RunnerConfig::default();
        assert_eq!(config.runner_type, "docker");
    }

    #[test]
    fn test_runner_config_default_heartbeat() {
        let config = RunnerConfig::default();
        // Default heartbeat is 30 seconds
        assert_eq!(config.heartbeat_interval_secs, 30);
        // Default fetch interval is 5 seconds
        assert_eq!(config.fetch_interval_secs, 5);
    }

    #[test]
    fn test_runner_agent_debug() {
        // We can't easily create a running agent for debug test
        // but we can verify the type implements Debug
        let config = RunnerConfig::default();
        assert!(format!("{config:?}").contains("RunnerConfig"));
    }

    #[test]
    fn test_job_assignment_equality() {
        let assignment1 = JobAssignment {
            job_id: "job-1".to_string(),
            name: "build".to_string(),
            pipeline_run_id: "run-1".to_string(),
            commands: vec!["echo 1".to_string()],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        let assignment2 = JobAssignment {
            job_id: "job-1".to_string(),
            name: "build".to_string(),
            pipeline_run_id: "run-1".to_string(),
            commands: vec!["echo 1".to_string()],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        // JobAssignment should implement PartialEq if we add it
        // For now just verify individual field equality
        assert_eq!(assignment1.job_id, assignment2.job_id);
        assert_eq!(assignment1.name, assignment2.name);
    }

    #[test]
    fn test_job_assignment_serialize_with_minimal_fields() {
        let assignment = JobAssignment {
            job_id: "minimal-job".to_string(),
            name: "test".to_string(),
            pipeline_run_id: "run-min".to_string(),
            commands: vec!["true".to_string()],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };

        let json = serde_json::to_string(&assignment).unwrap();
        assert!(json.contains("minimal-job"));
        assert!(json.contains("test"));
        assert!(json.contains("minimal-job"));
    }

    #[tokio::test]
    async fn test_runner_stop_when_not_running() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig::default();
        let agent = RunnerAgent::new(config).await.unwrap();
        // Stop without running should not panic
        agent.stop(false).await;
    }

    #[tokio::test]
    async fn test_runner_stop_after_registration() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://localhost:99999".to_string(),
            allow_standalone: true,
            ..Default::default()
        };
        let mut agent = RunnerAgent::new(config).await.unwrap();
        agent.register().await.unwrap();
        // Stop after registration should not panic
        agent.stop(false).await;
    }

    #[test]
    fn test_runner_config_all_default_values() {
        let config = RunnerConfig::default();
        // Verify all default values
        assert_eq!(config.scheduler_url, "http://localhost:42781");
        assert_eq!(config.name, "runner");
        assert_eq!(config.runner_type, "docker");
        assert_eq!(config.capacity, 2);
        assert_eq!(config.heartbeat_interval_secs, 30);
        assert_eq!(config.fetch_interval_secs, 5);
    }

    #[test]
    fn test_runner_config_with_zero_capacity() {
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://localhost:42781".to_string(),
            name: "zero-cap".to_string(),
            runner_type: "docker".to_string(),
            capacity: 0,
            heartbeat_interval_secs: 30,
            fetch_interval_secs: 5,
            scheduler_token: None,
            register_attempts: 2,
            register_backoff_secs: 1,
            allow_standalone: false,
            job_heartbeat_interval_secs: 15,
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
            storage_domain: "default".to_string(),
        };
        assert_eq!(config.capacity, 0);
    }

    #[test]
    fn test_job_assignment_with_many_commands() {
        let commands: Vec<String> = (0..100).map(|i| format!("echo step{i}")).collect();
        let assignment = JobAssignment {
            job_id: "job-many".to_string(),
            name: "many-steps".to_string(),
            pipeline_run_id: "run-many".to_string(),
            commands,
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        assert_eq!(assignment.commands.len(), 100);
    }

    #[test]
    fn test_job_assignment_clone() {
        let assignment = JobAssignment {
            job_id: "clone-test".to_string(),
            name: "test".to_string(),
            pipeline_run_id: "run-1".to_string(),
            commands: vec!["echo clone".to_string()],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        let cloned = assignment.clone();
        assert_eq!(cloned.job_id, assignment.job_id);
        assert_eq!(cloned.commands, assignment.commands);
    }

    #[test]
    fn test_job_assignment_with_unicode_in_name() {
        let assignment = JobAssignment {
            job_id: "job-unicode".to_string(),
            name: "测试任务".to_string(),
            pipeline_run_id: "run-unicode".to_string(),
            commands: vec!["echo 测试".to_string()],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        assert_eq!(assignment.name, "测试任务");
    }

    #[test]
    fn test_job_assignment_with_special_chars_in_commands() {
        let assignment = JobAssignment {
            job_id: "special-cmd".to_string(),
            name: "special".to_string(),
            pipeline_run_id: "run-special".to_string(),
            commands: vec![
                "echo $HOME".to_string(),
                "echo \"quoted\"".to_string(),
                "echo 'single'".to_string(),
            ],
            image: "rust:latest".to_string(),
            working_dir: None,
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        assert_eq!(assignment.commands.len(), 3);
    }

    #[test]
    fn test_runner_config_with_special_url() {
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://user:pass@host:9090/path".to_string(),
            name: "special-url-runner".to_string(),
            runner_type: "docker".to_string(),
            capacity: 4,
            heartbeat_interval_secs: 45,
            fetch_interval_secs: 10,
            scheduler_token: None,
            register_attempts: 2,
            register_backoff_secs: 1,
            allow_standalone: false,
            job_heartbeat_interval_secs: 15,
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
            storage_domain: "default".to_string(),
        };
        assert!(config.scheduler_url.contains("user:pass"));
    }

    #[test]
    fn test_job_assignment_deserialize() {
        let json = r#"{
            "job_id": "deserialized-job",
            "name": "deserialized",
            "pipeline_run_id": "run-123",
            "commands": ["cargo build", "cargo test"],
            "working_dir": "/workspace"
        }"#;
        let assignment: JobAssignment = serde_json::from_str(json).unwrap();
        assert_eq!(assignment.job_id, "deserialized-job");
        assert_eq!(assignment.commands.len(), 2);
    }

    #[tokio::test]
    async fn test_runner_agent_with_custom_config() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://custom-scheduler:8081".to_string(),
            name: "custom-runner".to_string(),
            runner_type: "kubernetes".to_string(),
            capacity: 10,
            heartbeat_interval_secs: 60,
            fetch_interval_secs: 15,
            scheduler_token: None,
            register_attempts: 2,
            register_backoff_secs: 1,
            allow_standalone: false,
            job_heartbeat_interval_secs: 15,
            capabilities: vec![gitforge_common::HOST_STORAGE_LEASE_CAPABILITY.to_string()],
            labels: Vec::new(),
            storage_domain: "default".to_string(),
        };
        let agent = RunnerAgent::new(config).await.unwrap();
        assert!(agent.runner.is_none());
    }

    #[test]
    fn test_runner_config_clone_is_independent() {
        let config1 = RunnerConfig::default();
        let mut config2 = config1.clone();
        config2.name = "modified".to_string();
        assert_ne!(config1.name, config2.name);
    }

    #[test]
    fn test_job_assignment_with_empty_working_dir() {
        let assignment = JobAssignment {
            job_id: "empty-wd".to_string(),
            name: "test".to_string(),
            pipeline_run_id: "run-1".to_string(),
            commands: vec!["echo test".to_string()],
            image: "rust:latest".to_string(),
            working_dir: Some("".to_string()),
            timeout_secs: 300,
            env: HashMap::new(),
            volumes: Vec::new(),
            fault: None,
            lease_token: None,
        };
        assert!(assignment.working_dir.is_some());
    }

    #[tokio::test]
    async fn test_runner_is_running() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig::default();
        let agent = RunnerAgent::new(config).await.unwrap();
        assert!(!agent.is_running().await);
    }

    #[tokio::test]
    async fn test_runner_run_and_stop() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig {
            registration_token: None,
            scheduler_url: "http://localhost:99999".to_string(),
            allow_standalone: true,
            ..Default::default()
        };

        // Create and register agent
        let mut agent = RunnerAgent::new(config.clone()).await.unwrap();
        agent.register().await.unwrap();

        // Clone for use in spawn
        let agent_clone = agent.clone();

        // Start run in background
        let run_handle = tokio::spawn(async move { agent_clone.run().await });

        // Wait for start
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Check is_running
        assert!(agent.is_running().await);

        // Stop it
        agent.stop(false).await;

        // Give it time to shutdown
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Verify run completed
        let result = run_handle.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_runner_run_requires_registration() {
        if !docker_daemon_available() {
            eprintln!("skipping: no Docker daemon for sandbox-backed agent test");
            return;
        }
        let config = RunnerConfig::default();
        let agent = RunnerAgent::new(config).await.unwrap();

        // Agent is not registered, run should fail
        let result = agent.run().await;
        assert!(result.is_err());
    }

    // ── Scheduler HTTP boundary: claim, live logs, chunked logs, artifacts ──

    use std::sync::Mutex as StdMutex;

    /// One captured HTTP request: head plus body.
    struct RecordedRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl RecordedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    type Responder = Arc<dyn Fn(&RecordedRequest) -> (u16, serde_json::Value) + Send + Sync>;

    /// Parse a captured request body as JSON — the runner posts JSON, so the
    /// recorded text has escaped newlines and only the parsed value shows the
    /// real chunk content.
    fn json_body(request: &RecordedRequest) -> serde_json::Value {
        serde_json::from_str(&request.body).expect("captured body is valid JSON")
    }

    /// Serve scripted JSON responses while recording every request, so the
    /// tests can assert both what the runner sent and how it reacted.
    async fn spawn_recorder(
        responder: impl Fn(&RecordedRequest) -> (u16, serde_json::Value) + Send + Sync + 'static,
    ) -> (String, Arc<StdMutex<Vec<RecordedRequest>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener binds");
        let addr = listener.local_addr().expect("local addr");
        let requests: Arc<StdMutex<Vec<RecordedRequest>>> = Arc::new(StdMutex::new(Vec::new()));
        let captured = requests.clone();
        let responder: Responder = Arc::new(responder);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let responder = responder.clone();
                let captured = captured.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

                    let mut reader = tokio::io::BufReader::new(&mut socket);
                    let mut method = String::new();
                    let mut path = String::new();
                    let mut headers = Vec::new();
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end().to_string();
                        if trimmed.is_empty() {
                            break;
                        }
                        if method.is_empty() {
                            let mut parts = trimmed.split_whitespace();
                            method = parts.next().unwrap_or("").to_string();
                            path = parts.next().unwrap_or("").to_string();
                        } else if let Some((name, value)) = trimmed.split_once(':') {
                            let name = name.trim();
                            let value = value.trim();
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = value.parse().unwrap_or(0);
                            }
                            headers.push((name.to_string(), value.to_string()));
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if content_length > 0 {
                        reader.read_exact(&mut body).await.ok();
                    }
                    drop(reader);
                    let recorded = RecordedRequest {
                        method,
                        path,
                        headers,
                        body: String::from_utf8_lossy(&body).into_owned(),
                    };
                    let (status, payload) = responder(&recorded);
                    captured.lock().unwrap().push(recorded);
                    let body_text = payload.to_string();
                    let reason = if status < 400 { "OK" } else { "Rejected" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\n\
                         content-type: application/json\r\n\
                         content-length: {}\r\n\
                         connection: close\r\n\
                         \r\n{body_text}",
                        body_text.len(),
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn test_protocol<'a>(client: &'a Client, url: &'a str, job_id: &'a str) -> RunnerProtocol<'a> {
        RunnerProtocol {
            client,
            scheduler_url: url,
            job_id,
            runner_id: RunnerId::new(),
            lease_token: "lease-1",
            scheduler_token: None,
        }
    }

    #[tokio::test]
    async fn test_claim_job_returns_lease_token() {
        let (url, requests) =
            spawn_recorder(|_req| (200, serde_json::json!({"lease_token": "lease-abc"}))).await;
        let client = Client::new();
        let runner_id = RunnerId::new();

        let lease = RunnerAgent::claim_job(&client, &url, "job-1", runner_id, None, None)
            .await
            .expect("a successful claim yields its lease token");
        assert_eq!(lease, "lease-abc");

        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, "POST");
        assert_eq!(recorded[0].path, "/jobs/job-1/claim");
        assert!(recorded[0].body.contains("runner_id"));
    }

    #[tokio::test]
    async fn test_claim_job_sends_the_assignment_lease() {
        // The scheduler rejects a claim that does not carry the lease it
        // minted, so the lease from the assignment has to reach the body.
        let (url, requests) =
            spawn_recorder(|_req| (200, serde_json::json!({"lease_token": "lease-abc"}))).await;
        let client = Client::new();
        let runner_id = RunnerId::new();

        let lease = RunnerAgent::claim_job(
            &client,
            &url,
            "job-1",
            runner_id,
            None,
            Some("lease-from-assignment"),
        )
        .await
        .expect("a successful claim yields its lease token");
        assert_eq!(lease, "lease-abc");

        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let body: serde_json::Value =
            serde_json::from_str(&recorded[0].body).expect("the claim body is JSON");
        assert_eq!(body["lease_token"], "lease-from-assignment");
    }

    #[test]
    fn test_job_assignment_keeps_the_lease_token() {
        // The pending listing carries the lease; the assignment decode has
        // to keep it or the claim cannot succeed.
        let assignment: JobAssignment = serde_json::from_value(serde_json::json!({
            "job_id": "job-1",
            "name": "lint",
            "pipeline_run_id": "run-1",
            "commands": ["echo hi"],
            "lease_token": "lease-from-assignment",
        }))
        .expect("an assignment with a lease decodes");
        assert_eq!(
            assignment.lease_token.as_deref(),
            Some("lease-from-assignment")
        );
    }

    #[test]
    fn test_job_assignment_without_a_lease_still_decodes() {
        let assignment: JobAssignment = serde_json::from_value(serde_json::json!({
            "job_id": "job-1",
            "name": "lint",
            "pipeline_run_id": "run-1",
            "commands": ["echo hi"],
        }))
        .expect("an assignment without a lease decodes");
        assert!(assignment.lease_token.is_none());
    }

    #[tokio::test]
    async fn test_claim_job_fails_closed_on_rejection_or_garbage() {
        let (rejecting, _) =
            spawn_recorder(|_req| (409, serde_json::json!({"error": "busy"}))).await;
        let (garbage, _) = spawn_recorder(|_req| (200, serde_json::json!({"nope": true}))).await;
        let client = Client::new();
        let runner_id = RunnerId::new();

        assert!(
            RunnerAgent::claim_job(&client, &rejecting, "job-1", runner_id, None, None)
                .await
                .is_none(),
            "a rejected claim yields no lease"
        );
        assert!(
            RunnerAgent::claim_job(&client, &garbage, "job-1", runner_id, None, None)
                .await
                .is_none(),
            "a claim response without a lease token yields none"
        );
        assert!(
            RunnerAgent::claim_job(
                &client,
                "http://localhost:99999",
                "job-1",
                runner_id,
                None,
                None
            )
            .await
            .is_none(),
            "an unreachable scheduler yields no lease"
        );
    }

    #[tokio::test]
    async fn test_live_log_sink_labels_and_counts_deliveries() {
        let (url, requests) = spawn_recorder(|_req| (200, serde_json::json!({"ok": true}))).await;
        let client = Client::new();
        let sink = LiveLogSink::new(&client, &url, "job-9", RunnerId::new(), "lease-1", None);

        sink.on_output(OutputStream::Stdout, b"hello live".to_vec())
            .await
            .expect("live stdout delivery succeeds");
        sink.on_output(OutputStream::Stderr, b"warn line".to_vec())
            .await
            .expect("live stderr delivery succeeds");

        assert!(sink.sent_any());
        assert!(!sink.failed());
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].path, "/jobs/job-9/logs");
        assert_eq!(json_body(&recorded[0])["chunk"], "[stdout]\nhello live");
        assert_eq!(json_body(&recorded[1])["chunk"], "[stderr]\nwarn line");
        assert_eq!(recorded[0].header("authorization"), None);
    }

    #[tokio::test]
    async fn test_live_log_sink_flags_rejected_delivery() {
        let (url, requests) =
            spawn_recorder(|_req| (409, serde_json::json!({"error": "no lease"}))).await;
        let client = Client::new();
        let sink = LiveLogSink::new(&client, &url, "job-9", RunnerId::new(), "stale", None);

        sink.on_output(OutputStream::Stdout, b"doomed".to_vec())
            .await
            .expect("on_output reports delivery trouble via failed(), not Err");

        assert!(!sink.sent_any());
        assert!(
            sink.failed(),
            "a rejected chunk must degrade to the fallback upload"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_live_log_sink_splits_multibyte_payloads() {
        let (url, requests) = spawn_recorder(|_req| (200, serde_json::json!({"ok": true}))).await;
        let client = Client::new();
        let sink = LiveLogSink::new(&client, &url, "job-9", RunnerId::new(), "lease-1", None);

        // ~120KB of two-byte characters forces the 60KB chunking path.
        let payload = "é".repeat(60_000);
        sink.on_output(OutputStream::Stdout, payload.as_bytes().to_vec())
            .await
            .expect("large payload delivery succeeds");

        let recorded = requests.lock().unwrap();
        assert!(recorded.len() >= 2, "payload must be split");
        let mut rejoined = String::new();
        for request in recorded.iter() {
            let parsed = json_body(request);
            let chunk = parsed["chunk"].as_str().expect("chunk string");
            let marker = "[stdout]\n";
            let start = chunk.find(marker).expect("labelled chunk") + marker.len();
            rejoined.push_str(&chunk[start..]);
        }
        assert_eq!(rejoined, payload, "chunks reassemble losslessly");
    }

    #[tokio::test]
    async fn test_report_log_chunks_stream_step_output() {
        let (url, requests) = spawn_recorder(|_req| (200, serde_json::json!({"ok": true}))).await;
        let client = Client::new();
        let protocol = test_protocol(&client, &url, "job-7");
        let steps = vec![
            StepResult {
                exit_code: 0,
                stdout: "hello".to_string(),
                stderr: String::new(),
            },
            StepResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: "boom".to_string(),
            },
        ];

        report_log_chunks(&protocol, &steps)
            .await
            .expect("streaming accepted output succeeds");

        let recorded = requests.lock().unwrap();
        assert_eq!(
            recorded.len(),
            2,
            "one batch request per non-empty step output"
        );
        let first_parsed = json_body(&recorded[0]);
        let second_parsed = json_body(&recorded[1]);
        let first = first_parsed["chunks"].as_array().expect("chunks array");
        let second = second_parsed["chunks"].as_array().expect("chunks array");
        let first: String = first.iter().filter_map(|c| c.as_str()).collect();
        let second: String = second.iter().filter_map(|c| c.as_str()).collect();
        assert!(first.contains("[step 0 stdout]\nhello"));
        assert!(
            !first.contains("stderr"),
            "empty stderr is omitted, not emitted as an empty section"
        );
        assert!(second.contains("[step 1 stderr]\nboom"));
        assert_eq!(recorded[0].path, "/jobs/job-7/logs");
    }

    #[tokio::test]
    async fn test_report_log_chunks_fail_on_rejection() {
        let (url, _) = spawn_recorder(|_req| (500, serde_json::json!({"error": "down"}))).await;
        let client = Client::new();
        let protocol = test_protocol(&client, &url, "job-7");
        let steps = vec![StepResult {
            exit_code: 0,
            stdout: "hello".to_string(),
            stderr: String::new(),
        }];

        let error = report_log_chunks(&protocol, &steps)
            .await
            .expect_err("a rejected append must surface");
        assert!(error.to_string().contains("rejected log append"));
    }

    #[tokio::test]
    async fn test_report_artifacts_upload_matches_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let artifacts_dir = temp.path().join("artifacts");
        std::fs::create_dir_all(&artifacts_dir).unwrap();
        std::fs::write(artifacts_dir.join("report.txt"), b"artifact-bytes").unwrap();

        let (url, requests) =
            spawn_recorder(|_req| (200, serde_json::json!({"stored": true}))).await;
        let client = Client::new();
        let protocol = test_protocol(&client, &url, "job-5");
        let receipt = ArtifactReceipt {
            name: "report.txt".to_string(),
            uri: "gitforge://artifact/report".to_string(),
            sha256: sha256_hex(b"artifact-bytes"),
            bytes: 14,
            media_type: Some("text/plain".to_string()),
        };

        let uploaded = report_artifacts(&protocol, Some(temp.path().to_str().unwrap()), &[receipt])
            .await
            .expect("artifact upload succeeds");
        assert_eq!(uploaded, vec![serde_json::json!({"stored": true})]);

        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].path, "/jobs/job-5/artifacts");
        assert_eq!(recorded[0].header("x-artifact-name"), Some("report.txt"));
        assert_eq!(
            recorded[0].header("x-artifact-sha256"),
            Some(sha256_hex(b"artifact-bytes").as_str())
        );
        assert_eq!(recorded[0].header("x-lease-token"), Some("lease-1"));
        assert_eq!(recorded[0].body, "artifact-bytes");
    }

    #[tokio::test]
    async fn test_report_artifacts_rejects_checksum_drift() {
        let temp = tempfile::tempdir().unwrap();
        let artifacts_dir = temp.path().join("artifacts");
        std::fs::create_dir_all(&artifacts_dir).unwrap();
        std::fs::write(artifacts_dir.join("report.txt"), b"artifact-bytes").unwrap();

        let (url, requests) =
            spawn_recorder(|_req| (200, serde_json::json!({"stored": true}))).await;
        let client = Client::new();
        let protocol = test_protocol(&client, &url, "job-5");
        let receipt = ArtifactReceipt {
            name: "report.txt".to_string(),
            uri: "gitforge://artifact/report".to_string(),
            sha256: "deadbeef".to_string(),
            bytes: 14,
            media_type: None,
        };

        let error = report_artifacts(&protocol, Some(temp.path().to_str().unwrap()), &[receipt])
            .await
            .expect_err("drifting checksums must not be uploaded");
        assert!(error.to_string().contains("checksum changed"));
        assert!(requests.lock().unwrap().is_empty(), "nothing was uploaded");
    }

    #[tokio::test]
    async fn test_report_artifacts_rejects_path_escape() {
        let temp = tempfile::tempdir().unwrap();
        let artifacts_dir = temp.path().join("artifacts");
        std::fs::create_dir_all(&artifacts_dir).unwrap();
        std::fs::write(temp.path().join("secret.txt"), b"outside").unwrap();

        let (url, requests) =
            spawn_recorder(|_req| (200, serde_json::json!({"stored": true}))).await;
        let client = Client::new();
        let protocol = test_protocol(&client, &url, "job-5");
        let receipt = ArtifactReceipt {
            name: "../secret.txt".to_string(),
            uri: "gitforge://artifact/secret".to_string(),
            sha256: sha256_hex(b"outside"),
            bytes: 7,
            media_type: None,
        };

        let error = report_artifacts(&protocol, Some(temp.path().to_str().unwrap()), &[receipt])
            .await
            .expect_err("artifact names outside the artifact root are refused");
        assert!(error.to_string().contains("escapes artifact directory"));
        assert!(requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_report_artifacts_noops_without_workspace_or_files() {
        let temp = tempfile::tempdir().unwrap();
        let (url, requests) =
            spawn_recorder(|_req| (200, serde_json::json!({"stored": true}))).await;
        let client = Client::new();
        let protocol = test_protocol(&client, &url, "job-5");
        let receipt = ArtifactReceipt {
            name: "report.txt".to_string(),
            uri: "gitforge://artifact/report".to_string(),
            sha256: sha256_hex(b"artifact-bytes"),
            bytes: 14,
            media_type: None,
        };

        let no_workspace = report_artifacts(&protocol, None, std::slice::from_ref(&receipt))
            .await
            .expect("no workspace means nothing to upload");
        let no_artifacts = report_artifacts(&protocol, Some(temp.path().to_str().unwrap()), &[])
            .await
            .expect("no artifacts means nothing to upload");

        assert!(no_workspace.is_empty());
        assert!(no_artifacts.is_empty());
        assert!(requests.lock().unwrap().is_empty());
    }

    #[test]
    fn test_bounded_receipt_text_walks_char_boundaries() {
        // A 3-byte character straddling the byte limit forces the boundary
        // walk; the result must stay valid UTF-8 and carry the marker.
        let value = format!("{}{}", "a".repeat(MAX_RECEIPT_STREAM_BYTES - 1), "日日");
        let receipt = bounded_receipt_text(&value);
        assert!(receipt.starts_with(&"a".repeat(MAX_RECEIPT_STREAM_BYTES - 1)));
        assert!(
            !receipt.contains("日"),
            "the straddling character is dropped"
        );
        assert!(receipt.contains("output truncated"));
        assert_eq!(bounded_receipt_text("ok"), "ok");
    }

    #[test]
    fn test_utf8_chunks_keeps_oversized_single_char_intact() {
        let value = "a😀b";
        let chunks = utf8_chunks(value, 2);
        assert_eq!(chunks.concat(), value);
        assert_eq!(
            chunks,
            vec!["a", "😀", "b"],
            "a char wider than the limit is never split"
        );
    }

    // ── Cancellation watch ─────────────────────────────────────────────────

    /// Serve a scripted sequence of probe responses from a local listener;
    /// the last entry repeats for any further connection.
    async fn spawn_probe_server(responses: &[(u16, &str)]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener binds");
        let addr = listener.local_addr().expect("local addr");
        let responses: Vec<(u16, String)> = responses
            .iter()
            .map(|(status, body)| (*status, (*body).to_string()))
            .collect();
        assert!(!responses.is_empty(), "at least one response is required");
        tokio::spawn(async move {
            let mut served = 0usize;
            while let Ok((mut socket, _)) = listener.accept().await {
                let (status, body) = responses[served.min(responses.len() - 1)].clone();
                served += 1;
                // Drain the request head before answering so the client's
                // write never races our response.
                let mut head = [0u8; 2048];
                let _ = socket.read(&mut head).await;
                let reason = match status {
                    200 => "OK",
                    500 => "Internal Server Error",
                    _ => "Status",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\n\
                     Content-Type: application/json\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\
                     \r\n{body}",
                    body.len(),
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    /// A stop callback that records the jobs it was asked to destroy.
    fn recording_stop(
        stopped: Arc<Mutex<Vec<JobId>>>,
    ) -> impl Fn(JobId) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
    {
        move |job_id: JobId| {
            let stopped = stopped.clone();
            Box::pin(async move {
                stopped.lock().await.push(job_id);
                Ok(())
            })
        }
    }

    fn watch_config(
        job_id: String,
        scheduler_url: String,
        orphaned: Arc<AtomicBool>,
    ) -> CancellationWatchConfig {
        CancellationWatchConfig {
            client: Client::new(),
            scheduler_url,
            job_id,
            token: None,
            orphaned,
        }
    }

    #[tokio::test]
    async fn test_cancellation_watch_stops_sandbox_on_decided_outcome() {
        // The scheduler owns the durable outcome: once it reports the job
        // decided (operator cancellation or restart recovery failing the
        // row), the sandbox must be destroyed and the execution marked
        // orphaned so post-execution reporting is skipped.
        let url = spawn_probe_server(&[
            (200, r#"{"cancelled":false}"#),
            (200, r#"{"cancelled":true}"#),
        ])
        .await;
        let job_id = uuid::Uuid::new_v4().to_string();
        let orphaned = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(Mutex::new(Vec::new()));
        run_cancellation_watch(
            watch_config(job_id.clone(), url, orphaned.clone()),
            Duration::from_millis(20),
            recording_stop(stopped.clone()),
        )
        .await;
        assert!(orphaned.load(Ordering::Relaxed));
        let destroyed = stopped.lock().await;
        assert_eq!(destroyed.len(), 1, "the sandbox is destroyed exactly once");
        assert_eq!(
            destroyed[0].to_string(),
            job_id,
            "the configured job's sandbox is the one destroyed"
        );
    }

    #[tokio::test]
    async fn test_cancellation_watch_survives_transient_probe_failure() {
        // One rejected probe is not a decision: the watch resets its failure
        // streak on the next success and only stops when the scheduler
        // actually reports the outcome decided.
        let url = spawn_probe_server(&[
            (500, r#"{"error":"unavailable"}"#),
            (200, r#"{"cancelled":false}"#),
            (200, r#"{"cancelled":true}"#),
        ])
        .await;
        let job_id = uuid::Uuid::new_v4().to_string();
        let orphaned = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(Mutex::new(Vec::new()));
        run_cancellation_watch(
            watch_config(job_id.clone(), url, orphaned.clone()),
            Duration::from_millis(20),
            recording_stop(stopped.clone()),
        )
        .await;
        assert!(orphaned.load(Ordering::Relaxed));
        let destroyed = stopped.lock().await;
        assert_eq!(destroyed.len(), 1);
        assert_eq!(destroyed[0].to_string(), job_id);
    }

    #[tokio::test]
    async fn test_cancellation_watch_stops_sandbox_after_repeated_probe_failures() {
        // A scheduler that keeps rejecting the probe cannot be asked about
        // the job's fate: after three consecutive failures the sandbox is
        // destroyed as a safety measure, but the execution is NOT marked
        // orphaned — the outcome is unknown rather than decided, so
        // post-execution reporting still runs.
        let url = spawn_probe_server(&[(500, r#"{"error":"unavailable"}"#)]).await;
        let job_id = uuid::Uuid::new_v4().to_string();
        let orphaned = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(Mutex::new(Vec::new()));
        run_cancellation_watch(
            watch_config(job_id.clone(), url, orphaned.clone()),
            Duration::from_millis(20),
            recording_stop(stopped.clone()),
        )
        .await;
        assert!(
            !orphaned.load(Ordering::Relaxed),
            "unknown outcome must not be reported as decided"
        );
        let destroyed = stopped.lock().await;
        assert_eq!(destroyed.len(), 1);
        assert_eq!(destroyed[0].to_string(), job_id);
    }

    #[tokio::test]
    async fn test_job_lease_heartbeat_stops_on_rejected_lease() {
        // A 409 means the durable lease was rotated or revoked (duplicate
        // claim, operator cancellation, restart fencing): renewing further
        // can only produce rejected requests, so the loop stops instead of
        // beating against a decided job.
        let url = spawn_probe_server(&[
            (200, r#"{"status":"alive"}"#),
            (409, r#"{"error":"invalid_job_lease"}"#),
        ])
        .await;
        let job_id = uuid::Uuid::new_v4().to_string();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_job_lease_heartbeat(
                Client::new(),
                url,
                job_id,
                RunnerId::new(),
                "lease-1".to_string(),
                None,
                Duration::from_millis(20),
            ),
        )
        .await;
        assert!(
            result.is_ok(),
            "a rejected lease must stop the job heartbeat loop"
        );
    }

    #[tokio::test]
    async fn test_job_lease_heartbeat_survives_transient_failures() {
        // Transport failures and 5xx are not decisions: the grace window
        // tolerates missed beats, so the loop keeps renewing and only a 409
        // ends it.
        let url = spawn_probe_server(&[
            (500, r#"{"error":"unavailable"}"#),
            (500, r#"{"error":"unavailable"}"#),
            (409, r#"{"error":"invalid_job_lease"}"#),
        ])
        .await;
        let job_id = uuid::Uuid::new_v4().to_string();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_job_lease_heartbeat(
                Client::new(),
                url,
                job_id,
                RunnerId::new(),
                "lease-1".to_string(),
                None,
                Duration::from_millis(20),
            ),
        )
        .await;
        assert!(
            result.is_ok(),
            "transient failures must not end the loop before the lease verdict"
        );
    }

    #[test]
    fn test_heartbeat_guard_stops_only_after_identity_rejection_budget() {
        let mut guard = HeartbeatGuard::default();
        for _ in 0..MAX_CONSECUTIVE_IDENTITY_REJECTIONS - 1 {
            assert_eq!(
                guard.observe(HeartbeatOutcome::IdentityRejected(404)),
                HeartbeatAction::Continue
            );
        }
        assert_eq!(
            guard.observe(HeartbeatOutcome::IdentityRejected(404)),
            HeartbeatAction::StopForReRegistration
        );
    }

    #[test]
    fn test_heartbeat_guard_never_stops_on_unreachable() {
        let mut guard = HeartbeatGuard::default();
        for i in 0..(MAX_CONSECUTIVE_IDENTITY_REJECTIONS * 10) as u16 {
            // Alternate transport errors and 5xx: neither is a decision.
            let outcome = if i % 2 == 0 {
                HeartbeatOutcome::Unreachable(None)
            } else {
                HeartbeatOutcome::Unreachable(Some(503))
            };
            assert_eq!(guard.observe(outcome), HeartbeatAction::Continue);
        }
        assert_eq!(
            guard.unreachable_streak,
            MAX_CONSECUTIVE_IDENTITY_REJECTIONS * 10
        );
    }

    #[test]
    fn test_heartbeat_guard_success_resets_both_counts() {
        let mut guard = HeartbeatGuard::default();
        for _ in 0..MAX_CONSECUTIVE_IDENTITY_REJECTIONS - 1 {
            guard.observe(HeartbeatOutcome::IdentityRejected(401));
        }
        guard.observe(HeartbeatOutcome::Unreachable(Some(500)));
        assert_eq!(
            guard.observe(HeartbeatOutcome::Delivered),
            HeartbeatAction::Continue
        );
        assert_eq!(guard.identity_rejections, 0);
        assert_eq!(guard.unreachable_streak, 0);
    }

    #[test]
    fn test_heartbeat_guard_unreachable_does_not_rescue_identity() {
        // "Consecutive" means no delivered heartbeat in between: an outage
        // bridging two rejections must not let a bad identity live forever.
        let mut guard = HeartbeatGuard::default();
        for _ in 0..MAX_CONSECUTIVE_IDENTITY_REJECTIONS - 1 {
            guard.observe(HeartbeatOutcome::IdentityRejected(403));
        }
        for _ in 0..50 {
            guard.observe(HeartbeatOutcome::Unreachable(None));
        }
        assert_eq!(
            guard.observe(HeartbeatOutcome::IdentityRejected(403)),
            HeartbeatAction::StopForReRegistration
        );
    }

    #[test]
    fn test_heartbeat_guard_identity_rejection_ends_unreachable_streak() {
        // Contact was re-established (and refused us): the unreachable
        // streak is over even though the runner is not healthy.
        let mut guard = HeartbeatGuard::default();
        for _ in 0..2 * UNREACHABLE_WARN_EVERY {
            guard.observe(HeartbeatOutcome::Unreachable(None));
        }
        guard.observe(HeartbeatOutcome::IdentityRejected(401));
        assert_eq!(guard.unreachable_streak, 0);
        assert_eq!(guard.identity_rejections, 1);
    }
}

/// The runner half of the store-backed legacy-orphan rule.
///
/// These tests pin both ends of the wire: the request the runner sends
/// (method, path, credential, body) and the way it reads the answer. The
/// fail-closed contract is the point: every way the lookup can fail must
/// leave every id `unknown`, because `unknown` is the only answer that
/// never authorises a container removal.
#[cfg(test)]
mod store_lookup_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve exactly one HTTP request with `response` and hand back the
    /// raw request text the client sent.
    async fn spawn_stub(response: String) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&request).to_string();
                let Some(header_end) = text.find("\r\n\r\n") else {
                    continue;
                };
                let content_length = text[..header_end]
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("content-length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                if text.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
            String::from_utf8_lossy(&request).to_string()
        });
        (format!("http://{address}"), handle)
    }

    fn http_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn resolver_for(url: &str) -> SchedulerJobExistence {
        SchedulerJobExistence::new(&StoreLookup {
            scheduler_url: url.to_string(),
            scheduler_token: Arc::from("runner-secret"),
        })
        .expect("resolver")
    }

    /// The runner asks the scheduler's bulk endpoint with its own bearer
    /// credential, and reads the answer back per id.
    #[tokio::test]
    async fn the_resolver_asks_the_scheduler_with_the_runner_credential() {
        let body = serde_json::json!({
            "states": { "id-a": "absent", "id-b": "present" }
        })
        .to_string();
        let (url, handle) = spawn_stub(http_response("200 OK", &body)).await;
        let resolver = resolver_for(&url);
        let ids = vec!["id-a".to_string(), "id-b".to_string()];
        let states = resolver.resolve(&ids).await;
        let request = handle.await.unwrap();
        let lowered = request.to_lowercase();
        assert!(
            lowered.starts_with("post /jobs/existence "),
            "unexpected request line: {request}"
        );
        assert!(
            lowered.contains("authorization: bearer runner-secret"),
            "the runner credential must authorize the lookup: {request}"
        );
        assert!(
            lowered.contains("\"id-a\""),
            "the requested ids must travel in the body: {request}"
        );
        assert_eq!(states.get("id-a"), Some(&JobRowState::Absent));
        assert_eq!(states.get("id-b"), Some(&JobRowState::Present));
    }

    /// A refused lookup is not evidence of absence: every id stays
    /// `unknown`.
    #[tokio::test]
    async fn a_refused_lookup_leaves_every_id_unknown() {
        let (url, handle) = spawn_stub(http_response(
            "500 Internal Server Error",
            &serde_json::json!({ "error": "boom" }).to_string(),
        ))
        .await;
        let resolver = resolver_for(&url);
        let ids = vec!["id-a".to_string(), "id-b".to_string()];
        let states = resolver.resolve(&ids).await;
        let _ = handle.await.unwrap();
        assert!(states.values().all(|state| *state == JobRowState::Unknown));
    }

    /// An unparsable answer is not evidence of absence either.
    #[tokio::test]
    async fn an_unparsable_answer_leaves_every_id_unknown() {
        let (url, handle) = spawn_stub(http_response("200 OK", "not json at all")).await;
        let resolver = resolver_for(&url);
        let ids = vec!["id-a".to_string()];
        let states = resolver.resolve(&ids).await;
        let _ = handle.await.unwrap();
        assert!(states.values().all(|state| *state == JobRowState::Unknown));
    }

    /// An unreachable scheduler is the same contract: the lookup fails, so
    /// every id stays `unknown` and every container is retained.
    #[tokio::test]
    async fn an_unreachable_scheduler_leaves_every_id_unknown() {
        let resolver = resolver_for("http://127.0.0.1:1");
        let ids = vec!["id-a".to_string(), "id-b".to_string()];
        let states = resolver.resolve(&ids).await;
        assert!(states.values().all(|state| *state == JobRowState::Unknown));
    }
}
