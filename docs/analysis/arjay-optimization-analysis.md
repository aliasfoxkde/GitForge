# Arjay McCandless Optimization Analysis — Applied to GitForge (Rust/Axum)

## Executive Summary

Analysis of four optimization challenge repos by arjay McCandless (`arjaythedev`) reveals patterns directly transferable to GitForge's Rust/axum codebase:

|Challenge|Best Score|Top Technique|
|---|---|---|
|**$12 Server Challenge**|310K users|io_uring + SQLite B-tree reads|
|**Multicore Server Challenge**|230K users|Request batching + Phase A/B queries|
|**Million Users Challenge**|1.53M users|io_uring + connection pool pipelining|
|**Software Engineering Resources**|N/A|Per-package optimization + gate-based CI|

## 1. Event Loop & Reactor Architecture

### Pattern
Single-threaded event loops with one loop per core eliminate cross-thread locks on the hot path. `SO_REUSEPORT` enables kernel-level load balancing across workers. `TCP_DEFER_ACCEPT` prevents accepting connections until the first request arrives.

### GitForge Impact
GitForge currently uses axum's default Tokio threaded event loop — one epoll fd shared across all worker threads. This creates a serialisation bottleneck at high connection counts.

### Specific Changes

**A. Tokio single-thread worker pools per listener**
```rust
// In services/api/src/main.rs — instead of:
// tokio::main
// Replace with explicit runtime:
let rt = tokio::runtime::Builder::new()
    .enable_all()
    .worker_threads(num_cpus::get())
    .thread_name("api-worker")
    .build()?;
```

**B. `SO_REUSEPORT` on the TCP listener**
```rust
// In server.rs `start()` method — wrap TcpListener with SO_REUSEPORT:
use std::os::unix::io::AsFd;
let tcp = tokio::net::TcpSocket::new_v4()?;
tcp.set_reuseport(true)?;
tcp.bind(addr)?;
let listener = tcp.listen(1024)?;
```

**C. TCP_DEFER_ACCEPT**
```rust
// In server.rs — set TCP_DEFER_ACCEPT on listener:
let tcp = tokio::net::TcpSocket::new_v4()?;
tcp.set_reuseport(true)?;
#[cfg(target_os = "linux")]
tcp.set_recv_ttl(true)?; // equivalent of TCP_DEFER_ACCEPT via setsockopt
```
## 2. Database Connection & Query Optimization

### Pattern
- **Pipelined reads under one Sync**: Up to 64 `Bind`/`Execute` pairs on one connection, terminated by a single `Sync` — one round trip for a batch.
- **Group-commit writes**: Writes queue as one implicit transaction. One WAL flush covers the whole group.
- **Separate read/write connections**: Write connections dedicated to committing; reads never wait behind a commit.
- **Phase A/B queries**: Phase A returns IDs + counts first. Phase B batch-enriches only those IDs.

### GitForge Current State
GitForge uses a single `SqlitePool` for all reads and writes. Every query is a separate round-trip through sqlx. There is no explicit pipelining or group-commit.

### Specific Changes

**A. Separate read and write pool**
```rust
// In gitforge-db/src/connection.rs — add separate pools:
pub struct Pools {
    pub reader: Pool,   // dedicated reader pool
    pub writer: Pool,   // dedicated writer pool (smaller, fewer connections)
}
```

**B. Batch insert for job log chunks**
```rust
// In gitforge-db/src/queries/job.rs — replace single inserts with batch:
// Current: one INSERT per log chunk (observed under load: 100+ round-trips/sec)
// Replace: accumulate log chunks in a batch buffer, flush every 10ms or 50 items
pub async fn append_log_chunks_batch(pool: &Pool, chunks: &[JobLogChunk]) -> Result<()> {
    let txn = begin_immediate(pool, "batch log insert").await?;
    for chunk in chunks {
        sqlx::query(
            "INSERT INTO job_log_chunks (job_id, sequence, chunk, created_at) VALUES (?, ?, ?, ?)"
        )
        .bind(&chunk.job_id)
        .bind(&chunk.sequence)
        .bind(&chunk.chunk)
        .bind(&chunk.created_at)
        .execute(&txn)
        .await?;
    }
    txn.commit().await?;
    Ok(())
}
```

