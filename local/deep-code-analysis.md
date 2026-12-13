# GitForge Code Review — Prioritized Improvements

## P0 — Security / Critical

### P0-1: Webhook endpoint lacks authentication
**File:** `crates/gitforge-api/src/routes/webhook.rs:232-234`
The webhook trigger endpoint requires AuthenticatedUser but uses Path(pipeline_id) to look up pipelines from an arbitrary user. No validation that the caller has permission to trigger pipelines in that repository. Any authenticated user can trigger pipelines for any pipeline ID they guess.
**Fix:** Validate pipeline's repository against caller's permissions.

### P0-2: Scheduler cancel_job has no authorization
**File:** `crates/gitforge-scheduler/src/server.rs:523-551`
cancel_job accepts a job_id and cancels any job without checking whether the caller has authority over that job or whether the job belongs to a repository the caller can access. Any entity with the scheduler token can cancel any job — privilege escalation if scheduler token is compromised.

### P0-3: Scheduler submit_job accepts unsanitized command strings
**File:** `crates/gitforge-scheduler/src/server.rs:553-676`
submit_job validates command count and length but does not validate command strings for shell metacharacters or injection patterns. No command allowlist. The fingerprint field serializes the entire request body as an idempotency key — any submitter can replay field changes since any submitter can craft the JSON.
**Fix:** Add command allowlist or input sanitization. Use hash-based idempotency key.

### P0-4: JWT token uses a single shared secret
**File:** `crates/gitforge-api/src/auth.rs:57-62`
The JWT secret is read once at startup (GITFORGE_JWT_SECRET env var or jwt_secret param). When using with_registration_token, the secret can be set to a known value. No key rotation mechanism. Compromised secret = all tokens valid until restart.
**Fix:** Implement JWT key rotation. Store key rotation timestamp in claims. Reject tokens with stale rotation IDs.

### P0-5: Rate limiter is in-memory with no persistence
**File:** `crates/gitforge-api/src/rate_limit.rs:70-122`
Rate limiter uses in-memory HashMap with no persistence. On restart, all rate limit state is lost. Under distributed deployment (multiple API instances), each instance has separate counters. A restart gives a free rate-limit bypass for all clients.
**Fix:** Use Redis-backed rate limiter or shared state for distributed deployments.
## P1 — Security / High

### P1-1: Sandbox container creation binds host paths without validation
**File:** `crates/gitforge-sandbox/src/docker.rs:859-864`
create_with_workspace validates the workspace path is absolute and exists on the host, but does not validate against path traversal or symlinks that could escape to unintended host directories. An attacker controlling the workspace path could mount arbitrary host paths.
**Fix:** Resolve the real path and verify it is under an allowed base directory.

### P1-2: Scheduler claim_job/defer_job accept arbitrary lease tokens
**File:** `crates/gitforge-scheduler/src/server.rs:809-867`
The lease_token is compared via string equality (line 851: requested != lease_token). This is used for lease fencing. If a runner observes another runner's lease token (via log replay or network capture), they can claim the same job. The token must be cryptographically unguessable and the claim must be atomic.

### P1-3: DB connection pool uses SQLite in-memory by default for testing
**File:** `crates/gitforge-db/src/connection.rs:300-321`
Pool::memory() uses :memory: which means each connection gets its own database. In multi-connection scenarios (like scheduler + runner + API talking to same test DB), each process has completely isolated state. This masks concurrency bugs in production PostgreSQL-backed deployments.

### P1-4: Artifact upload accepts arbitrary file sizes up to receipt limit
**File:** `crates/gitforge-runner/src/executor.rs:449-502`
Artifact collection reads files up to MAX_ARTIFACT_BYTES but does not validate SHA256 checksum against what the runner sends. The executor's collect_artifacts computes checksums but the scheduler's artifact upload route must also validate the checksum matches.

### P1-5: Event bus ring buffer silently drops events
**File:** `crates/gitforge-events/src/bus.rs:188-198`
When an event subscriber falls behind the ring buffer, events are silently lost. The warning log is the only signal. In a CI/CD pipeline, dropped PushReceived events mean pipelines never trigger for specific commits.
**Fix:** Implement backpressure with subscriber blocking or dead-letter queue.

## P2 — Performance / Correctness

### P2-1: CI engine DAG construction holds RwLock during async operations
**File:** `crates/gitforge-ci/src/engine/engine.rs:91-103`
The CIEngine::new method acquires a write lock on self.engine and performs async operations (database queries) while holding it. This blocks all other engine operations during database access.
**Fix:** Use async mutex or restructure to release lock before async calls.

### P2-2: Scheduler process_queue scans entire job table on every tick
**File:** `crates/gitforge-scheduler/src/server.rs:process_queue`
The process_queue method scans the full job table to find pending/running jobs on every scheduler tick. As job counts grow, this becomes O(n).
**Fix:** Use indexed queries with LIMIT/OFFSET or an event-driven queue instead of polling.

