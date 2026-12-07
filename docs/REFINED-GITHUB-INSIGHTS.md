# Refined GitHub Analysis: Actionable Insights for GitForge

## Context

This analysis studies [refined-github](https://github.com/VibedByKaKi/refined-github), a 308-feature browser extension that enhances the GitHub web UI. While refined-github is a **frontend browser extension** (Content Script + Service Worker), its architectural patterns contain transferable insights for GitForge's backend CI/CD platform.

The analysis covered: feature registration model, API layer, caching, pagination, CI trigger patterns, SPA lifecycle management, search query parsing, and error handling.

---

## 1. CRITICAL: Workflow YAML Parsing (Priority: High)

### Gap identified
GitForge's CI engine parses `pipeline:` definitions from the database (stored in `PipelineDefinition`), which must be registered via the API. refined-github reads `.github/workflows/` YAML trees directly via GitHub's GraphQL/tree API instead of relying on incomplete REST endpoints. This gives full fidelity: cron schedules, dispatch triggers, environment configs that APIs miss.

### Action
- Implement direct YAML file reading for pipeline definitions instead of (or in addition to) database registration
- Parse `on:` triggers including `schedule:` cron expressions — use `chrono::cron` crate for this
- Show next scheduled run times inline with workflow listings (cron parsing for display)
- Support `workflow_dispatch:` triggers that the current API doesn't expose

**Files affected:** `crates/gitforge-ci/src/pipeline.rs`, `crates/gitforge-api/src/routes/ci.rs`

---

## 2. Scheduler: Stale-While-Revalidate Caching (Priority: High)

### Gap identified
GitForge's scheduler server (`SchedulerServerState`) has no caching layer. Every pipeline status lookup hits the database directly. refined-github uses `CachedFunction` with `maxAge`, `staleWhileRevalidate`, and repo-scoped `cacheKey` — serving stale data while background refreshes.

### Action
- Add a `CachedFunction`-style wrapper around pipeline status lookups in the scheduler
- Use repo-scoped cache keys to prevent cross-repo cache leakage
- Set `max_age: 60s`, `stale_while_revalidate: 300s` for pipeline status
- Apply same pattern to runner heartbeat aggregation (`get_queue_status`)

**Files affected:** `crates/gitforge-scheduler/src/server.rs`

---

## 3. CiEngine: AbortSignal-Based Lifecycle Management (Priority: High)

### Gap identified
GitForge's `CiEngine` and scheduler use standard async cancellation but lack a structured abort-signal pattern. refined-github's `init(signal)` with `AbortSignal` provides clean teardown on navigation — each feature gets its own controller.

### Action
- Introduce an `AbortController` / `tokio::sync::watch`-based signal pattern for the scheduler's dispatch loop
- Each job in `CiEngineState` should have its own abort signal for clean cancellation
- The scheduler's periodic tick should respect cancellation signals to avoid spinning

**Files affected:** `crates/gitforge-ci/src/engine/engine.rs`, `crates/gitforge-scheduler/src/server.rs`

---

## 4. API: Idempotency for All Durable Operations (Priority: Medium)

### Gap identified
GitForge already has durable idempotency for `submit_job` (scoped to authenticated user). However, `trigger_pipeline_run` and `rerun_pipeline_run` use deduplication of (repo, commit) pairs but this is at the CI orchestrator level, not the API level. refined-github's `api.v3()` memoization with `JSON.stringify` keys prevents duplicate requests at the transport level.

### Action
- Add request-level idempotency headers (`Idempotency-Key`) to `trigger_pipeline_run` and `rerun_pipeline_run`
- Deduplicate at the API gateway level, not just the CI orchestrator level
- Use `UUID`-scoped idempotency keys with TTL-based expiration (like refined-github's memoize invalidation)

**Files affected:** `crates/gitforge-api/src/routes/ci.rs`, `crates/gitforge-api/src/auth.rs`

---

## 5. CI Dashboard: Check Prioritization by Failure State (Priority: Medium)

### Gap identified
refined-github's `clean-checks-list` prioritizes failing/pending checks and auto-expands the checks panel. GitForge's dashboard (`crates/gitforge-api/src/dashboard.rs`) likely presents CI status without failure-aware ordering.

### Action
- Sort CI checks by failure state (failed > pending > running > succeeded) in the dashboard
- Auto-expand collapsed checks panels on initial load
- Show inline next-run times for scheduled workflows

**Files affected:** `crates/gitforge-api/src/dashboard.rs`, `crates/gitforge-api/src/openapi.rs`

---

## 6. Runner: Per-Runner Capability Declarations (Priority: Medium)

### Gap identified
refined-github features declare `requiresToken` and `asLongAs` conditions. GitForge's runner registration (`RegisterRunnerRequest`) sends capabilities but lacks declarative capability requirements for features that consume the runner.

### Action
- Add declarative capability declarations to `RegisterRunnerRequest` (similar to refined-github's `requiresToken`)
- Each runner declares what job types it supports (e.g., `docker`, `native`, `lean`)
- Scheduler routes jobs to capable runners only

**Files affected:** `crates/gitforge-scheduler/src/assigner.rs`, `crates/gitforge-scheduler/src/server.rs`

---

## 7. API: Search Query Manipulation Library (Priority: Low)

### Gap identified
refined-github's `SearchQuery` class is a full parser/mutator for GitHub's search URL format (`is:pr state:open label:`). GitForge has no search capability for pipelines/jobs.

### Action
- Build a generalized search query library for GitForge's pipeline/job search
- Support query syntax: `repo:<name> status:<running|failed|success> runner:<id>`
- Store parsed query state for pagination

**Files affected:** New crate or `crates/gitforge-api/src/search.rs`

---

## 8. Feature Architecture: Per-Deployment Feature Flags (Priority: Low)

### Gap identified
refined-github uses `OptionsSyncPerDomain` for per-domain feature flags with auto-migration. GitForge has no equivalent feature flag system.

### Action
- Add a `feature_flags` table to support per-deployment feature toggles
- Support automatic flag migration on version changes
- Gate CI features (e.g., `lean-check`, `ai-review`) behind feature flags

**Files affected:** Database schema, `crates/gitforge-api/src/auth.rs`

---

## 9. CI/CD: Cron Parsing for Next Run Display (Priority: Low)

### Gap identified
refined-github uses `@fregante/mi-cron` to parse cron expressions and compute next scheduled run. GitForge's `PUSH_BASE_ENV` and pipeline trigger parsing handle the "what" but not the "when" for scheduled workflows.

### Action
- Implement cron expression parsing in `pipeline.rs`
- Store parsed cron schedules alongside pipeline definitions
- Compute next run time on demand for display

**Files affected:** `crates/gitforge-ci/src/pipeline.rs`

---

## 10. Error Handling: Bisect-Style Feature Debugging (Priority: Low)

### Gap identified
refined-github's bisect system binary-searches feature disabling to isolate breakage. GitForge has no equivalent for isolating scheduler/runner failures.

### Action
- Implement a "bisect" mode in the scheduler that sequentially disables job types to isolate failures
- Useful for GitForge's 95%+ coverage target — quickly identify which job type causes scheduler instability

**Files affected:** `crates/gitforge-scheduler/src/server.rs`

---

## Summary: Top 3 Priorities for Immediate Impact

| Priority | Insight | Effort | Impact |
|----------|---------|--------|--------|
| **P0** | Workflow YAML direct parsing | Medium | High — eliminates API dependency for workflow discovery |
| **P0** | Stale-while-revalidate caching | Low | High — reduces DB load for pipeline status lookups |
| **P1** | Abort-signal lifecycle for scheduler | Medium | Medium — cleaner cancellation, no resource leaks |

The remaining 7 items are P1-P2 improvements that enhance UX, reliability, and operational debugging but don't block core functionality.
