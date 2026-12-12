# Primary Stack Hill-Climb Roadmap — GitForge

**Date:** 2026-12-12
**Revision audited:** `feat/ci-trigger-ref-filter-20261211b` @ `3ac38455`
(working tree clean)
**Evidence:** static source audit only. Host I/O pressure was critical, so no
build, Docker run, or load probe was executed. Numbers below are targets to be
measured, not results.
**Branch:** `audit/hill-climb-roadmap-2026-12-12`. Retarget onto `main` before
merging; this document changes no code.

## Objective for this repository

GitForge is the compute and CI authority. The climb optimizes host pressure
(S3) first, because every other repository's measurements depend on it, then
scheduler latency (S4), then storage growth. Job success attribution (S2) is
the guardrail: a faster scheduler that loses or double-runs jobs is a
regression.

## Baseline bottlenecks

| Rank | Finding | Evidence |
| --- | --- | --- |
| P1 | Global scheduler write lock held across a durable DB write | `crates/gitforge-scheduler/src/assigner.rs:1771,1981` |
| P1 | Full reconciliation per runner poll, plus the 5 s tick | `crates/gitforge-scheduler/src/server.rs:714-721`, `services/ci/src/main.rs:585-595` |
| P1 | One SQLite file, five connections per process, four services | `crates/gitforge-db/src/connection.rs:306-323`, `config.toml.example:17` |
| P2 | O(queue) fair peek per admission | `crates/gitforge-scheduler/src/queue.rs:165-172` |
| P2 | Cache has no eviction/TTL/size cap | `crates/gitforge-storage/src/filesystem.rs:269-297` |
| P2 | Artifact sweep only at CI startup; job logs never retained out | `services/ci/src/main.rs:426-463`, `crates/gitforge-storage/src/job_logs.rs:15-32` |
| P2 | Runner has no local capacity bound; pause/drain has no runner consumer | `crates/gitforge-runner/src/agent.rs:1246-1310,1147-1170`, `crates/gitforge-sandbox/src/active_jobs.rs:1-30` |
| P2 | Process pool ignores job weight | `crates/gitforge-process/src/pool.rs:82-90` |
| P2 | Sandbox disk limit is metadata only | `crates/gitforge-sandbox/src/docker.rs:485-492` |

## Iterations

### G1 — Instrument the pressure surface

- **Primary:** S2 attribution (prerequisite for everything else).
- **Scope:** `gitforge-metrics`, scheduler `io_pressure.rs`, runner `agent.rs`,
  CI gauge loop.
- **Change:** export PSI io/cpu gauges, runner active-jobs and capacity,
  artifact/cache/workspace/log bytes, lease age, and the already-defined
  `job_duration_seconds` (`crates/gitforge-metrics/src/lib.rs:32`).
- **Acceptance:** every gauge is non-zero under a synthetic job and appears in
  one scrape dump.
- **Risk:** low. **Receipt:** metric names plus a scrape dump.

### G2 — Shrink the scheduler lock scope and dedupe reconciliation

- **Primary:** S4 scheduler latency; S2 guardrail.
- **Scope:** `assigner.rs` (`process_queue_with_io_pressure`,
  `assign_with_lease`), `server.rs`.
- **Change:** persist the lease before taking the write lock (or release the
  lock around the await), and coalesce runner-poll-triggered passes into the
  tick so N runners produce one pass per 5 s.
- **Acceptance:** max write-lock hold < 50 ms with an injected 20 s DB write;
  reconciliation pass count is independent of runner count.
- **Risk:** lease race; add a claim-vs-cancel test.
- **Receipt:** concurrency test plus a lock-hold histogram.

### G3 — Bound storage growth

- **Primary:** S3 disk headroom.
- **Scope:** `gitforge-storage` (cache eviction, job-log retention),
  `services/ci` (periodic sweep).
- **Change:** size/age caps with receipts; move the artifact sweep into the
  reconciliation loop.
- **Acceptance:** a simulated 30 days of writes keeps each root under its cap
  and reports reclaimed bytes.
- **Risk:** low; never delete an artifact with an active owner.
- **Receipt:** retention test plus a reclaimed-bytes metric.

### G4 — Runner-local admission and drain attestation

- **Primary:** S3 host pressure.
- **Scope:** `gitforge-runner/agent.rs`, `gitforge-sandbox/active_jobs.rs`,
  scheduler defer endpoint, heartbeat response parsing.
- **Change:** capacity semaphore, local PSI check before claim, defer on
  refusal, and a `drain_ack` for the current generation.
- **Acceptance:** a runner never exceeds capacity when the scheduler
  over-assigns; a paused runner's receipt records active jobs and containers.
- **Risk:** medium; a bad defer loop can starve the queue.
- **Receipt:** integration test with an over-assigning scheduler.

### G5 — Reduce DB contention

- **Primary:** S4 p95 acquire/write-retry.
- **Scope:** `gitforge-db/connection.rs`, job-log writes,
  `queries/stats.rs:31-60`.
- **Change:** size reader/writer pools per process, batch log appends, collapse
  the dashboard into one query.
- **Acceptance:** p95 pool acquire and write retries drop against a recorded
  baseline under the same load.
- **Risk:** medium. **Receipt:** before/after perfprobe plus metrics.

### G6 — Scale the dispatch queue

- **Primary:** S4 dispatch CPU.
- **Scope:** `crates/gitforge-scheduler/src/queue.rs`.
- **Change:** maintain an ordered index instead of rescanning all queued jobs
  per admission.
- **Acceptance:** dispatch CPU per tick stays flat from 100 to 5,000 queued
  jobs. **Risk:** medium. **Receipt:** queue benchmark.

### G7 — Enforce disk accounting

- **Primary:** S3 disk headroom.
- **Scope:** `gitforge-sandbox/docker.rs`, `limits.rs`, image lifecycle.
- **Change:** apply a real per-job disk bound (storage-opt or pre/post
  measurement) and prune unreferenced images with an ownership proof.
- **Acceptance:** an over-limit job fails visibly; Docker disk usage stays
  bounded across 100 jobs.
- **Risk:** medium-high (storage driver); confirm the daemon supports it.
- **Receipt:** overage test plus `docker system df` before/after.

## Order and gates

`G1` is source-only and leads. `G2` and `G4` are the pressure pair and should
land before any other repository starts build-heavy iterations. `G3` and `G7`
are storage safety. `G5` and `G6` are throughput work and come last.

## Open questions

- Which storage driver supports per-container disk quota in the target
  deployment?
- Is the 5-connection pool intentional sizing for one SQLite file?
- Does pause mean "stop new assignments" or "drain running jobs"? The receipt
  schema implies the latter; the scheduler implements the former.
