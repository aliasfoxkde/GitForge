# GitForge Systematic Audit: Gaps, Improvements, Next Steps

> **Verification status (2026-12-05):** Phase-1 items re-verified against the current tree.
> - `3.1` dispatch batch `break -> continue`: **fix present in the working tree (uncommitted)** — `crates/gitforge-scheduler/src/assigner.rs` now `continue`s on a lease-persistence error (skipping the job, leaving it queued) instead of `break`ing the batch. This is a change to the *Error* path; the *lease-lost* (`Ok(false)`) path already `continue`d at HEAD. Awaiting commit.
> - `6.3` dead `ScratchHeadroom` variant: **fix present in the working tree (uncommitted)** — the variant and its `as_str` mapping are removed (comments in `gitforge-db/src/connection.rs` and `gitforge-db/src/models/job.rs` updated to the remaining reasons). Awaiting commit.
> - `1.8` `workflow_dispath` typo: **stale** — no `trigger_from_str` / `workflow_dispath` / `WorkflowDispatch` variant exists in the current code; `TriggerType` is Push/Tag/PullRequest/Manual in `crates/gitforge-ci/src/pipeline.rs`. No change needed.
> - `1.1` `path_changed()`: **implemented** (working tree, uncommitted) — now evaluates `CI_CHANGE_PATHS` exact/directory-prefix matches and fails closed (error) when the list is absent; refuses to return a silent file-count fallback. Unit-tested in `crates/gitforge-ci/src/engine.rs`.
> - `1.3` request body size limit: **implemented** (working tree, uncommitted) — 1 MiB `DefaultBodyLimit` on the router boundary; every route accepts small JSON only (no binary uploads).
> - `1.4` login lockout: **implemented** (working tree, uncommitted) — per-account in-memory budget (5 failures → 5-minute lock), counted only for existing accounts, cleared on success, enforced before the password check (429 `account_locked`). Unit-tested in `crates/gitforge-api/src/auth.rs`; end-to-end via the gateway flow test.
> - `3.2` `cancel()` mirror/DB race: **fixed** (working tree) — durable write before mirror mutation; mirror removal drops `job_assigned_at` too.
> - `3.3` in-memory grace window: **fixed** (working tree) — `job_assigned_at` mirror consulted by the no-DB runner-loss path; regression test pins the deferral.
> - `3.5` `JOB_KEYS` sequence-entry validation: **verified present** (working tree).
>
> All Phase-1 and 1.3/1.4 changes are **uncommitted in the working tree**; nothing has been committed on this branch yet. Items marked verified have not been re-audited for behavioral correctness beyond existence; full re-audit of the remaining findings is still pending.

## Executive Summary

47 findings across 6 categories from 4 audit agents (ci-crate-audit, api-crate-audit, scheduler-audit, architecture-audit):

| Category | High | Medium | Low | Total |
|---|---|---|---|---|
| Security | 2 | 5 | 3 | 10 |
| Error Handling | 1 | 4 | 2 | 7 |
| Missing Features | 0 | 5 | 3 | 8 |
| Test Coverage | 0 | 5 | 2 | 7 |
| Code Quality | 0 | 2 | 6 | 8 |
| Architecture | 0 | 1 | 2 | 3 |
| Total | 3 | 23 | 18 | 44 |

---

# Priority 1: Security — High Severity

## 1.1 `path_changed()` returns file count, not path-specific data [HIGH]
- **Files:** `crates/gitforge-ci/src/engine.rs` (eval_func)
- **Issue:** Both `eval_func` implementations for `path_changed()` silently fall back to `CI_CHANGE_FILE_COUNT`. The doc comment says it "checks if a specific path was modified" but the implementation ignores the path entirely.
- **Impact:** Any `skip_if` condition gated on specific paths (e.g., `skip_if: path_changed("Cargo.toml")`) is always wrong — it effectively becomes `files_changed() > 0`. A pipeline author could skip critical checks on code changes, getting false greens.
- **Fix:** Use `git diff` to compute path-specific changes at trigger time. Document as limitation if infeasible.