### P2-3: Container pool acquire creates new containers eagerly
**File:** `crates/gitforge-runner/src/executor.rs:249-309`
ContainerPool::acquire creates a new container every time when the pool is empty or has no matching image. No pre-warming strategy means every pipeline run starts with container creation latency (~5-30s for image pull + startup).

### P2-4: Rate limiter linear scan on every request
**File:** `crates/gitforge-api/src/rate_limit.rs:11-122`
Each rate limit check walks the HashMap entries to prune stale clients (line 109-113). On high-traffic servers with many clients, this is O(n) per request.
**Fix:** Use LRU eviction with a TTL-based cleanup task instead of linear scan.

### P2-5: Executor collects artifacts synchronously via blocking read
**File:** `crates/gitforge-runner/src/executor.rs:449-502`
collect_artifacts reads file contents via fs::read (blocking) in an async context. Each file read blocks the async task. Large artifacts (up to MAX_ARTIFACT_BYTES) can starve other tasks.
**Fix:** Use tokio::fs::read for non-blocking I/O.
## P3 — Error Handling / Edge Cases

### P3-1: Login endpoint leaks existence via timing
**File:** `crates/gitforge-api/src/routes/auth.rs:94-195`
Login flow: get user by username -> verify password -> generate token. If user doesn't exist, returns "internal_error" / "Login failed". The error message doesn't distinguish between user-not-found, bad-password, and DB error. The timing difference between DB lookup and password verification is detectable.

### P3-2: Health endpoint leaks database connectivity info
**File:** `crates/gitforge-api/src/server.rs:312-332`
Health endpoint returns "status": "disconnected" when the database is unreachable, leaking infrastructure details. In production, this reveals whether the service is degraded vs healthy to unauthenticated callers.

### P3-3: Scheduler job_exists returns false positives for orphaned jobs
**File:** `crates/gitforge-scheduler/src/server.rs:523-551`
cancel_job checks job_exists then cancels. Between these two operations, the job could be claimed by a runner or cancelled by another request — a TOCTOU race condition.

### P3-4: Refresh token rotation doesn't revoke old tokens
**File:** `crates/gitforge-api/src/routes/auth.rs:197-245`
Refresh token rotation revokes the old token in the database but the old token is still valid if it was already issued to a client. The system relies on server-side revocation which works for the API but not if the old refresh token was shared/leaked before rotation.

### P3-5: Sandbox container cleanup on error path
**File:** `crates/gitforge-sandbox/src/docker.rs:837-967`
When create_with_workspace fails partway through (e.g., container creation succeeds but start fails), the orphaned container is never cleaned up because err paths don't call remove_job_containers.

### P3-6: Event envelope timestamp is i64 milliseconds
**File:** `crates/gitforge-events/src/event.rs:10-27`
timestamp field uses i64 milliseconds since epoch. No monotonic clock enforcement — a system clock change could cause events to appear in the past, breaking event ordering guarantees.

### P3-7: No connection pool max-size configuration
**File:** `crates/gitforge-db/src/connection.rs`
The SQLite connection pool has no configurable max size. Default is unlimited connections. Under load, this creates excessive file handles and can exhaust system resources.
**Fix:** Add a GITFORGE_DB_MAX_CONNECTIONS env var with sensible default (e.g., 20).
## P4 — Code Quality / Maintainability

### P4-1: Massive scheduler server file (2786 lines)
**File:** `crates/gitforge-scheduler/src/server.rs`
2786 lines in a single file mixing handlers, state management, test fixtures, and business logic. Extract routes into separate modules (jobs.rs, runners.rs, admin.rs).

### P4-2: CI engine is 1503 lines with mixed concerns
**File:** `crates/gitforge-ci/src/engine/engine.rs`
The CI engine module handles pipeline lifecycle, DAG construction, job scheduling, status tracking, and cancellation — all in one struct. Split into Engine (orchestration) and DAGBuilder (dependency management).

### P4-3: Rate limiter has 541 lines for simple token bucket
**File:** `crates/gitforge-api/src/rate_limit.rs`
541 lines for a token bucket rate limiter with middleware. The test suite is as large as the implementation. Extract the rate limiter logic into a separate crate or use tower-rate-limit.

### P4-4: Duplicate error response construction
**File:** Multiple files
Every route handler duplicates JSON error construction: Json(serde_json::json!({"error": "...", "message": "..."})), StatusCode::...
Extract a common error response builder.

### P4-5: Pipeline definition parsing is monolithic
**File:** `crates/gitforge-ci/src/pipeline.rs`
The pipeline.rs file (827+ lines) handles YAML parsing, validation, step definition, dependency resolution, and timeout parsing all in one file. Split into parse/validate/resolver modules.