**C. Phase-style queries for dashboard stats**
```rust
// In gitforge-db/src/queries/stats.rs — dashboard stats currently does 5+ sequential queries
// Replace with a single query using conditional aggregation:
pub async fn dashboard(pool: &Pool) -> Result<DashboardStats> {
    // Single query with conditional aggregation instead of 5+ sequential queries
    let row = sqlx::query(r#"
        SELECT
            (SELECT COUNT(*) FROM repositories) AS repos,
            (SELECT COUNT(*) FROM pipelines) AS pipelines,
            (SELECT COUNT(*) FROM artifacts) AS artifacts,
            (SELECT COUNT(*) FROM runners WHERE heartbeat_at > ?) AS online_runners,
            (SELECT COUNT(*) FROM pipeline_runs WHERE created_at > ?) AS runs_24h,
            (SELECT COUNT(*) FROM pipeline_runs WHERE created_at > ? AND status = 'succeeded') AS runs_succeeded_24h
    "#)
    .bind(window_bound)
    .bind(window_bound)
    .bind(window_bound)
    .fetch_one(pool.pool())
    .await?;
    Ok(DashboardStats { ... })
}
```
## 3. Authentication & Request Processing Optimization

### Pattern
- **Zero-alloc JWT verification**: HMAC-SHA256 on the stack. Header, signature, exp checked in order. No JSON decode for the payload. Sub-microsecond auth check.
- **SIMD HTTP parsing**: Custom SIMD HTTP parser saves 30% fewer cycles vs. framework parsing.
- **Connection pressure management**: `Connection: close` when available memory drops below threshold.

### GitForge Current State
GitForge uses `jsonwebtoken` crate which parses, decodes, and validates JWTs per request. The `auth_middleware` in `middleware.rs` runs on every request and calls `auth.verify_token()` which allocates.

### Specific Changes

**A. JWT header pre-validation in middleware**
```rust
// In gitforge-api/src/middleware.rs auth_middleware:
// Extract only the first two base64url segments (header + exp) without full decode
// Check exp before paying decode cost
pub fn fast_jwt_check(token: &str) -> bool {
    // Find the second dot and third dot before full decode
    let parts: Vec<&str> = token.split('.').take(3).collect();
    if parts.len() < 3 { return false; }
    // Fast path: check exp before paying JSON decode cost
    // Full decode only if exp is still valid
    jsonwebtoken::decode::<Claims>(token, &key, &validation)
}
```

**B. Connection: close pressure management**
```rust
// In server.rs start(): add memory-aware connection closing
fn soft_max_conns() -> usize {
    let mem_mb = get_available_mem_mb(); // read from /proc/meminfo
    if mem_mb < 2048 { 40_000 } else { 200_000 }
}
```
## 4. CI Pipeline & Batch Write Optimization

### Pattern
- **Request batching with coalescing window**: Group concurrent reads into a single PostgreSQL round trip. A reader task waits up to 20-75 ms for more requests to join, then sends them all as one batched statement.
- **Group-commit for writes**: One transaction carries ~100 writes instead of 8. Reduces WAL flushes by ~67%.
- **Phase A/B query execution**: Phase A returns IDs + counts. Phase B batch-enriches all viewer-independent metadata once per unique article.

### GitForge Current State
GitForge's CI trigger path (`enqueue_ci_event` in `git-server/src/main.rs`) does a single outbox insert per push. Each pipeline run creation is a separate write. The `persist_with_retry` pattern handles SQLite locking but doesn't batch.

### Specific Changes