## 1.2 Cron expression parsed but never validated [HIGH]
- **File:** `crates/gitforge-ci/src/pipeline.rs:184-191, 300-315`
- **Issue:** `CronExpression::new()` accepts any string. `is_valid()` only checks non-emptiness. The `cron` crate is a dependency but never used. A string like `"asdf"` passes validation.
- **Impact:** Malformed cron expressions silently create triggers that never fire. At runtime, when the scheduler computes next fire times, a parse error could crash the scheduler or silently skip a schedule slot.
- **Fix:** Use the `cron` crate's `Schedule::parse()` to validate expressions at parse time. Return `Err` on invalid expressions.

## 1.3 No request body size limits [MEDIUM]
- **File:** `crates/gitforge-api/src/` (entire crate)
- **Issue:** No `axum::limit::RequestBodyLimit` layer applied globally.
- **Impact:** A crafted request with a multi-gigabyte body can consume memory and CPU before any handler logic runs. This enables trivial DoS attacks.
- **Fix:** Add `axum::limit::RequestBodyLimit` layer at `ServerState` construction with a reasonable limit (e.g., 10MB).

## 1.4 Login endpoint has no account lockout [MEDIUM]
- **File:** `crates/gitforge-api/src/routes/auth.rs:67-145`
- **Issue:** Rate-limited (30 req/min, burst 10) but no account lockout, CAPTCHA, or credential stuffing detection.
- **Impact:** An attacker with a valid username can attempt brute-force password guessing. Rate limiting helps but is relatively generous.
- **Fix:** Add account lockout after N failed attempts (e.g., 10), with exponential backoff or time-based lockout window.

# Priority 1: Security — Medium Severity

## 1.5 No request logging/tracing middleware [MEDIUM]
- **File:** `crates/gitforge-api/src/middleware.rs`
- **Issue:** No request-level logging middleware. Only application-level tracing in individual handlers. No `tower-http::Logger` or equivalent `TraceLayer` on the API server.
- **Impact:** Missing HTTP access logs makes debugging API issues harder and provides no audit trail for API usage patterns.
- **Fix:** Add `tower_http::trace::TraceLayer` with `InfoLevel` logging for method, path, status code, and latency.

## 1.6 Rate limiting not applied to all route groups [MEDIUM]
- **File:** `crates/gitforge-api/src/server.rs:105-200`
- **Issue:** Only auth routes and runner registration have rate limiters. Protected routes (`/repos`, `/pipelines`, `/runners`, `/artifacts`, `/webhook`, `/review-runs`, `/ssh-keys`, `/users`) all lack rate limiting.
- **Impact:** A compromised token or automated client can send unlimited requests to any endpoint. Enables resource exhaustion attacks.
- **Fix:** Add a global rate limit layer for authenticated routes.

## 1.7 `workflow_dispath` typo accepts invalid trigger [MEDIUM]
- **File:** `crates/gitforge-ci/src/pipeline.rs:319-321`
- **Issue:** `trigger_from_str` accepts `"workflow_dispath"` (typo of `workflow_dispatch`). A YAML file with this typo silently succeeds as a `WorkflowDispatch` trigger.
- **Impact:** A typo-carrying YAML is accepted by the parser but any real webhook event will produce `"workflow_dispatch"` — the stored trigger type never matches a real event. This is a maintenance hazard: the typo will never be noticed by code review.
- **Fix:** Remove `"workflow_dispath"` variant from `trigger_from_str`. Add a test that rejects it.

# Priority 1: Security — Low Severity

## 1.8 `workflow_run` silently rejected [LOW]
- **File:** `crates/gitforge-ci/src/pipeline.rs:320`
- **Issue:** Parser returns `UnsupportedFeature` for `workflow_run` triggers. Error only raised during YAML parsing.
- **Impact:** A workflow YAML with `workflow_run` trigger silently fails to create triggers. User has no way to know why their trigger doesn't fire. Combined with the `workflow_dispath` typo, this creates real confusion.
- **Fix:** Return a descriptive error message during parsing, not just `UnsupportedFeature`.