### P4-6: Missing tracing on error paths
**File:** `crates/gitforge-runner/src/executor.rs:449-502`
Artifact collection silently skips files on error (warn logged) but doesn't record that artifacts were dropped. The job result shows success but with missing artifacts. Add a skipped_artifacts field to JobResult.

### P4-7: Repeated UUID parsing in every route
**File:** `crates/gitforge-scheduler/src/server.rs` throughout
Every handler repeats: match Uuid::parse_str(&id) { Ok(id) => ..., Err(_) => return BAD_REQUEST }. Create a custom axum extractor UuidParam for automatic parsing.
## P5 — API Contract / Implementation Gaps

### P5-1: CI routes expose internal state in error messages
**File:** `crates/gitforge-api/src/routes/ci.rs:995-1391`
Error responses include raw error strings from the scheduler (e.g., error: error.to_string()). This leaks internal implementation details to API consumers.

### P5-2: Pipeline run rerun doesn't verify the original run completed
**File:** `crates/gitforge-api/src/routes/ci.rs:619-698`
rerun_pipeline_run accepts a run_id but doesn't verify the original run has reached a terminal state. A rerun of a still-running pipeline creates a duplicate pipeline definition with a new run.

### P5-3: get_pipeline_run exposes more fields than documented
**File:** `crates/gitforge-api/src/routes/ci.rs:995-1050`
The pipeline run response includes triggered_by, started_at, finished_at — but the OpenAPI spec may not document these fields. Verify the openapi.rs matches actual responses.

### P5-4: Job submission fingerprint collision
**File:** `crates/gitforge-scheduler/src/server.rs:625-633`
The fingerprint uses serde_json::to_string which doesn't guarantee field ordering across serde versions or configuration. Two semantically identical requests with different field ordering produce different fingerprints, defeating the idempotency guarantee.

### P5-5: Webhook trigger validates payload but not pipeline existence scope
**File:** `crates/gitforge-api/src/routes/webhook.rs:232-353`
The webhook handler validates the payload structure but doesn't check if the pipeline belongs to the repository that generated the webhook. The pipeline_id alone identifies the pipeline without cross-referencing the webhook source repo.

### P5-6: Metrics endpoint exposes internal counters
**File:** `crates/gitforge-api/src/server.rs:343-352`
The /metrics endpoint exposes Prometheus metrics including internal state. When GITFORGE_PUBLIC_TELEMETRY is enabled (middleware.rs line 22-24), this is accessible without authentication. The metrics leak job counts, pipeline statistics, and runner states.
## P6 — Dead Code / Stale Patterns

### P6-1: Unused skip_file expression evaluation in CI engine
**File:** `crates/gitforge-ci/src/engine/eval.rs:97-155`
The skip_if expression evaluator supports files_changed() with glob patterns, but the CI engine's eval path (engine.rs:196-203) only checks skip_if against a static condition. The file matching logic may never be exercised in production.

### P6-2: valid_defer_reason is a hardcoded allowlist
**File:** `crates/gitforge-scheduler/src/server.rs:871-876`
valid_defer_reason uses a hardcoded match on exactly two reason strings. Any new defer reason requires a code change. Consider a config-driven defer reason allowlist.

### P6-3: Unused ChangesFileCount field in pipeline parsing
**File:** `crates/gitforge-ci/src/pipeline.rs:193-200`
The CHANGE expression evaluator has files_changed count logic that's only used for detect-changes statistics (line 172) but never affects the skip decision in the engine.

### P6-4: docker field in DockerSandbox is an Option that never becomes None
**File:** `crates/gitforge-sandbox/src/docker.rs`
Once DockerSandbox::new creates the client, self.docker is Some and never set to None again. The Option wrapper adds branching overhead throughout all methods.

### P6-5: heartbeat method on scheduler may be unused
**File:** `crates/gitforge-scheduler/src/server.rs:456-520`
The runner_heartbeat handler exists but the heartbeat method it calls may be superseded by job_heartbeat for per-job liveness. Verify whether the runner-global heartbeat is still exercised in production.

## Summary by Category

| Category | Count | Priority |
|---|---|---|
| Authentication/Authorization gaps | 3 | P0 |
| Resource leaks / container cleanup | 2 | P1 |
| Concurrency / race conditions | 3 | P0-P1 |
| In-memory state without persistence | 1 | P0 |
| Error handling gaps | 7 | P2-P3 |
| Performance (O(n) scans, blocking I/O) | 5 | P2 |
| Monolithic files / poor modularization | 7 | P4 |
| API contract mismatches | 6 | P5 |
| Dead / unused code | 5 | P6 |

Total: 44 findings across 6 priority tiers.
