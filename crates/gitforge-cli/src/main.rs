//! GitForge CLI
//!
//! Local-first Git platform client for GitForge.

use anyhow::{Context, Result};
use clap::Parser;
use clap::Subcommand;
use std::path::PathBuf;
use std::process::Command;

mod admin;
mod client;
mod config;
mod review;
mod sync;

pub use client::GitForgeClient;
pub use config::Config;

const AUTH_LOGIN_USAGE: &str = "gitforge auth --login <username>";
const ACCESS_TOKEN_RENEWAL_LEAD_SECS: i64 = 10 * 60;

/// Scope selected for the local quality gate. A missing graph or an
/// unrecognized/empty change set always selects the full workspace so the
/// gate cannot accidentally skip checks (#340 fail-closed policy).
#[derive(Debug, Clone, PartialEq, Eq)]
enum CheckScope {
    Workspace,
    Packages(Vec<String>),
}

fn select_check_scope(
    graph: Option<&gitforge_graph::DependencyGraph>,
    changed_files: &[String],
    full: bool,
) -> CheckScope {
    let Some(graph) = graph else {
        return CheckScope::Workspace;
    };
    if full || changed_files.is_empty() {
        return CheckScope::Workspace;
    }
    let affected = graph.affected_crates(changed_files);
    if affected.is_empty() {
        CheckScope::Workspace
    } else {
        CheckScope::Packages(affected)
    }
}

fn check_failure(name: &str, status: std::io::Result<std::process::ExitStatus>) -> Option<String> {
    match status {
        Ok(status) if status.success() => None,
        Ok(status) => Some(format!(
            "{name} failed (exit {})",
            status.code().unwrap_or(-1)
        )),
        Err(error) => Some(format!("{name} could not run: {error}")),
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "gitforge",
    version = "0.3.0",
    about = "GitForge CLI - Local-first Git platform client",
    long_about = None,
    after_help = "For more information, see https://github.com/aliasfoxkde/GitForge"
)]
pub struct Cli {
    /// Enable verbose output
    #[arg(short, long)]
    verbose: bool,

    /// GitForge server URL
    #[arg(short, long)]
    server: Option<String>,

    /// Authentication token
    #[arg(short, long)]
    token: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug, Clone)]
#[allow(non_camel_case_types)]
enum Commands {
    /// Authentication and user management
    Auth {
        /// Login with username
        #[arg(long)]
        login: Option<String>,
        /// Logout and clear credentials
        #[arg(long)]
        logout: bool,
        /// Show current authentication status
        #[arg(long)]
        status: bool,
        /// Show user info
        #[arg(long)]
        whoami: bool,
    },
    /// Local first-administrator bootstrap
    Admin {
        /// Create the first administrator in DATABASE_URL
        #[arg(long)]
        bootstrap: bool,
        /// Administrator username
        #[arg(long, requires = "bootstrap")]
        username: Option<String>,
        /// Administrator email
        #[arg(long, requires = "bootstrap")]
        email: Option<String>,
        /// Explicitly confirm local first-admin creation
        #[arg(long, requires = "bootstrap")]
        confirm: bool,
    },
    /// Repository operations
    Repo {
        /// List all repositories
        #[arg(short, long)]
        list: bool,
        /// Create a new repository
        #[arg(short, long)]
        create: Option<String>,
        /// Show repository information
        #[arg(short, long)]
        info: Option<String>,
        /// Delete a repository
        #[arg(short, long)]
        delete: Option<String>,
        /// Clone a repository to local directory
        #[arg(long)]
        clone: Option<String>,
        /// Initialize a local directory as a GitForge repo
        #[arg(long)]
        init: Option<String>,
        /// Show the ref-update policy of owner/name (#240)
        #[arg(long)]
        policy: Option<String>,
        /// Update the ref-update policy of owner/name (#240)
        #[arg(long)]
        set_policy: Option<String>,
        /// Required check pipeline names, comma-separated (with --set-policy)
        #[arg(long)]
        required_checks: Option<String>,
        /// Non-fast-forward denial for --set-policy (true or false)
        #[arg(long)]
        deny_non_fast_forward: Option<bool>,
        /// Show the aggregated commit status of owner/name (#240)
        #[arg(long)]
        commit_status: Option<String>,
        /// Commit hash for --commit-status
        #[arg(long)]
        commit: Option<String>,
    },
    /// Git operations (wrapper for standard git with GitForge remote)
    Git {
        /// Initialize a new git repository with GitForge remote
        #[arg(long)]
        init: Option<String>,
        /// Clone a repository
        #[arg(long)]
        clone: Option<String>,
        /// Show working tree status
        #[arg(long)]
        status: bool,
        /// Push commits to remote
        #[arg(long)]
        push: bool,
        /// Pull commits from remote
        #[arg(long)]
        pull: bool,
        /// Add files to staging
        #[arg(long)]
        add: Option<String>,
        /// Commit changes
        #[arg(long)]
        commit: Option<String>,
        /// Show commit history
        #[arg(long)]
        log: bool,
        /// Show remote information
        #[arg(long)]
        remote: bool,
    },
    /// Pipeline/CI-CD operations
    Pipeline {
        /// List all pipelines
        #[arg(short, long)]
        list: bool,
        /// Show pipeline details
        #[arg(short, long)]
        show: Option<String>,
        /// Trigger a pipeline run
        #[arg(short, long)]
        run: Option<String>,
        /// Branch, tag, or commit for --run (default: HEAD)
        #[arg(long = "ref", requires = "run")]
        ref_: Option<String>,
        /// Watch a pipeline run until it reaches a terminal state
        #[arg(short, long)]
        watch: Option<String>,
        /// Create a pipeline for owner/name from the --file definition
        #[arg(short, long)]
        create: Option<String>,
        /// Pipeline definition file for --create (default: .gitforge.yml)
        #[arg(long, requires = "create")]
        file: Option<String>,
        /// Delete a pipeline (deactivated when it has run history)
        #[arg(short, long)]
        delete: Option<String>,
    },
    /// Runner agent management
    Runner {
        /// List registered runners
        #[arg(short, long)]
        list: bool,
        /// Show runner information
        #[arg(short, long)]
        info: Option<String>,
        /// Register a new runner
        #[arg(short, long)]
        register: Option<String>,
        /// Set runner capacity (number of concurrent jobs)
        #[arg(long)]
        capacity: Option<i32>,
        /// Deregister a runner
        #[arg(long)]
        deregister: Option<String>,
        /// Pause a runner's scheduling
        #[arg(long)]
        pause: Option<String>,
        /// Resume a paused runner's scheduling
        #[arg(long)]
        resume: Option<String>,
    },
    /// Cloud sync operations
    Sync {
        /// Show sync status
        #[arg(short, long)]
        status: bool,
        /// Push local state to remote
        #[arg(short, long)]
        push: bool,
        /// Pull remote state to local
        #[arg(long)]
        pull: bool,
        /// Initialize local storage
        #[arg(long)]
        init: Option<String>,
    },
    /// Dependency-graph-scoped quality gate and incremental test selection
    Check {
        /// Run the fast local gate (default)
        #[arg(long)]
        fast: bool,
        /// Scope checks to changed files only
        #[arg(long)]
        changed: bool,
        /// Run full workspace checks regardless of the graph
        #[arg(long)]
        full: bool,
        /// Reuse prior test results whose inputs are fingerprint-identical
        #[arg(long)]
        reuse: bool,
    },
    /// AI code review
    Review {
        /// Review staged changes (default)
        #[arg(long)]
        staged: bool,
        /// Use the provided diff text directly (requires --diff)
        #[arg(long)]
        diff: bool,
        /// Diff content (used with --diff flag)
        #[arg(long)]
        diff_content: Option<String>,
        /// Review changes against a specific base (e.g., main, HEAD~1)
        #[arg(long)]
        base: Option<String>,
        /// Git ref to review (branch, tag, SHA)
        #[arg(long)]
        target: Option<String>,
        /// Additional context (commit message, PR description)
        #[arg(long)]
        context: Option<String>,
        /// AI provider to use
        #[arg(long, default_value = "anthropic")]
        provider: String,
        /// Include verbose output
        #[arg(short, long)]
        verbose: bool,
    },
}