## 1.9 No `Content-Security-Policy` or `X-Frame-Options` headers [LOW]
- **File:** `crates/gitforge-api/src/dashboard.rs`
- **Issue:** Dashboard serves HTML without security headers (`X-Frame-Options`, `Content-Security-Policy`, `X-Content-Type-Options`). Swagger UI also lacks these headers.
- **Impact:** Browser-side rendering security — potential for clickjacking and XSS.
- **Fix:** Add security headers via middleware layer.

## 1.10 CORS allows all methods and headers [LOW]
- **File:** `crates/gitforge-api/src/server.rs:88-102`
- **Issue:** CORS layer allows `Any` methods and headers. Only origin is restricted.
- **Impact:** Broader attack surface than necessary. A misconfigured CORS policy could expose internal APIs to unintended origins.
- **Fix:** Restrict CORS methods/headers to only what is actually needed (e.g., `GET`, `POST`, `DELETE`).
# Priority 2: Error Handling Risks

## 2.1 `settle_status` called after `fail_job` but `all_jobs_finished` check [HIGH]
- **File:** `crates/gitforge-ci/src/engine.rs
- **Issue:** `settle_status` is called after `fail_job` but `all_jobs_finished` checks the engine's internal state before the DB write completes. If `fail_job` updates the engine state but the DB write fails, the engine thinks it's done while durable state is inconsistent.
- **Impact:** A job that failed to persist its failure status may appear succeeded in the engine while the DB shows it as `running`, creating a permanent inconsistency.
- **Fix:** Check `all_jobs_finished` only after all DB writes have completed.

## 2.2 `cancel()` mirror/DB race [MEDIUM]
- **File:** `crates/gitforge-scheduler/src/assigner.rs:1076-1078`
- **Issue:** `cancel()` removes the job from in-memory state (queue, assignments, leases) before the DB write. If `JobQueries::cancel` fails, the in-memory mirror is already inconsistent with durable state. On the next tick, `load_pending_jobs` will reload the job as `queued` (since the cancel write failed).
- **Impact:** Jobs that should be cancelled get re-queued. Operator intent is lost.
- **Fix:** Write to DB first, then update in-memory state. Or use a `cancel_pending` in-memory flag checked by `load_pending_jobs`.

## 2.3 In-memory scheduler grace window missing [MEDIUM]
- **File:** `crates/gitforge-scheduler/src/assigner.rs:1322-1329`
- **Issue:** When `self.db_pool` is `None`, the entire DB read block is skipped. The `deferred` flag stays `false` and `fenced` flag stays `false` — the job is re-enqueued unconditionally without any grace window check. DB mode has `fence_grace_secs`.
- **Impact:** On in-memory scheduler, a running job on a lost runner is re-enqueued immediately, potentially causing duplicate execution if the original job is still running.
- **Fix:** Add grace window to in-memory path.

## 2.4 `reject_unknown_keys` doesn't validate sequence entries [MEDIUM]
- **File:** `crates/gitforge-ci/src/pipeline.rs:652-671`
- **Issue:** `reject_unknown_keys` handles `jobs` as a sequence but doesn't validate against `JOB_KEYS` for keys inside the `jobs:` sequence item's mapping. Non-mapping entries are silently skipped via `continue` on line 664.
- **Impact:** Malformed YAML with non-mapping job entries passes silently. A user might think their job is defined when it isn't.
- **Fix:** Add validation for sequence entries against `JOB_KEYS`.

## 2.5 `merge_job_result` is pub but only used internally [MEDIUM]
- **File:** `crates/gitforge-ci/src/engine.rs
- **Issue:** `CiEngine::merge_job_result` is `pub` but only used internally. Accepts any `HashMap<String, String>` without validation.
- **Impact:** External callers can inject arbitrary environment variables into job results, potentially bypassing the `CI_CHANGE_` prefix filtering that happens inside `merge_job_env`.
- **Fix:** Make `merge_job_result` internal (remove `pub`).