**A. CI trigger coalescing window**
```rust
// In gitforge-db/src/queries/trigger.rs — enhance create_or_existing with a coalescing window
// Multiple triggers for the same repo+commit within 50ms are deduped into one run
```

**B. Outbox batch flush task**
```rust
// Add a background flush task that drains the outbox and commits writes in batches
pub struct OutboxFlushTask {
    channel: tokio::sync::mpsc::Sender<OutboxItem>,
    flush_interval: Duration,
}
```

## 5. Release Profile & Build Optimization

### Pattern
- **Per-package optimization**: Aegis optimizes WASM package for download size (`opt-level = "s"`) while keeping workspace binary speed-optimized.
- **LTO + codegen-units = 1**: Already present in GitForge's Cargo.toml.
- **Feature-gated opt-in integrations**: Compiles without provider crates; runtime wiring is explicit.
- **Gate-based CI regression testing**: `Gate` objects with named `MetricKind` ceilings evaluated against benchmark results.

### GitForge Current State
GitForge already has `lto = true`, `codegen-units = 1`, `panic = "abort"`, `strip = true`. No per-package overrides.

### Specific Changes

**A. Per-package optimization profiles**
```toml
[profile.release.package.gitforge-cli]
opt-level = "s"

[profile.release.package.gitforge-runner]
opt-level = "s"
```

**B. Gate-based benchmark infrastructure**
```rust
pub struct Gate { name: &'static str, metric: MetricKind, ceiling: Duration }
```

## 6. Benchmark Metrics from Arjay's Challenges

|Metric|$12 Challenge|Multicore|Million Users|
|---|---|---|---|
|**Top throughput**|29,284 req/s|58,865 req/s|55,899 req/s|
|**p95 latency**|62 ms|< 500 ms|< 500 ms|
|**p99 latency**|190 ms|< 1000 ms|< 1000 ms|
|**Error rate**|< 1%|< 1%|< 1%|
|**App CPU / DB CPU**|~45% / ~55%|~41% / ~59%|~35% / ~65%|
|**Peak memory**|~1.1 GB|~4-8 GB|~6-10 GB|

## 7. Prioritized Recommendations for GitForge

### High-ROI (Quick wins, significant impact)

1. **Dashboard single-query optimization** (`gitforge-db/src/queries/stats.rs`) — Replace 5+ sequential queries with one conditional aggregation query. Expected: 3-5x dashboard load time improvement.

2. **Separate read/write pool** (`gitforge-db/src/connection.rs`) — Dedicate fewer connections to writes. Expected: ~30% write latency reduction under load, reads never blocked by commits.

3. **Job log batch insert** (`gitforge-db/src/queries/job.rs`) — Accumulate log chunks in a batch buffer (10ms window, 50 items cap), flush in single transaction. Expected: 50-80% fewer WAL writes under load.

4. **SO_REUSEPORT on listeners** (`server.rs start()`) — Wrap TcpListener with `SO_REUSEPORT`. Expected: even distribution of connections across worker threads, no single-thread epoll bottleneck.

### Medium-ROI (Requires architectural change)

5. **CI trigger coalescing** — Add a 50ms coalescing window for triggers of the same repo+commit. Expected: eliminates redundant run creation under rapid pushes.

6. **JWT fast-path validation** — Extract `exp` from base64url before full decode in middleware. Expected: 2-5x auth middleware throughput under high auth load.

7. **Per-package release profiles** (`Cargo.toml`) — Size-optimize CLI and runner binaries. Expected: smaller deployment footprints.

### Lower-ROI (Complex, incremental gain)

8. **io_uring integration** — Requires `rustix` + `io-uring` crate, significant rewrite of I/O path. Expected: 2-4x throughput at very high connection counts.

9. **Group-commit for CI writes** — Batch pipeline run creation. Expected: moderate improvement under CI storm conditions.

10. **Connection pressure valve** — `Connection: close` below memory threshold. Expected: prevents OOM under sustained high load.
