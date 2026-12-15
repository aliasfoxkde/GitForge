//! Defer-reason allowlist for pipeline job skip/defer decisions.
//!
//! Pipeline jobs may carry a `defer_reason` that gates execution until a
//! condition is met (for example, a release gate or a manual approval).
//! The allowlist is read from the `GITFORGE_DEFER_REASONS` environment
//! variable, a comma-delimited list of strings. An empty variable or
//! `default` falls back to a built-in set of well-known reasons. Any
//! defer reason not in the allowlist causes the trigger to fail
//! terminally, preventing ad-hoc reasons from silently holding a run
//! forever.

use std::collections::HashSet;

/// Built-in defer reasons that are always accepted when no explicit
/// allowlist is configured.
const DEFAULT_DEFER_REASONS: &[&str] = &[
    "pending-approval",
    "release-gate",
    "external-review",
    "blocked-dependency",
    "manual-trigger",
];

/// A validated set of defer reasons accepted by this deployment.
#[derive(Debug, Clone)]
pub struct DeferReasonAllowlist {
    reasons: HashSet<String>,
}

impl DeferReasonAllowlist {
    /// Build the allowlist from the environment.
    ///
    /// When `GITFORGE_DEFER_REASONS` is unset, empty, or contains the
    /// single value `"default"`, the built-in set is used. Otherwise the
    /// comma-separated values are trimmed, deduplicated, and returned.
    pub fn from_env() -> Self {
        let value = std::env::var("GITFORGE_DEFER_REASONS").unwrap_or_default();

        if value.is_empty() || value.trim() == "default" {
            return Self {
                reasons: DEFAULT_DEFER_REASONS
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            };
        }

        let reasons: HashSet<String> = value
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        Self { reasons }
    }

    /// Check whether a defer reason is permitted.
    pub fn is_allowed(&self, reason: &str) -> bool {
        self.reasons.contains(reason)
    }

    /// Return all configured defer reasons as a sorted vec, for logging
    /// and configuration audits.
    pub fn list(&self) -> Vec<String> {
        let mut reasons: Vec<String> = self.reasons.iter().cloned().collect();
        reasons.sort();
        reasons
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    #[test]
    fn test_from_env_defaults_when_unset() {
        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::remove_var("GITFORGE_DEFER_REASONS");
        let allowlist = DeferReasonAllowlist::from_env();
        assert!(allowlist.is_allowed("pending-approval"));
        assert!(!allowlist.is_allowed("unknown-reason"));
    }

    #[test]
    fn test_from_env_accepts_explicit_list() {
        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::set_var("GITFORGE_DEFER_REASONS", "release-gate, manual-trigger");
        let allowlist = DeferReasonAllowlist::from_env();
        assert!(allowlist.is_allowed("release-gate"));
        assert!(allowlist.is_allowed("manual-trigger"));
        assert!(!allowlist.is_allowed("pending-approval"));

        std::env::remove_var("GITFORGE_DEFER_REASONS");
    }

    #[test]
    fn test_from_env_default_keyword_uses_builtins() {
        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::set_var("GITFORGE_DEFER_REASONS", "default");
        let allowlist = DeferReasonAllowlist::from_env();
        assert!(allowlist.is_allowed("pending-approval"));

        std::env::remove_var("GITFORGE_DEFER_REASONS");
    }

    #[test]
    fn test_from_env_ignores_whitespace_and_empty_entries() {
        let _guard = ENV_MUTEX.lock().unwrap();
        std::env::set_var("GITFORGE_DEFER_REASONS", "  ,release-gate,,  ,");
        let allowlist = DeferReasonAllowlist::from_env();
        assert!(allowlist.is_allowed("release-gate"));
        assert_eq!(allowlist.list().len(), 1);

        std::env::remove_var("GITFORGE_DEFER_REASONS");
    }
}