## 2.6 `unreachable!()` in string match is fragile [LOW]
- **File:** `crates/gitforge-ci/src/engine.rs
- **Issue:** `match op` over `&str` uses `unreachable!()`. While logically sound (all 6 operators handled), if someone adds a 7th operator to the `["==", ...]` array without adding it to the match, this panics at runtime.
- **Impact:** Runtime panic in production on a code change that adds a new operator string.
- **Fix:** Use `#[deny(unreachable_patterns)]` or match on a known-good enum.

## 2.7 `parse_schedule` function is unused [LOW]
- **File:** `crates/gitforge-ci/src/pipeline.rs:340-352`
- **Issue:** `GitHubActionsParser::parse_schedule()` is defined but never called. All schedule parsing happens inline in `parse_triggers`.
- **Impact:** Dead code that adds cognitive overhead. If this function is correct, it should be used. If not, it's a source of confusion.
- **Fix:** Remove the unused function or integrate it into `parse_triggers`.
## Priority 3: Error Handling Risks

### 3.1 Dispatch batch aborts on single DB error [HIGH]
- **File:** `crates/gitforge-scheduler/src/assigner.rs:1885-1890`
- **Issue:** `assign_with_lease` returns `Err`, code does `break;` which exits the entire dispatch loop.
- **Fix:** Change `break;` to `continue;`.

### 3.2 `cancel()` in-memory mirror/DB race [MEDIUM]
- **File:** `crates/gitforge-scheduler/src/assigner.rs:1076-1078`
- **Fix:** Write to DB first, then update in-memory state.

### 3.3 In-memory scheduler grace window missing [MEDIUM]
- **File:** `crates/gitforge-scheduler/src/assigner.rs:1322-1329`
- **Fix:** Add grace window to in-memory path.

### 3.4 `merge_job_result` is pub but only used internally [MEDIUM]
- **File:** `crates/gitforge-ci/src/engine.rs
- **Fix:** Make `merge_job_result` internal.

### 3.5 `reject_unknown_keys` doesn't validate sequence entries [MEDIUM]
- **File:** `crates/gitforge-ci/src/pipeline.rs:652-671`
- **Fix:** Add validation for sequence entries against `JOB_KEYS`.

### 3.6 `unreachable!()` in string match is fragile [LOW]
- **Fix:** Use `#[deny(unreachable_patterns)]`.
## Priority 4: Missing Features

### 4.1 No cron schedule management API [MEDIUM]
- **Files:** `crates/gitforge-ci/src/pipeline.rs` (defines `TriggerType::Cron`), `crates/gitforge-api/src/`
- **Issue:** Cron triggers defined in CI engine but zero REST API endpoints for creating, listing, enabling/disabling cron schedules.
- **Fix:** Add `POST /api/cron-schedules`, `GET /api/cron-schedules`, `PUT /api/cron-schedules/{id}`, `DELETE /api/cron-schedules/{id}`.

### 4.2 No artifact upload endpoint [MEDIUM]
- **File:** `crates/gitforge-api/src/routes/artifacts.rs`
- **Issue:** Only read/delete artifact routes exist. No `POST /api/artifacts` for manual upload.
- **Fix:** Add upload endpoint accepting artifact bytes.

### 4.3 No pipeline patch endpoint [MEDIUM]
- **File:** `crates/gitforge-api/src/routes/ci.rs`
- **Issue:** Pipelines can be created and deleted but not updated. Users must delete-and-create to change configuration.
- **Fix:** Add `PATCH /api/pipelines/{id}`.

### 4.4 No tag webhook support [LOW]
- **File:** `crates/gitforge-api/src/routes/webhook.rs`
- **Issue:** Webhook cannot trigger `TriggerType::Tag` events.
- **Fix:** Add `tag` field to `WebhookTriggerPayload` and webhook handler.

