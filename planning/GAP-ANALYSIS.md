# GitForge Gap Analysis

Compiled 2026-11-26 from systematic audit of codebase, compiler output, test coverage, and reference patterns from [refined-github](https://github.com/VibedByKaKi/refined-github) (308 features, mature GitHub enhancement project).

## Severity Legend

| Tag | Meaning |
|-----|---------|
| P0-CRITICAL | Blocks compilation or allows data breach |
| P1-HIGH | Correctness / reliability risk in production |
| P2-MEDIUM | Missing feature or quality gap |
| P3-LOW | Nice-to-have improvement |

## 1. Compilation & Clippy Errors

### 1.1 `expect_used` in engine test (P2)
- Location: `crates/gitforge-ci/src/engine/engine.rs:1274`
- Fix: Replace `.expect(...)` with `unwrap_or_else(|| panic!(...))`

### 1.2 `uninlined_format_args` in pipeline.rs (P2)
- Location: `crates/gitforge-ci/src/pipeline.rs:191-194`
- Fix: Inline variable into format string

### 1.3 Redundant closure in defer_reason.rs (P2)
- Location: `crates/gitforge-common/src/defer_reason.rs:43`
- Fix: `.map(|s| s.to_string())` → `.map(ToString::to_string)`

### 1.4 Workspace unused dependencies (P3)
- `bollard`, `hostname`, `tokio-util` declared but unused


## 2. Test Coverage Gaps

### 2.1 No integration tests for scheduler (P1)
- Crate: `gitforge-scheduler` (10,380 lines, 177 test attrs)
- Problem: All tests are unit tests only. No end-to-end flow.
- Recommendation: Add `crates/gitforge-scheduler/tests/` exercising full enqueue → assign → complete flow against in-memory DB.

### 2.2 No integration tests for review (P2)
- Crate: `gitforge-review` (1,990 lines, 34 unit tests)
- Problem: Only domain-level tests. No API route tests.
- Recommendation: Add route-level tests with mock providers.

### 2.3 No integration tests for storage (P2)
- Crate: `gitforge-storage` (4,077 lines, 111 test attrs)
- Problem: No `tests/` directory.

### 2.4 No integration tests for build crate (P2)
- Crate: `gitforge-build` (3,265 lines, 95 test attrs)
- Problem: No `tests/` directory. Build daemon lifecycle untested.

### 2.5 CI push-event not tested end-to-end (P1)
- Location: `services/ci/src/main.rs`
- Problem: Tests cover individual push behaviors but not the full path: HTTP webhook → workspace prep → engine planning → durable state.

### 2.6 `gitforge-ai` tests are mock-only (P2)
- Only `mock.rs` and `tests/provider_http.rs` exist
- No integration tests against real providers (even via local test servers)

## 3. Authorization & Tracing Gaps

### 3.1 Dashboard has no authentication (P1)
- Location: `crates/gitforge-api/src/dashboard.rs`
- Problem: Dashboard mounted on `public_routes` when `telemetry_public` enabled, with zero auth.
- Recommendation: Move behind auth middleware or add `ADMIN` role check.

### 3.2 No tracing instrumentation on public APIs (P1)
- Scope: All `pub async fn` in `ci/engine/engine.rs`, `scheduler/src/assigner.rs`
- Problem: Zero `#[instrument]` spans. No span context in production logs.
- Impact: Cannot correlate pipeline runs across 5+ services.
- Recommendation: Add `#[instrument]` on `CiEngine::new`, `CiEngine::start`, `Scheduler::enqueue`, and all public scheduler methods.

### 3.3 `thiserror` unused in two crates (P3)
- `gitforge-db` and `gitforge-storage` declare `thiserror` but don't use it.


## 4. Feature Completeness Gaps

### 4.1 No LFS support (P1)
- No `git-lfs` crate or LFS handler anywhere in the codebase.
- Git server (`git-server`) only handles basic Git protocol (SSH + HTTP).
- LFS is a standard requirement for any Git hosting service.

### 4.2 `gitforge-build` crate exists but not wired into any service (P1)
- `crates/gitforge-build` has 3,265 lines and a binary target but no `services/gitforge-build/` directory.
- It is declared as a workspace dependency but not consumed by any service.
- This suggests a planned build-daemon service that was never integrated.

### 4.3 No audit log system (P2)
- No dedicated audit log table or audit event system.
- Only sparse audit references in comments (e.g., "audit record preserved" in runner retirement).
- Compliance requirement for most production deployments.

### 4.4 SARIF deduplication missing (P1 - per refined-github pattern)
- When comparing branch SARIF against base, stale/stale-looking alerts block merges.
- refined-github solves this via alert lifecycle tracking.
- GitForge needs: collapsed alerts that exist in base + dismissed alerts that don't block.

### 4.5 No pipeline schema versioning (P2)
- Pipeline definitions (`pipeline.rs`) have no version field.
- No migration path for schema changes.
- refined-github uses `feature-renames.json` for backwards-compatible feature name changes.

### 4.6 Dashboard UX lacks refined-github patterns (P2)
- GitForge dashboard exists but doesn't surface:
  - Manual dispatch availability (like `github-actions-indicators`)
  - Next scheduled run time
  - Inline CI check expansion (like `unclip-checks`)
  - Pipeline status indicators in PR/commit context

### 4.7 No feature flag / per-pipeline config (P3)
- No mechanism to enable/disable specific features per pipeline or per repo.
- refined-github uses `options-storage.ts` with per-feature enable/disable.


## 5. Next Steps — Prioritized

### Immediate (this week)
1. **Fix clippy errors** (Section 1.1-1.3) — blocks `-D clippy` CI
2. **Add `#[instrument]` spans** to `CiEngine::new`, `CiEngine::start`, `Scheduler::enqueue` — P1 tracing gap
3. **Wire `gitforge-build`** into a service or remove the crate if abandoned

### Short term (next sprint)
4. **Add scheduler integration tests** — P1, highest-value gap (10k lines, 0 integration tests)
5. **Fix dashboard auth** — P1, prevents unauthenticated stats access
6. **Implement SARIF deduplication** — P1, directly solves the "1 security relevant alert" merge-blocker
7. **Add push-event E2E test** — P1, validates the critical path

### Medium term
8. **Add integration tests** for review, storage, and build crates
9. **Add audit log system** — P2, compliance requirement
10. **Add pipeline schema versioning** — P2, prevents silent pipeline breakage
11. **Add LFS support** — P1 for a Git hosting service, P2 for a CI tool

### Low priority
12. Remove unused workspace deps (bollard, hostname, tokio-util, thiserror)
13. Add per-pipeline feature flags
14. Dashboard UX improvements from refined-github patterns