fn run_git(args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .context("failed to execute git")?;
    if !output.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Poll a pipeline run until it reaches a terminal status.
///
/// Bounded so a wedged orchestrator cannot hang the CLI forever: 900
/// polls at a 2-second interval is a 30-minute watch window.
const WATCH_POLL_SECS: u64 = 2;
const WATCH_MAX_POLLS: u64 = 900;

async fn watch_pipeline_run(client: &GitForgeClient, run_id: &str) -> Result<String> {
    let terminal = ["succeeded", "failed", "cancelled"];
    for _ in 0..WATCH_MAX_POLLS {
        let run = client.get_pipeline_run(run_id).await?;
        println!("   run {} — {}", run.id, run.status);
        if terminal.contains(&run.status.as_str()) {
            if let Some(error) = &run.error {
                println!("   reason: {error}");
            }
            return Ok(run.status);
        }
        tokio::time::sleep(std::time::Duration::from_secs(WATCH_POLL_SECS)).await;
    }
    anyhow::bail!("run {run_id} did not reach a terminal state within the watch window")
}

/// Reduce a repo-create argument to the bare repository name.
///
/// The API derives the owner from the auth token, so `--create` accepts
/// either `name` or `owner/name`; only the final segment names the
/// repository. Passing the full path through would store `owner/name` as
/// the name and make the repo unresolvable for git serving.
fn bare_repo_name(arg: &str) -> &str {
    arg.trim_matches('/').rsplit('/').next().unwrap_or(arg)
}

/// Renew the stored session when the JWT is missing or about to lapse.
///
/// The durable secret is the 30-day refresh credential persisted at
/// login; the JWT it mints is a 24-hour bearer. Renewing here — before
/// any command runs — is what keeps credentials valid across reboots
/// and idle periods without re-running `gitforge auth --login`.
/// Renewal rotates the credential server-side, so the new pair is
/// persisted before the command proceeds.
async fn renew_session(server: &str, config: &mut Config) -> Result<()> {
    use chrono::{DateTime, Utc};

    // Legacy credentials (pre-refresh servers) carry no renew path; the
    // normal 401 hint still directs a re-login at expiry.
    let Some(stored_refresh) = config.refresh_token.clone() else {
        return Ok(());
    };
    let stored_token = config.token.clone();

    let needs_renewal = match config
        .token_expires_at
        .as_deref()
        .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
    {
        Some(expires_at) => {
            expires_at.with_timezone(&Utc)
                < Utc::now() + chrono::Duration::seconds(ACCESS_TOKEN_RENEWAL_LEAD_SECS)
        }
        // No recorded expiry means the stored JWT's lifetime is unknown;
        // attempting one renewal is cheaper than a doomed request.
        None => true,
    };
    if !needs_renewal {
        return Ok(());
    }

    let client = GitForgeClient::new(server, None);
    match client.refresh(&stored_refresh).await {
        Ok(response) => {
            config.token = Some(response.token);
            config.token_expires_at =
                Some((Utc::now() + chrono::Duration::seconds(response.expires_in)).to_rfc3339());
            if let Some(rotated) = response.refresh_token {
                config.refresh_token = Some(rotated);
            }
            if let Some(refresh_expires_in) = response.refresh_expires_in {
                config.refresh_expires_at =
                    Some((Utc::now() + chrono::Duration::seconds(refresh_expires_in)).to_rfc3339());
            }
            config.save()?;
        }
        Err(error) => {
            // A definitive server rejection means the credential this
            // command used is dead. It does NOT mean the session is dead:
            // the refresh credential rotates on use, so two concurrent
            // commands race — one rotates it and writes the new pair, the
            // other is rejected. Wiping the stored pair in that case logged
            // the user out even though a valid access token had just been
            // written, and it also discarded the very credential the
            // winning command had saved. The reset therefore happens only
            // when the file still holds exactly the pair this command
            // used; if it has changed, another command has already renewed
            // the session and its credentials win.
            if error.to_string().contains("401") {
                let current = Config::load().unwrap_or_default();
                let unchanged = current.refresh_token.as_deref() == Some(stored_refresh.as_str())
                    && current.token.as_deref() == stored_token.as_deref();
                if unchanged {
                    config.token = None;
                    config.token_expires_at = None;
                    config.refresh_token = None;
                    config.refresh_expires_at = None;
                    if let Err(save_error) = config.save() {
                        tracing::warn!("failed to persist credential reset: {save_error}");
                    }
                } else {
                    tracing::debug!(
                        "refresh rejected, but the stored credentials changed underneath this command; keeping the renewed session"
                    );
                    *config = current;
                }
            }
        }
    }
    Ok(())
}

/// Run the CLI command handler (extracted for testing)
pub async fn run_cli(cli: Cli) -> Result<()> {
    let mut config = Config::load().unwrap_or_default();
    let server = cli.server.unwrap_or_else(|| config.server_url.clone());
    if let Err(error) = renew_session(&server, &mut config).await {
        tracing::debug!("session renewal skipped: {error}");
    }
    let token = cli.token.or_else(|| config.token.clone());

    match &cli.command {
        Commands::Auth {
            login,
            logout,
            status,
            whoami,
        } => {
            let api_client = GitForgeClient::new(&server, token.clone());

            if let Some(username) = login {
                // Username is a public identity echoed back by /auth/status,
                // not a credential; the password itself is never logged.
                println!("🔐 Authenticating as {username} to {server}"); // codeql[rust/cleartext-logging] : username is not a secret
                println!("   Enter password: ");

                // Read password from stdin
                let password = rpassword::read_password().unwrap_or_default();

                match api_client.login(username, &password).await {
                    Ok(response) => {
                        println!("✅ Login successful!");
                        println!(
                            "   Access token expires in {} seconds ({} hours)",
                            response.expires_in,
                            response.expires_in / 3_600
                        );
                        if let Some(refresh_expires_in) = response.refresh_expires_in {
                            println!(
                                "   Automatic renewal: enabled; the CLI refreshes when a command runs with {} minutes left",
                                ACCESS_TOKEN_RENEWAL_LEAD_SECS / 60
                            );
                            println!(
                                "   Each successful renewal rotates credentials and extends the session by {} days",
                                refresh_expires_in / 86_400
                            );
                        } else {
                            println!(
                                "   Automatic renewal: unavailable; log in again when this token expires"
                            );
                        }
                        println!();

                        // Save token to config
                        let mut config = config.clone();
                        // An explicit --server used for login must become the
                        // configured endpoint too, or later commands silently
                        // fall back to the previous server URL.
                        config.server_url = server.clone();
                        config.token = Some(response.token);
                        config.token_expires_at = Some(
                            (chrono::Utc::now() + chrono::Duration::seconds(response.expires_in))
                                .to_rfc3339(),
                        );
                        config.refresh_token = response.refresh_token;
                        if let Some(refresh_expires_in) = response.refresh_expires_in {
                            config.refresh_expires_at = Some(
                                (chrono::Utc::now()
                                    + chrono::Duration::seconds(refresh_expires_in))
                                .to_rfc3339(),
                            );
                        }
                        if let Err(e) = config.save() {
                            tracing::warn!("Failed to save token: {}", e);
                        }
                    }
                    Err(e) => {
                        println!("❌ Login failed: {e}");
                        println!("   Please check your username and password.");
                    }
                }
            } else if *logout {
                // Revoke the refresh credential server-side first so the
                // dead credential can't be replayed; a server outage must
                // not block a local logout, so that call is best-effort.
                let mut config = config.clone();
                if let Some(refresh_token) = config.refresh_token.take() {
                    let revoker = GitForgeClient::new(&server, None);
                    if let Err(e) = revoker.logout(&refresh_token).await {
                        println!("⚠️  Server-side revocation skipped: {e}");
                    }
                }
                config.token = None;
                config.token_expires_at = None;
                config.refresh_expires_at = None;
                if let Err(e) = config.save() {
                    println!("⚠️  Warning: Failed to clear credentials: {e}");
                }
                println!("👋 Logged out. Credentials cleared.");
                println!("   Run `{AUTH_LOGIN_USAGE}` to authenticate again.");
            } else if *status {
                match api_client.auth_status().await {
                    Ok(status) => {
                        if status.authenticated {
                            println!("✅ Authenticated to {server}");
                            println!("   Username: {}", status.username.unwrap_or_default()); // codeql[rust/cleartext-logging] : username is a public identity, not a credential
                            if let Some(role) = status.role {
                                println!("   Role: {role}");
                            }
                            match (config.token_expires_at.as_deref(), &config.refresh_token) {
                                (Some(expires_at), Some(_)) => {
                                    println!("   JWT expires: {expires_at}");
                                    println!(
                                        "   Automatic renewal: enabled ({}-minute window before CLI commands)",
                                        ACCESS_TOKEN_RENEWAL_LEAD_SECS / 60
                                    );
                                    println!("   Successful renewals extend the session window.");
                                    if let Some(stamp) = &config.refresh_expires_at {
                                        println!("   Refresh credential expires: {stamp}");
                                    }
                                }
                                (Some(expires_at), None) => {
                                    println!("   JWT expires: {expires_at}");
                                    println!(
                                        "   No refresh credential stored — re-login to enable \
                                         automatic renewal."
                                    );
                                }
                                (None, Some(_)) => {
                                    println!("   Renewal credential stored (expiry unknown).");
                                }
                                (None, None) => {}
                            }
                        } else {
                            println!("❌ Not authenticated.");
                            if let Some(msg) = status.message {
                                println!("   Reason: {msg}");
                            }
                            println!("   Run `{AUTH_LOGIN_USAGE}` to authenticate.");
                        }
                    }
                    Err(e) => {
                        println!("❌ Failed to check auth status: {e}");
                        if token.is_some() {
                            println!("   You have a token but the server may be unreachable.");
                        }
                    }
                }
            } else if *whoami {
                match api_client.auth_status().await {
                    Ok(status) => {
                        if status.authenticated {
                            println!("👤 Authenticated user");
                            println!("   Server: {server}");
                            println!("   User ID: {}", status.user_id.unwrap_or_default());
                            println!("   Username: {}", status.username.unwrap_or_default()); // codeql[rust/cleartext-logging] : username is a public identity, not a credential
                            if let Some(role) = status.role {
                                println!("   Role: {role}");
                            }
                        } else {
                            println!("❌ Not authenticated.");
                        }
                    }
                    Err(e) => {
                        println!("❌ Failed to get user info: {e}");
                    }
                }
            }
        }

        Commands::Admin {
            bootstrap,
            username,
            email,
            confirm,
        } => {
            if !bootstrap {
                anyhow::bail!(
                    "select an administrative operation; currently supported: --bootstrap"
                );
            }
            let database_url = std::env::var("DATABASE_URL")
                .context("DATABASE_URL is required for local administrator bootstrap")?;
            let username = username
                .as_deref()
                .context("--username is required with --bootstrap")?;
            let email = email
                .as_deref()
                .context("--email is required with --bootstrap")?;
            let password = rpassword::prompt_password("Administrator password: ")?;
            let _user =
                admin::bootstrap_first_admin(&database_url, username, email, &password, *confirm)
                    .await?;
            println!("✅ First administrator created successfully.");
            println!("   Run `{AUTH_LOGIN_USAGE}` to obtain a session token.");
        }

        Commands::Repo {
            list,
            create,
            info,
            delete,
            clone,
            init,
            policy,
            set_policy,
            required_checks,
            deny_non_fast_forward,
            commit_status,
            commit,
        } => {
            let api_client = GitForgeClient::new(&server, token.clone());

            if *list {
                match api_client.list_repos().await {
                    Ok(repos) => {
                        println!("📦 Repositories on {server}:");
                        println!();
                        if repos.is_empty() {
                            println!("  No repositories found.");
                        } else {
                            for repo in repos {
                                println!(
                                    "  {:20} - {} [{}]",
                                    repo.name, repo.git_path, repo.visibility
                                );
                            }
                        }
                        println!();
                        println!("  Run `gitforge repo create <name>` to create a new repository.");
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(name) = create {
                let bare = bare_repo_name(name.as_str());
                if bare != name.as_str() {
                    println!(
                        "   Owner prefix given — creating repository '{bare}' (owner comes from your credentials)"
                    );
                }
                println!("📦 Creating repository '{bare}'...");
                match api_client
                    .create_repo(bare, Some("private".to_string()))
                    .await
                {
                    Ok(repo) => {
                        println!("✅ Repository created successfully!");
                        println!("   ID: {}", repo.id);
                        println!("   Name: {}", repo.name);
                        println!("   Visibility: {}", repo.visibility);
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(id) = info {
                match api_client.get_repo(id).await {
                    Ok(repo) => {
                        println!("📋 Repository: {}", repo.name);
                        println!("   ID: {}", repo.id);
                        println!("   Owner: {}", repo.owner_id);
                        println!("   Visibility: {}", repo.visibility);
                        println!("   Git Path: {}", repo.git_path);
                        println!("   Created: {}", repo.created_at);
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(id) = delete {
                println!("⚠️  Deleting repository '{id}'...");
                println!("   This action is irreversible!");
                match api_client.delete_repo(id).await {
                    Ok(()) => {
                        println!("✅ Repository deleted successfully.");
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(url_or_name) = clone {
                println!("📥 Cloning repository...");
                println!("   Source: {url_or_name}");
                println!("   (Use `gitforge git clone <repo>` for actual cloning)");
            } else if let Some(owner_repo) = policy {
                match api_client.get_repo_policy(owner_repo.as_str()).await {
                    Ok(policy) => {
                        println!("📋 Ref-update policy for {owner_repo}:");
                        if policy.required_checks.is_empty() {
                            println!("   Required checks: (none — branch pushes are not gated)");
                        } else {
                            println!("   Required checks: {}", policy.required_checks.join(", "));
                        }
                        println!(
                            "   Deny non-fast-forward: {}",
                            if policy.deny_non_fast_forward {
                                "yes"
                            } else {
                                "no"
                            }
                        );
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(owner_repo) = set_policy {
                let required_checks = required_checks.as_ref().map(|csv| {
                    csv.split(',')
                        .map(|name| name.trim().to_string())
                        .filter(|name| !name.is_empty())
                        .collect::<Vec<_>>()
                });
                match api_client
                    .update_repo_policy(
                        owner_repo.as_str(),
                        required_checks,
                        *deny_non_fast_forward,
                    )
                    .await
                {
                    Ok(policy) => {
                        println!("✅ Ref-update policy updated for {owner_repo}:");
                        if policy.required_checks.is_empty() {
                            println!("   Required checks: (none — branch pushes are not gated)");
                        } else {
                            println!("   Required checks: {}", policy.required_checks.join(", "));
                        }
                        println!(
                            "   Deny non-fast-forward: {}",
                            if policy.deny_non_fast_forward {
                                "yes"
                            } else {
                                "no"
                            }
                        );
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(owner_repo) = commit_status {
                let Some(sha) = commit.as_deref() else {
                    return Err(anyhow::anyhow!("--commit-status requires --commit <sha>"));
                };
                match api_client.get_commit_status(owner_repo.as_str(), sha).await {
                    Ok(status) => {
                        println!("📋 Commit status for {owner_repo}@{}:", status.commit);
                        for check in &status.required_checks {
                            let state = check.status.as_deref().unwrap_or("never run");
                            let mark = if check.status.as_deref() == Some("succeeded") {
                                "✅"
                            } else {
                                "❌"
                            };
                            println!("   {mark} {} — {state}", check.check);
                        }
                        if status.required_checks.is_empty() {
                            println!("   (no required checks configured)");
                        }
                        println!(
                            "   Satisfied: {}",
                            if status.satisfied { "yes" } else { "no" }
                        );
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(path) = init {
                println!("🔧 Initializing directory as GitForge repository...");
                println!("   Path: {path}");
                println!("   (API not yet wired)");
            }
        }

        Commands::Git {
            init,
            clone,
            status,
            push,
            pull,
            add,
            commit,
            log,
            remote,
        } => {
            if let Some(path) = init {
                let dir = PathBuf::from(path);
                println!("🔧 Initializing Git repository at {}...", dir.display());
                println!("   Adding GitForge remote...");
                println!("   (Actual git init would be performed here)");
            } else if let Some(url) = clone {
                println!("📥 Cloning from {url}...");
                println!("   This will clone the repository to the current directory.");
                println!("   (Actual git clone would be performed here)");
                println!();
                println!("   GitForge supports:");
                println!("   - HTTPS cloning via GitForge API");
                println!("   - SSH cloning via git-server service");
            } else if *status {
                print!("{}", run_git(&["status", "--short", "--branch"])?);
            } else if *push {
                println!("⬆️  Pushing to remote...");
                println!("   (Actual git push would be performed here)");
            } else if *pull {
                println!("⬇️  Pulling from remote...");
                println!("   (Actual git pull would be performed here)");
            } else if let Some(files) = add {
                if files == "." {
                    println!("📝 Staging all changes...");
                } else {
                    println!("📝 Staging: {files}");
                }
                println!("   (Actual git add would be performed here)");
            } else if let Some(msg) = commit {
                println!("💾 Committing...");
                println!("   Message: {msg}");
                println!("   (Actual git commit would be performed here)");
            } else if *log {
                print!("{}", run_git(&["log", "-5", "--oneline", "--decorate"])?);
            } else if *remote {
                print!("{}", run_git(&["remote", "-v"])?);
            }
        }

        Commands::Pipeline {
            list,
            show,
            run,
            ref_: cli_ref,
            watch,
            create,
            file: create_file,
            delete,
        } => {
            let api_client = GitForgeClient::new(&server, token.clone());

            if *list {
                match api_client.list_pipelines().await {
                    Ok(pipelines) => {
                        println!("⚙️  Pipelines on {server}:");
                        println!();
                        if pipelines.is_empty() {
                            println!("  No pipelines found.");
                        } else {
                            for pipeline in pipelines {
                                let status = if pipeline.enabled {
                                    "active"
                                } else {
                                    "disabled"
                                };
                                println!(
                                    "  {:20} - {} [{}]",
                                    pipeline.name, pipeline.repo_id, status
                                );
                            }
                        }
                        println!();
                        println!("  Run `gitforge pipeline create <name>` to create a pipeline.");
                    }
                    Err(e) => {
                        anyhow::bail!("failed to list pipelines: {e}");
                    }
                }
            } else if let Some(id) = show {
                match api_client.get_pipeline(id).await {
                    Ok(pipeline) => {
                        println!("⚙️  Pipeline: {}", pipeline.name);
                        println!("   ID: {}", pipeline.id);
                        println!("   Repository: {}", pipeline.repo_id);
                        println!("   Enabled: {}", pipeline.enabled);
                    }
                    Err(e) => {
                        anyhow::bail!("failed to fetch pipeline {id}: {e}");
                    }
                }
            } else if let Some(id) = run {
                match api_client.run_pipeline(id, cli_ref.as_deref()).await {
                    Ok(triggered) => {
                        println!("🚀 Triggered pipeline: {id}");
                        match triggered.pipeline_run_id {
                            Some(run_id) => {
                                println!("   Run: {run_id}");
                                println!("   Watch it: gitforge pipeline --watch {run_id}");
                            }
                            None => {
                                anyhow::bail!(
                                    "pipeline {id} accepted the trigger, but the orchestrator \
                                     did not schedule a run (pipeline may not be registered \
                                     with the scheduler)"
                                );
                            }
                        }
                    }
                    Err(e) => anyhow::bail!("failed to trigger pipeline {id}: {e}"),
                }
            } else if let Some(run_id) = watch {
                match watch_pipeline_run(&api_client, run_id).await {
                    Ok(status) => {
                        println!("👁️  Run {run_id} finished: {status}");
                        if status != "succeeded" {
                            anyhow::bail!("run {run_id} finished with status: {status}");
                        }
                    }
                    Err(e) => anyhow::bail!("failed to watch run {run_id}: {e}"),
                }
            } else if let Some(repo) = create {
                let path = create_file.as_deref().unwrap_or(".gitforge.yml");
                match tokio::fs::read_to_string(path).await {
                    Ok(config) => match api_client.create_pipeline(repo, &config).await {
                        Ok(pipeline) => {
                            println!("⚙️  Created pipeline '{}' for {repo}", pipeline.name);
                            println!("   ID: {}", pipeline.id);
                            println!("   Run it: gitforge pipeline --run {}", pipeline.id);
                        }
                        Err(e) => anyhow::bail!("failed to create pipeline: {e}"),
                    },
                    Err(e) => anyhow::bail!("failed to read {path}: {e}"),
                }
            } else if let Some(id) = delete {
                match api_client.delete_pipeline(id).await {
                    Ok(body) => {
                        let message = body
                            .get("message")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("pipeline removed");
                        println!("🗑️  Pipeline {id}: {message}");
                    }
                    Err(e) => anyhow::bail!("failed to delete pipeline {id}: {e}"),
                }
            }
        }

        Commands::Runner {
            list,
            info,
            register,
            capacity,
            deregister,
            pause,
            resume,
        } => {
            let api_client = GitForgeClient::new(&server, token.clone());

            if *list {
                match api_client.list_runners().await {
                    Ok(runners) => {
                        println!("🤖 Runners on {server}:");
                        println!();
                        if runners.is_empty() {
                            println!("  No runners registered.");
                        } else {
                            for runner in runners {
                                println!(
                                    "  {:15} - {} [{}] capacity: {}",
                                    runner.name, runner.runner_type, runner.status, runner.capacity
                                );
                            }
                        }
                        println!();
                        println!("  Run `gitforge runner register <name>` to register a runner.");
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(id) = info {
                match api_client.get_runner(id).await {
                    Ok(runner) => {
                        println!("🤖 Runner: {}", runner.name);
                        println!("   ID: {}", runner.id);
                        println!("   Type: {}", runner.runner_type);
                        println!("   Status: {}", runner.status);
                        println!("   Capacity: {}", runner.capacity);
                        if let Some(lhb) = runner.last_heartbeat {
                            println!("   Last Heartbeat: {lhb}");
                        }
                    }
                    Err(e) => {
                        println!("❌ {e}");
                    }
                }
            } else if let Some(name) = register {
                let cap = capacity.unwrap_or(2);
                println!("🤖 Registering runner: {name}");
                println!("   Server: {server}");
                println!("   Capacity: {cap} concurrent jobs");
                println!("   (Runner registration not yet implemented)");
            } else if let Some(id) = deregister {
                match api_client.retire_runner(id).await {
                    Ok(()) => println!("✅ Runner {id} retired (audit record preserved)"),
                    Err(e) => println!("❌ {e}"),
                }
            } else if let Some(id) = pause {
                match api_client.set_runner_paused(id, true).await {
                    Ok(result) => {
                        println!(
                            "✅ Runner {id} paused (pause_generation {})",
                            result["pause_generation"].as_i64().unwrap_or(0)
                        )
                    }
                    Err(e) => println!("❌ {e}"),
                }
            } else if let Some(id) = resume {
                match api_client.set_runner_paused(id, false).await {
                    Ok(result) => {
                        println!(
                            "✅ Runner {id} resumed (pause_generation {})",
                            result["pause_generation"].as_i64().unwrap_or(0)
                        )
                    }
                    Err(e) => println!("❌ {e}"),
                }
            } else if let Some(cap) = capacity {
                println!("🤖 Updating runner capacity to: {cap}");
                println!("   (Runner capacity update not yet implemented)");
            }
        }

        Commands::Sync {
            status,
            push,
            pull,
            init,
        } => {
            let local_dir = config.local_data_dir.clone();

            if let Some(directory) = init {
                let path = PathBuf::from(directory);
                if path.exists() {
                    anyhow::bail!("Directory {directory} already exists");
                }
                std::fs::create_dir_all(&path)?;
                let init_client = sync::SyncClient::with_real_client(path.clone());
                init_client.init().await?;
                println!("✅ Initialized local storage at {}", path.display());
                return Ok(());
            }

            if *status {
                println!("☁️  GitForge Sync Status");
                println!();
                println!("   Local storage: {}", local_dir.display());
                let sync_client = sync::SyncClient::with_real_client(local_dir.clone());
                let sync_status = sync_client.status().await;
                println!("   Sync state: {sync_status:?}");
                println!();
                println!("   Server: {server}");
                println!(
                    "   (Authenticated: {})",
                    if token.is_some() { "yes" } else { "no" }
                );
            } else if *push {
                if let Some(ref t) = token {
                    println!("⬆️  Pushing to remote...");
                    let sync_client = sync::SyncClient::with_real_client(local_dir.clone());
                    match sync_client.push(&config.api_url(), t).await {
                        Ok(response) => {
                            println!("✅ Push successful!");
                            println!("   Remote revision: {}", response.remote_rev);
                            if response.conflicts.is_empty() {
                                println!("   No conflicts");
                            } else {
                                println!("   Conflicts: {}", response.conflicts.join(", "));
                            }
                        }
                        Err(e) => {
                            tracing::error!("Push failed: {}", e);
                            println!("❌ Push failed: {e}");
                        }
                    }
                } else {
                    println!("❌ Not authenticated. Run `{AUTH_LOGIN_USAGE}` first.");
                }
            } else if *pull {
                if let Some(ref t) = token {
                    println!("⬇️  Pulling from remote...");
                    let sync_client = sync::SyncClient::with_real_client(local_dir.clone());
                    match sync_client.pull(&config.api_url(), t).await {
                        Ok(response) => {
                            println!("✅ Pull successful!");
                            println!("   Remote revision: {}", response.remote_rev);
                            println!("   Repositories synced: {}", response.repos.len());
                            println!("   Pipelines synced: {}", response.pipelines.len());
                        }
                        Err(e) => {
                            tracing::error!("Pull failed: {}", e);
                            println!("❌ Pull failed: {e}");
                        }
                    }
                } else {
                    println!("❌ Not authenticated. Run `{AUTH_LOGIN_USAGE}` first.");
                }
            }
        }

        Commands::Check {
            fast,
            changed,
            full,
            reuse,
        } => {
            use gitforge_graph::{find_workspace_root, git_changed_files_local, DependencyGraph};
            let cwd = std::env::current_dir().unwrap_or_default();
            let root = find_workspace_root(&cwd).unwrap_or(cwd.clone());
            println!("GitForge check");
            println!("   workspace: {}", root.display());

            let changed_files = if *full {
                Vec::new()
            } else {
                git_changed_files_local(&root).unwrap_or_default()
            };

            let graph = match DependencyGraph::load_from_workspace(&root) {
                Ok(g) => Some(g),
                Err(e) => {
                    eprintln!(
                        "could not build dependency graph: {e}; falling back to full workspace"
                    );
                    None
                }
            };

            // --fast/--changed imply scoping even without an explicit --changed.
            let scoped = *changed || *fast;
            let scope = select_check_scope(graph.as_ref(), &changed_files, *full || !scoped);
            let affected = match &scope {
                CheckScope::Workspace => graph
                    .as_ref()
                    .map_or_default(gitforge_graph::DependencyGraph::crates),
                CheckScope::Packages(packages) => packages.clone(),
            };

            println!("   changed files: {}", changed_files.len());
            match &scope {
                CheckScope::Workspace if graph.is_none() => {
                    println!("   affected crates: full workspace (dependency graph unavailable)");
                }
                CheckScope::Workspace => println!("   affected crates: full workspace"),
                CheckScope::Packages(packages) => {
                    println!("   affected crates: {}", packages.join(", "));
                }
            }

            // Optional overlays: feature and known-issue registries.
            let features_path = root.join("docs/planning/FEATURES.yml");
            if features_path.exists() {
                if let Ok(yaml) = std::fs::read_to_string(&features_path) {
                    if let Some(graph) = graph.as_ref() {
                        let mut graph = graph.clone();
                        if graph.load_features_yaml(&yaml).is_ok() {
                            let feats = graph.affected_features(&affected);
                            if !feats.is_empty() {
                                println!("   affected features: {}", feats.join(", "));
                                let tests = graph.feature_tests(&feats);
                                if !tests.is_empty() {
                                    println!("   feature tests: {}", tests.join(", "));
                                }
                            }
                        }
                    }
                }
            }
            let issues_path = root.join("docs/planning/KNOWN_ISSUES.yml");
            if issues_path.exists() {
                if let Ok(yaml) = std::fs::read_to_string(&issues_path) {
                    if let Some(graph) = graph.as_ref() {
                        let mut graph = graph.clone();
                        if graph.load_issues_yaml(&yaml).is_ok() {
                            let issues = graph.issues_for_crates(&affected);
                            if !issues.is_empty() {
                                println!(
                                    "   known issues touching affected crates: {}",
                                    issues.len()
                                );
                                for i in &issues {
                                    println!("     - [{}] {} ({})", i.id, i.title, i.severity);
                                }
                            }
                        }
                    }
                }
            }

            // Result reuse: consult the JSONL store when --reuse is set.
            let reuse_store =
                gitforge_graph::reuse::ResultStore::at_path(root.join("target-ref/reuse.jsonl"));
            if *reuse {
                println!("   result reuse: enabled (target-ref/reuse.jsonl)");
            }

            let mut failures = Vec::new();

            println!("cargo fmt --all -- --check");
            let status = std::process::Command::new("cargo")
                .arg("fmt")
                .arg("--all")
                .arg("--")
                .arg("--check")
                .current_dir(&root)
                .status();
            match check_failure("cargo fmt", status) {
                None => println!("   fmt ok"),
                Some(error) => {
                    println!("   {error}");
                    failures.push(error);
                }
            }

            match &scope {
                CheckScope::Workspace => {
                    println!("cargo clippy (full workspace)");
                    let status = std::process::Command::new("cargo")
                        .arg("clippy")
                        .arg("--workspace")
                        .arg("--all-targets")
                        .arg("--")
                        .arg("-D")
                        .arg("warnings")
                        .current_dir(&root)
                        .status();
                    if let Some(error) = check_failure("cargo clippy --workspace", status) {
                        println!("   {error}");
                        failures.push(error);
                    } else {
                        println!("   clippy ok");
                    }
                }
                CheckScope::Packages(packages) => {
                    println!("cargo clippy (affected crates)");
                    for c in packages {
                        print!("   clippy -p {c} ... ");
                        let st = std::process::Command::new("cargo")
                            .arg("clippy")
                            .arg("-p")
                            .arg(c)
                            .arg("--all-targets")
                            .arg("--")
                            .arg("-D")
                            .arg("warnings")
                            .current_dir(&root)
                            .status();
                        if let Some(error) = check_failure(&format!("cargo clippy -p {c}"), st) {
                            println!("{error}");
                            failures.push(error);
                        } else {
                            println!("ok");
                        }
                    }
                }
            }

            // Tests follow the same fail-closed scope as clippy. With --reuse,
            // a job whose inputs are fingerprint-identical to a prior passing
            // run is reported as reused and skipped.
            let run_test = |c: &str| -> Option<String> {
                if *reuse {
                    if let Ok(Some(stored)) = reuse_store.latest(c) {
                        let decision = gitforge_graph::reuse::decide_reuse(
                            c,
                            &gitforge_graph::reuse::JobInputs {
                                files: affected.clone(),
                                command: format!("cargo test -p {c}"),
                                env: Default::default(),
                                image: String::new(),
                            },
                            &root,
                            Some(&stored),
                            chrono::Utc::now().timestamp_millis(),
                            30 * 24 * 60 * 60 * 1000,
                        );
                        if decision == gitforge_graph::reuse::ReuseDecision::Reuse {
                            println!(
                                "   test -p {c}: reused (fingerprint match at {})",
                                stored.commit_sha
                            );
                            return None;
                        }
                    }
                }
                print!("   test -p {c} ... ");
                let st = std::process::Command::new("cargo")
                    .arg("test")
                    .arg("-p")
                    .arg(c)
                    .current_dir(&root)
                    .status();
                match check_failure(&format!("cargo test -p {c}"), st) {
                    None => {
                        println!("ok");
                        if *reuse {
                            let _ = reuse_store.record(&gitforge_graph::reuse::ReusableResult {
                                job_name: c.to_string(),
                                fingerprint: gitforge_graph::reuse::JobInputs {
                                    files: affected.clone(),
                                    command: format!("cargo test -p {c}"),
                                    env: Default::default(),
                                    image: String::new(),
                                }
                                .content_fingerprint(&root),
                                commit_sha: git_changed_files_local(&root)
                                    .ok()
                                    .and_then(|_| {
                                        std::process::Command::new("git")
                                            .arg("rev-parse")
                                            .arg("HEAD")
                                            .current_dir(&root)
                                            .output()
                                            .ok()
                                            .filter(|o| o.status.success())
                                            .map(|o| {
                                                String::from_utf8_lossy(&o.stdout)
                                                    .trim()
                                                    .to_string()
                                            })
                                    })
                                    .unwrap_or_default(),
                                recorded_at_ms: chrono::Utc::now().timestamp_millis(),
                                passed: true,
                            });
                        }
                        None
                    }
                    Some(error) => {
                        println!("{error}");
                        Some(error)
                    }
                }
            };

            match &scope {
                CheckScope::Workspace => {
                    println!("cargo test (full workspace)");
                    let st = std::process::Command::new("cargo")
                        .arg("test")
                        .arg("--workspace")
                        .current_dir(&root)
                        .status();
                    if let Some(error) = check_failure("cargo test --workspace", st) {
                        println!("   {error}");
                        failures.push(error);
                    } else {
                        println!("   tests ok");
                    }
                }
                CheckScope::Packages(packages) => {
                    println!("cargo test (affected crates)");
                    for c in packages {
                        if let Some(error) = run_test(c) {
                            failures.push(error);
                        }
                    }
                }
            }

            if failures.is_empty() {
                println!(
                    "
check passed"
                );
            } else {
                eprintln!(
                    "
check failed: {}",
                    failures.join("; ")
                );
                anyhow::bail!("quality gate failed: {}", failures.join("; "));
            }
        }
        Commands::Review {
            staged,
            diff,
            diff_content,
            base,
            target,
            context,
            provider,
            verbose,
        } => {
            use crate::review::{
                create_review_request, get_current_branch, get_git_diff, get_uncommitted_diff,
                print_complexity, print_diff_stats, print_review_results, provider_type_from_name,
                run_review,
            };

            let provider_type = provider_type_from_name(provider).map_err(|e| {
                eprintln!("❌ {e}");
                anyhow::anyhow!("invalid provider")
            })?;

            let repo_path =
                std::env::current_dir().context("Could not determine current directory")?;

            let diff_text = if *diff {
                if let Some(ref content) = diff_content {
                    content.clone()
                } else {
                    println!("❌ --diff flag requires --diff-content to be provided.");
                    anyhow::bail!("--diff requires --diff-content");
                }
            } else if *staged || base.is_some() || target.is_some() {
                get_git_diff(&repo_path, base.as_deref(), target.as_deref())?
            } else {
                get_uncommitted_diff(&repo_path)?
            };

            if diff_text.trim().is_empty() {
                println!("✅ No changes to review.");
                return Ok(());
            }

            let branch = get_current_branch(&repo_path).unwrap_or_else(|_| "unknown".to_string());
            let repo_name = repo_path.file_name().map_or_else(
                || "unknown".to_string(),
                |n| n.to_string_lossy().to_string(),
            );

            let context_str = context.as_deref().unwrap_or("");

            let request = create_review_request(
                &repo_name,
                &branch,
                base.as_deref(),
                &diff_text,
                context_str,
            )?;

            let changes = &request.files;
            print_diff_stats(&diff_text).ok();
            print_complexity(changes);
            println!();
            println!("🔍 Running {provider} AI review...");

            match run_review(provider_type, &request).await {
                Ok(response) => {
                    print_review_results(&response, *verbose || cli.verbose);
                    if response.has_critical_findings() {
                        println!();
                        println!("⚠️  Review complete — critical findings detected.");
                    }
                }
                Err(e) => {
                    println!("❌ Review failed: {e}");
                    anyhow::bail!("review generation failed: {e}");
                }
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env().add_directive(if cli.verbose {
                tracing::Level::DEBUG.into()
            } else {
                tracing::Level::INFO.into()
            }),
        )
        .init();

    run_cli(cli).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_login_usage_is_parseable_by_the_cli() {
        let cli = Cli::try_parse_from(AUTH_LOGIN_USAGE.split_whitespace())
            .expect("the displayed login command must parse");
        let Commands::Auth { login, .. } = cli.command else {
            panic!("the displayed login command must select auth");
        };
        assert_eq!(login.as_deref(), Some("<username>"));
    }

    fn test_cli(command: Commands) -> Cli {
        Cli {
            verbose: false,
            server: None,
            token: None,
            command,
        }
    }

    fn test_command(command: Commands) -> Commands {
        command
    }

    #[test]
    fn check_scope_falls_back_to_workspace_without_graph() {
        assert_eq!(
            select_check_scope(None, &["crates/gitforge-cli/src/main.rs".into()], false),
            CheckScope::Workspace
        );
    }

    #[test]
    fn check_scope_uses_workspace_when_full_or_no_changes() {
        let graph = gitforge_graph::DependencyGraph::new();
        assert_eq!(
            select_check_scope(Some(&graph), &[], false),
            CheckScope::Workspace
        );
        assert_eq!(
            select_check_scope(
                Some(&graph),
                &["crates/gitforge-cli/src/main.rs".into()],
                true
            ),
            CheckScope::Workspace
        );
    }

    #[test]
    fn check_scope_selects_affected_packages_for_known_changes() {
        let mut graph = gitforge_graph::DependencyGraph::new();
        graph.register_crate_files(
            "gitforge-cli",
            vec!["crates/gitforge-cli/src/main.rs".into()],
        );

        assert_eq!(
            select_check_scope(
                Some(&graph),
                &["crates/gitforge-cli/src/main.rs".into()],
                false
            ),
            CheckScope::Packages(vec!["gitforge-cli".into()])
        );
    }

    #[tokio::test]
    async fn test_auth_status_not_authenticated() {
        let cli = test_cli(Commands::Auth {
            login: None,
            logout: false,
            status: true,
            whoami: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_auth_login() {
        let cli = test_cli(Commands::Auth {
            login: Some("testuser".to_string()),
            logout: false,
            status: false,
            whoami: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[test]
    fn test_bare_repo_name_strips_owner_prefix() {
        assert_eq!(bare_repo_name("mkinney/kubix"), "kubix");
    }

    #[test]
    fn test_bare_repo_name_passthrough() {
        assert_eq!(bare_repo_name("kubix"), "kubix");
    }

    #[test]
    fn test_bare_repo_name_trims_surrounding_slashes() {
        assert_eq!(bare_repo_name("/kubix/"), "kubix");
    }

    #[tokio::test]
    async fn test_auth_logout() {
        let cli = test_cli(Commands::Auth {
            login: None,
            logout: true,
            status: false,
            whoami: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_repo_list() {
        let cli = test_cli(Commands::Repo {
            list: true,
            create: None,
            info: None,
            delete: None,
            clone: None,
            init: None,
            policy: None,
            set_policy: None,
            required_checks: None,
            deny_non_fast_forward: None,
            commit_status: None,
            commit: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_status() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: None,
            status: true,
            push: false,
            pull: false,
            add: None,
            commit: None,
            log: false,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_log() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: None,
            status: false,
            push: false,
            pull: false,
            add: None,
            commit: None,
            log: true,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_remote() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: None,
            status: false,
            push: false,
            pull: false,
            add: None,
            commit: None,
            log: false,
            remote: true,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    /// An address nothing can listen on: the API call must surface as an
    /// error now that command arms propagate failures instead of printing.
    fn unreachable() -> Option<String> {
        Some("http://127.0.0.1:1".to_string())
    }

    #[tokio::test]
    async fn test_pipeline_list_unreachable_server_is_err() {
        let cli = Cli {
            verbose: false,
            server: unreachable(),
            token: None,
            command: test_command(Commands::Pipeline {
                list: true,
                show: None,
                run: None,
                ref_: None,
                watch: None,
                create: None,
                file: None,
                delete: None,
            }),
        };
        assert!(run_cli(cli).await.is_err());
    }

    #[tokio::test]
    async fn test_runner_list() {
        let cli = test_cli(Commands::Runner {
            list: true,
            info: None,
            register: None,
            capacity: None,
            deregister: None,
            pause: None,
            resume: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_sync_status() {
        let cli = test_cli(Commands::Sync {
            status: true,
            push: false,
            pull: false,
            init: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_sync_init_creates_directory() {
        let temp_dir = std::env::temp_dir();
        let test_dir = temp_dir
            .join("gitforge-test-init")
            .to_str()
            .unwrap()
            .to_string();
        let _ = std::fs::remove_dir_all(&test_dir);

        let cli = test_cli(Commands::Sync {
            status: false,
            push: false,
            pull: false,
            init: Some(test_dir.clone()),
        });
        assert!(run_cli(cli).await.is_ok());
        assert!(std::path::Path::new(&test_dir).exists());

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_git_init() {
        let cli = test_cli(Commands::Git {
            init: Some("/tmp/test-repo".to_string()),
            clone: None,
            status: false,
            push: false,
            pull: false,
            add: None,
            commit: None,
            log: false,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_clone() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: Some("https://example.com/repo.git".to_string()),
            status: false,
            push: false,
            pull: false,
            add: None,
            commit: None,
            log: false,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_push() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: None,
            status: false,
            push: true,
            pull: false,
            add: None,
            commit: None,
            log: false,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_pull() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: None,
            status: false,
            push: false,
            pull: true,
            add: None,
            commit: None,
            log: false,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_add() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: None,
            status: false,
            push: false,
            pull: false,
            add: Some(".".to_string()),
            commit: None,
            log: false,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_add_specific_file() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: None,
            status: false,
            push: false,
            pull: false,
            add: Some("src/main.rs".to_string()),
            commit: None,
            log: false,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_git_commit() {
        let cli = test_cli(Commands::Git {
            init: None,
            clone: None,
            status: false,
            push: false,
            pull: false,
            add: None,
            commit: Some("Initial commit".to_string()),
            log: false,
            remote: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_pipeline_show() {
        let cli = Cli {
            verbose: false,
            server: unreachable(),
            token: None,
            command: test_command(Commands::Pipeline {
                list: false,
                show: Some("pipeline-123".to_string()),
                run: None,
                ref_: None,
                watch: None,
                create: None,
                file: None,
                delete: None,
            }),
        };
        assert!(run_cli(cli).await.is_err());
    }

    #[tokio::test]
    async fn test_pipeline_run() {
        let cli = Cli {
            verbose: false,
            server: unreachable(),
            token: None,
            command: test_command(Commands::Pipeline {
                list: false,
                show: None,
                run: Some("pipeline-123".to_string()),
                ref_: None,
                watch: None,
                create: None,
                file: None,
                delete: None,
            }),
        };
        assert!(run_cli(cli).await.is_err());
    }

    #[tokio::test]
    async fn test_pipeline_watch() {
        let cli = Cli {
            verbose: false,
            server: unreachable(),
            token: None,
            command: test_command(Commands::Pipeline {
                list: false,
                show: None,
                run: None,
                ref_: None,
                watch: Some("pipeline-123".to_string()),
                create: None,
                file: None,
                delete: None,
            }),
        };
        assert!(run_cli(cli).await.is_err());
    }

    #[tokio::test]
    async fn test_pipeline_create() {
        let cli = Cli {
            verbose: false,
            server: unreachable(),
            token: None,
            command: test_command(Commands::Pipeline {
                list: false,
                show: None,
                run: None,
                ref_: None,
                watch: None,
                create: Some("new-pipeline".to_string()),
                file: None,
                delete: None,
            }),
        };
        assert!(run_cli(cli).await.is_err());
    }

    #[tokio::test]
    async fn test_pipeline_delete() {
        let cli = Cli {
            verbose: false,
            server: unreachable(),
            token: None,
            command: test_command(Commands::Pipeline {
                list: false,
                show: None,
                run: None,
                ref_: None,
                watch: None,
                create: None,
                file: None,
                delete: Some("pipeline-123".to_string()),
            }),
        };
        assert!(run_cli(cli).await.is_err());
    }

    #[tokio::test]
    async fn test_runner_info() {
        let cli = test_cli(Commands::Runner {
            list: false,
            info: Some("runner-123".to_string()),
            register: None,
            capacity: None,
            deregister: None,
            pause: None,
            resume: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_runner_register() {
        let cli = test_cli(Commands::Runner {
            list: false,
            info: None,
            register: Some("new-runner".to_string()),
            capacity: None,
            deregister: None,
            pause: None,
            resume: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_runner_deregister() {
        let cli = test_cli(Commands::Runner {
            list: false,
            info: None,
            register: None,
            capacity: None,
            deregister: Some("runner-123".to_string()),
            pause: None,
            resume: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_runner_capacity() {
        let cli = test_cli(Commands::Runner {
            list: false,
            info: None,
            register: None,
            capacity: Some(4),
            deregister: None,
            pause: None,
            resume: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_repo_create() {
        let cli = test_cli(Commands::Repo {
            list: false,
            create: Some("new-repo".to_string()),
            info: None,
            delete: None,
            clone: None,
            init: None,
            policy: None,
            set_policy: None,
            required_checks: None,
            deny_non_fast_forward: None,
            commit_status: None,
            commit: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_repo_info() {
        let cli = test_cli(Commands::Repo {
            list: false,
            create: None,
            info: Some("repo-123".to_string()),
            delete: None,
            clone: None,
            init: None,
            policy: None,
            set_policy: None,
            required_checks: None,
            deny_non_fast_forward: None,
            commit_status: None,
            commit: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_repo_delete() {
        let cli = test_cli(Commands::Repo {
            list: false,
            create: None,
            info: None,
            delete: Some("repo-123".to_string()),
            clone: None,
            init: None,
            policy: None,
            set_policy: None,
            required_checks: None,
            deny_non_fast_forward: None,
            commit_status: None,
            commit: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_repo_clone() {
        let cli = test_cli(Commands::Repo {
            list: false,
            create: None,
            info: None,
            delete: None,
            clone: Some("my-repo".to_string()),
            init: None,
            policy: None,
            set_policy: None,
            required_checks: None,
            deny_non_fast_forward: None,
            commit_status: None,
            commit: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_repo_init() {
        let cli = test_cli(Commands::Repo {
            list: false,
            create: None,
            info: None,
            delete: None,
            clone: None,
            init: Some("/tmp/my-repo".to_string()),
            policy: None,
            set_policy: None,
            required_checks: None,
            deny_non_fast_forward: None,
            commit_status: None,
            commit: None,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    #[tokio::test]
    async fn test_auth_whoami() {
        let cli = test_cli(Commands::Auth {
            login: None,
            logout: false,
            status: false,
            whoami: true,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    // ─── Commands::Review error-branch tests ──────────────────────────────────

    /// Test-only options for building a Review command.
    /// Only covers the parameters that actually vary across test call sites;
    /// base, target, and context are always None in the existing tests.
    struct ReviewTestOpts {
        staged: bool,
        diff: bool,
        diff_content: Option<String>,
        provider: String,
        verbose: bool,
    }

    impl ReviewTestOpts {}

    fn review_cli(opts: ReviewTestOpts) -> Cli {
        test_cli(Commands::Review {
            staged: opts.staged,
            diff: opts.diff,
            diff_content: opts.diff_content,
            base: None,
            target: None,
            context: None,
            provider: opts.provider,
            verbose: opts.verbose,
        })
    }

    #[tokio::test]
    async fn test_review_unknown_provider_returns_err() {
        // Unknown provider string should cause run_cli to return an error
        let cli = review_cli(ReviewTestOpts {
            staged: true,
            diff: false,
            diff_content: None,
            provider: "not_a_provider".into(),
            verbose: false,
        });
        let result = run_cli(cli).await;
        assert!(result.is_err(), "expected error for unknown provider");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Unknown provider") || err_msg.contains("invalid provider"),
            "expected 'Unknown provider' or 'invalid provider' in error, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_review_diff_flag_requires_diff_content() {
        // --diff with no --diff-content should error
        let cli = review_cli(ReviewTestOpts {
            staged: false,
            diff: true,
            diff_content: None,
            provider: "anthropic".into(),
            verbose: false,
        });
        let result = run_cli(cli).await;
        assert!(
            result.is_err(),
            "expected error when --diff is set but --diff-content is missing"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("--diff") || err_msg.contains("diff_content"),
            "expected error to mention --diff or diff_content, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_review_empty_diff_returns_ok() {
        // When git diff returns no changes, the CLI prints "No changes to review" and returns Ok
        // We use --diff with empty content to simulate this path
        let cli = review_cli(ReviewTestOpts {
            staged: false,
            diff: true,
            diff_content: Some(String::new()),
            provider: "anthropic".into(),
            verbose: false,
        });
        // This should NOT error — it should print "No changes to review" and return Ok
        let result = run_cli(cli).await;
        // The path checks diff_text.trim().is_empty() and returns Ok if empty
        assert!(result.is_ok(), "expected Ok for empty diff");
    }

    #[tokio::test]
    async fn test_review_whitespace_only_diff_returns_ok() {
        // Whitespace-only diff content is treated as empty
        let cli = review_cli(ReviewTestOpts {
            staged: false,
            diff: true,
            diff_content: Some("   \n\t  ".to_string()),
            provider: "anthropic".into(),
            verbose: false,
        });
        assert!(run_cli(cli).await.is_ok());
    }

    // ─── provider_type_from_name (pure, no network) ────────────────────────────

    #[test]
    fn test_provider_type_from_name_anthropic() {
        use crate::review::provider_type_from_name;
        assert!(provider_type_from_name("anthropic").is_ok());
        assert_eq!(
            provider_type_from_name("anthropic").unwrap(),
            gitforge_ai::ProviderType::Anthropic
        );
    }

    #[test]
    fn test_provider_type_from_name_openai() {
        use crate::review::provider_type_from_name;
        assert!(provider_type_from_name("openai").is_ok());
        assert_eq!(
            provider_type_from_name("openai").unwrap(),
            gitforge_ai::ProviderType::OpenAI
        );
    }

    #[test]
    fn test_provider_type_from_name_ollama() {
        use crate::review::provider_type_from_name;
        assert!(provider_type_from_name("ollama").is_ok());
        assert_eq!(
            provider_type_from_name("ollama").unwrap(),
            gitforge_ai::ProviderType::Ollama
        );
    }

    #[test]
    fn test_provider_type_from_name_unknown() {
        use crate::review::provider_type_from_name;
        let result = provider_type_from_name("not_a_provider");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Unknown provider"), "got: {err}");
        assert!(err.contains("not_a_provider"), "got: {err}");
        assert!(err.contains("anthropic"), "got: {err}");
        assert!(err.contains("openai"), "got: {err}");
        assert!(err.contains("ollama"), "got: {err}");
    }
}