### 4.5 No pull_request or workflow_dispatch webhook events [LOW]
- **Issue:** Only push-style triggers supported in webhooks.
- **Fix:** Add PR and workflow_dispatch event handling.

### 4.6 No runner modify endpoint [LOW]
- **File:** `crates/gitforge-api/src/routes/runners.rs`
- **Issue:** No `PATCH /api/runners/{id}` to modify runner config after registration.
## Priority 5: Test Coverage Gaps

### 5.1 No tests for `parse_triggers` edge cases [MEDIUM]
- **File:** `crates/gitforge-ci/src/pipeline.rs:300-343`
- **Issue:** `parse_triggers` handles `on: [push]` (sequence), `on: { push: ... }` (mapping), `schedule:` blocks, `workflow_dispatch`. Zero unit tests for these paths.

### 5.2 `JobStateMachine` missing tests for `restore`, `fail_infrastructure`, `Skipped` [MEDIUM]
- **File:** `crates/gitforge-ci/src/state.rs
- **Issue:** `restore` bypasses `ensure_valid_transition` — no test for this durability path. `Skipped` terminal state has no test.

### 5.3 No `cancel_job` cascading test with mixed DAG [MEDIUM]
- **File:** `crates/gitforge-ci/src/engine.rs
- **Issue:** `cancel_job` cancels descendants, but no test verifies behavior with mixed `Succeeded`, `Running`, `Queued`, `Pending` nodes.

### 5.4 No `fence_actions` test with `Assigned` jobs [MEDIUM]
- **Issue:** All tests use `Running` engine jobs only. `Assigned -> FenceAction` path untested.

### 5.5 No `from_github_actions` tests for `runs-on` sequence / `matrix` strategy [MEDIUM]
- **File:** `crates/gitforge-ci/src/pipeline.rs`
- **Issue:** `runs-on: [ubuntu-latest]` (sequence) and `matrix:` blocks silently ignored. No test documents these gaps.

### 5.6 No tests for `gitforge-graph`, `gitforge-storage`, `gitforge-metrics` crates [LOW]
- **Issue:** `gitforge-storage` has dev-dependencies but no test source files. `gitforge-metrics` has no tests at all.

### 5.7 `gitforge-ai` provider tests are stubs [LOW]
- **Issue:** Only mock provider test exists. Real provider integration testing absent.
## Priority 6: Code Quality and Architecture

### 6.1 `gitforge-cli` has `clap` version mismatch [MEDIUM]
- **File:** `crates/gitforge-cli/Cargo.toml`
- **Issue:** `clap = "4.6"` vs workspace `"4.5"`. Two versions in dependency tree.
- **Fix:** Use `{ workspace = true }` or align versions.

### 6.2 `gitforge-cli`, `gitforge-ai`, `gitforge-process` use inline deps instead of workspace [MEDIUM]
- **Fix:** Replace all inline deps with `{ workspace = true }`.

### 6.3 `DeferredReason::ScratchHeadroom` dead variant [LOW]
- **File:** `crates/gitforge-scheduler/src/assigner.rs:72`
- **Issue:** Defined but never emitted. Dead code.
- **Fix:** Remove variant.

### 6.4 `gitforge-db` -> `gitforge-review` inverted dependency [LOW]
- **File:** `crates/gitforge-db/Cargo.toml:9`
- **Issue:** DB layer depends on domain layer. `gitforge-review` cannot be tested in isolation.
- **Fix:** Extract shared types (e.g., `ReviewRunState`) to `gitforge-common` or a shared crate.

### 6.5 No feature flags in any crate [LOW]
- **Issue:** `bollard` in sandbox always compiled even for non-Docker deployments. `git2` in core always compiled.
- **Fix:** Add optional feature flags for `docker`, `git2`, etc.

### 6.6 `lazy_static` vs `LazyLock` inconsistency [LOW]
- **File:** `crates/gitforge-ci/Cargo.toml`
- **Issue:** CI uses `lazy_static` while other code uses `std::sync::LazyLock`.
- **Fix:** Migrate to `std::sync::LazyLock`.

### 6.7 `SimplePolicy::select_runner` ignores `job_id` [LOW]
- **File:** `crates/gitforge-scheduler/src/policy.rs:29-41`
- **Issue:** Stubs as "real implementation would track load." No least-loaded routing.
- **Fix:** Implement basic load tracking or document as intentional stub.

### 6.8 Fast lane aging override [MEDIUM]
- **File:** `crates/gitforge-scheduler/src/queue.rs:182-188`
- **Issue:** After 15 minutes, `Priority::Low` outranks `Priority::High`. Anti-starvation is correct but 15-minute window is very generous.
- **Fix:** Consider reducing to 5 minutes or making configurable.

---

## Recommended Fix Order (Phased)

### Phase 1: High-impact, low-risk fixes (1-2 days) — fixes present in the working tree (uncommitted)
1. **3.1** `break -> continue` in scheduler dispatch batch — fixed in working tree (assigner.rs Error path now `continue`s)
2. **1.8** Remove `workflow_dispath` typo — stale (typo does not exist in current code)
3. **6.3** Remove dead `ScratchHeadroom` variant — fixed in working tree (variant removed; comments updated)

### Phase 2: Security hardening (3-5 days)
1. **1.3** Add request body size limits to API server — **done (uncommitted working tree)**
2. **1.2** Use `cron` crate to validate cron expressions — stale (no `CronExpression` in current code)
3. **1.1** Implement actual `path_changed()` check — **done (uncommitted working tree)**
4. **1.4** Add account lockout to login endpoint — **done (uncommitted working tree)**

### Phase 3: Test coverage expansion (1-2 weeks)
1. **5.1** Tests for `parse_triggers` edge cases (sequence vs mapping, schedule blocks)
2. **5.2** Tests for `JobStateMachine::restore`, `fail_infrastructure`, `Skipped`
3. **5.3** Tests for `cancel_job` cascading with mixed DAG
4. **5.4** Tests for `fence_actions` with `Assigned` jobs

### Phase 4: Error handling improvements (1 week)
1. **3.2** Fix `cancel()` mirror/DB race — **done (uncommitted working tree)**: `cancel()` writes to the durable DB first (returning early on failure), then updates the in-memory mirror — including the new `job_assigned_at` timestamp.
2. **3.3** Add grace window to in-memory scheduler — **done (this round)**: `SchedulerState.job_assigned_at: HashMap<JobId, Instant>` recorded on the live assignment path; the no-DB runner-loss branch defers a just-assigned job instead of re-enqueuing it. Regression test pins the deferral.
3. **3.5** Add `JOB_KEYS` validation for sequence entries — **verified done in the tree**: `reject_unknown_keys` iterates sequence jobs and validates each against `JOB_KEYS`/`JOB_KEYS_NO_FAULT`.
4. **3.4** Make `merge_job_result` internal — **stale finding**: `merge_job_result` is a legitimate pub API of `gitforge-ci` consumed by the `services/ci` binary (two call sites); making it internal would require restructuring the crate boundary, not a one-liner. Left pub.
5. **3.6** `unreachable!()` in string match — **low-priority, accepted**: the match is provably unreachable by construction; the suggested `#[deny(unreachable_patterns)]` would turn the other three `unreachable!()` sites into hard compile errors instead of just this one. Accepted as a low-risk no-op.

### Phase 5: Missing features (2-3 weeks)
1. **4.1** Cron schedule management API (highest-impact missing feature)
2. **4.2** Artifact upload endpoint
3. **4.3** Pipeline patch endpoint
4. **4.4** Tag webhook support

### Phase 6: Code quality and architecture (ongoing)
1. **6.2** Migrate inline deps to workspace deps
2. **6.1** Fix `clap` version mismatch
3. **6.4** Extract shared types to `gitforge-common`
4. **6.5** Add feature flags for optional dependencies
