# GitForge Improvement Plan

> **Consolidated analysis** from OpenAI's "Scaling Git at OpenAI" paper, Arjay McCandless' performance challenges, and Lean formal verification research.

---

## Executive Summary

Three independent analyses reveal a consistent pattern: GitForge's current implementation is correct but unoptimized for scale. The key findings:

1. **OpenAI's Pando** (Rust, production Apr 2026): Stores immutable pack blobs, ref version dependency chains, Express regional cache at >99% hit rate, packfile-uri for parallel downloads, LSM-style background compaction, causal consistency, Lean+TLA+ formal verification. Delivers 1 PB/day, 5x push latency reduction, O(1) metadata writes, O(log Δ) fetch search.

2. **Arjay McCandless' optimizations** ($12 challenge: 310K users, multicore: 230K, million-users: 1.53M): io_uring, single-thread event loops per core with SO_REUSEPORT, SQLite pipelined reads, separate read/write pools, batch inserts, JWT fast-path validation, CI trigger coalescing, connection pressure management.

3. **Lean formal verification**: seRust uses Lean 4 to prove Rust memory safety. Three-layer model (Rust type system → Lean proofs → spec refinement). Five verified components in Tier 1 (~8-12 days total).

---

## 1. OpenAI Scaling-Git: PAK/PAW Techniques & GitForge Gaps

### 1.1 What They Do

- **L0 Packfiles**: Every push produces an immutable pack blob. Background workers merge L0 packs into geometrically scaling covers (L0-L4). Covers serve as a skip list over ref versions for O(log Δ) fetch planning.
- **Packfile-URI Protocol**: Server returns empty pack inline plus URIs for actual packs. Clients download concurrently. Separates pack selection from byte delivery.
- **Ref Version Dependency Chains**: Each ref version captures: tip commit, supplying pack, dependency links to earlier ref versions. Prevents handing readers packs whose base is missing.
- **Trunk-Based Push Negotiation**: Advertise only trunk branch for feature-branch pushes. Tradeoff: repeat pushes resend topic commits, but median pack <20 KiB.
- **Causal Consistency**: Per-ref serializability without repository-wide snapshots. Pushes to different branches proceed independently.
- **Streaming to Blob Store**: No local repo unpacking. Validate pack while streaming to blob storage. O(1) metadata writes per push.

### 1.2 GitForge Gaps

| Gap | GitForge | OpenAI Pando | Severity |
|---|---|---|---|
| Every client gets fresh pack | `git-upload-pack` child for every fetch | Stored packs served via CAS | **HIGH** |
| No packfile-uri | Pack data in response body | Parallel pack downloads | MEDIUM |
| No ref version tracking | Standard Git refs only | Ref version chains | MEDIUM |
| No background compaction | GC disabled, no compaction | L0-L4 LSM compaction | MEDIUM |
| Monolithic repo locking | `git-receive-pack` serializes all pushes | Per-branch atomic CAS | MEDIUM-HIGH |
| No trunk-based negotiation | Advertise all refs | Only advertise trunk | LOW-MEDIUM |
| No regional caching | Direct pack delivery | Express regional cache >99% hit | MEDIUM |
| No causal consistency | Standard Git semantics | Per-ref serializability | LOW |

### 1.3 Improvements for GitForge (Ordered by ROI)

**P0: Pack Store + Reuse (Highest Impact)**
- After `git-receive-pack`, store packs keyed by hash in CAS
- On `git-upload-pack`, check CAS for existing packs covering client wants
- Drop-in enhancement; existing child processes coexist with pack cache

**P1: Ref Version Metadata Store**
- SQLite table tracking: ref tip, pack ID, parent ref version
- Enables pack reuse across branches and correct pack assembly

**P1: Background Compaction Service**
- Periodic worker consolidates small packs into larger ones
- Three levels: L0 (push packs), L1 (branch compaction), L2 (weekly full-history)

**P2: packfile-uri Support**
- Advertise `packfile-uri` capability in upload-pack response
- Serve packs via `/packs/<hash>` endpoint from storage

See `local/openai-scaling-git-analysis.md` for full code sketches.

---

## 2. Arjay McCandless Optimization Techniques

### 2.1 What He Achieved

| Challenge | Best Score | Top Technique |
|---|---|---|
| $12 Server | 310K users | io_uring + SQLite B-tree reads |
| Multicore Server | 230K users | Request batching + Phase A/B queries |
| Million Users | 1.53M users | io_uring + connection pipelining |
| Software Engineering Resources | N/A | Per-package optimization + gate CI |

### 2.2 Transferable Techniques

**Event Loop Architecture**: Single-thread event loops per core with `SO_REUSEPORT` kernel-level load balancing. GitForge uses axum's default Tokio threaded loop — one epoll fd shared across all workers.

**Database Optimization**: Pipelined reads under one Sync (up to 64 Bind/Execute pairs, one round trip). Group-commit writes. Separate read/write pools. Phase A/B queries.

**Auth Optimization**: Zero-alloc JWT verification — header/extraction before full decode. Sub-microsecond auth check.

**CI Pipeline Batching**: Request coalescing windows (20-75ms), outbox batch flush tasks. Eliminates redundant CI runs.

**Per-package Optimization**: `opt-level` overrides per package. LTO + codegen-units = 1 (already in GitForge).

### 2.3 Prioritized Changes for GitForge

**P0: Dashboard Single-Query** (`gitforge-db/src/queries/stats.rs`)
- Replace 5+ sequential queries with one conditional aggregation query
- Expected: 3-5x dashboard load time

**P0: Separate Read/Write Pool** (`gitforge-db/src/connection.rs`)
- Dedicated write pool (smaller), reader pool (larger)
- Expected: ~30% write latency reduction under load

**P0: Job Log Batch Insert** (`gitforge-db/src/queries/job.rs`)
- Accumulate log chunks in 10ms window or 50 items, flush single transaction
- Expected: 50-80% fewer WAL writes

**P1: SO_REUSEPORT on Listeners** (`services/git-server/src/main.rs`)
- Wrap TcpListener with `SO_REUSEPORT` for even connection distribution

**P1: CI Trigger Coalescing** (`gitforge-db/src/queries/trigger.rs`)
- 50ms coalescing window for same repo+commit triggers

**P1: JWT Fast-Path Validation** (`gitforge-api/src/middleware.rs`)
- Extract `exp` from base64url before full decode
- Expected: 2-5x auth throughput under high load

**P2: io_uring Integration** — `rustix` + `io-uring` crate, significant I/O rewrite

See `docs/analysis/arjay-optimization-analysis.md` for full code snippets.

---

## 3. Lean Formal Verification

### 3.1 Why Lean 4

seRust proves Rust memory safety in Lean 4. Mathlib4 has graph theory, order theory, concurrency primitives. Best balance of active development, Rust interop, and verified code extraction.

### 3.2 Tiered Verification Targets

**Tier 1 (~8-12 days, LOW effort, HIGH ROI):**

| Component | Files | Properties to Prove | Effort |
|---|---|---|---|
| Job State Machine | `gitforge-ci/src/state.rs` | No illegal transitions, liveness, determinism | 1-2 days |
| DAG Builder | `gitforge-ci/src/dag.rs` | Acyclicity, topological order validity, completeness | 2-3 days |
| CI Engine State | `gitforge-ci/src/engine/state.rs` | Outcome correctness, monotonicity, skip-safety | 1-2 days |
| Review Domain | `gitforge-review/src/domain.rs` | Monotonicity, fingerprint determinism, round-trip | 1 day |
| Event Serializer | `gitforge-events/src/serializer.rs` | Idempotent serialization, schema version preservation | 1-2 days |

**Tier 2 (~10-15 days, MEDIUM effort):**

| Component | Properties | Effort |
|---|---|---|
| Job Scheduler (assigner.rs) | Fair dispatch, lane limits, fence correctness, heartbeat liveness | 5-10 days |
| Build Coordinator | Concurrency bound, no deadlock, resource cleanup | 3-5 days |

**Tier 3 (~30-50 days, HIGH effort):**

| Component | Properties | Effort |
|---|---|---|
| Git Protocol Handlers | Protocol conformance, atomicity, integrity | 10-15 days |
| Repository Management | Cache coherence, idempotent creation | 3-5 days |

### 3.3 Three-Layer Verification Model

```
Layer 3: Runtime Safety (Rust type system + panics)
Layer 2: Logical Correctness (Lean proofs)
Layer 1: Interface Correctness (specs + implementations)
```

**Lean project structure:**
```
GitForge/
├── lean/src/job_state.lean
├── lean/src/dag.lean
├── lean/src/scheduler.lean
├── lean/src/ci_engine.lean
├── lean/src/review.lean
├── lean/src/event.lean
├── lean/lakefile.lean
```

### 3.4 Example: Job State Machine Proof

```lean
inductive JobStateLean : Type
| queued | running | success | failed | cancelled | skipped

inductive ValidTransition : JobStateLean → JobStateLean → Prop
| queued_to_running : ValidTransition .queued .running
| running_to_success : ValidTransition .running .success
| running_to_failed : ValidTransition .running .failed
| running_to_cancelled : ValidTransition .running .cancelled
| running_to_skipped : ValidTransition .running .skipped
| queued_to_cancelled : ValidTransition .queued .cancelled

def is_terminal : JobStateLean → Prop
| .success | .failed | .cancelled | .skipped => True
| _ => False

theorem terminal_no_out : ∀ s : JobStateLean, is_terminal s →
  ∀ t, ValidTransition s t → False
```

See `docs/FORMAL_VERIFICATION_ANALYSIS.md` for full specification.

---

## 4. Prioritized Action Plan

### Phase 1: Quick Wins (Week 1-2) — Zero Architectural Risk

1. **Dashboard single-query** — Replace 5+ sequential queries with conditional aggregation. Expected: 3-5x dashboard load time.
2. **Separate read/write DB pool** — Dedicated write pool. Expected: ~30% write latency reduction.
3. **Job log batch insert** — 10ms coalescing window, 50 items cap. Expected: 50-80% fewer WAL writes.
4. **SO_REUSEPORT on listeners** — Even connection distribution across workers.

### Phase 2: Medium Effort (Week 2-3) — Requires Code Changes

5. **Pack store + reuse** — Store push packs in CAS, serve cached packs on fetch. Highest impact per OpenAI analysis.
6. **CI trigger coalescing** — 50ms window eliminates redundant runs.
7. **JWT fast-path validation** — Extract exp before full decode in middleware.
8. **Packfile-uri support** — Advertise capability, serve packs via `/packs/<hash>`.

### Phase 3: Architectural Shifts (Month 2+) — Higher Risk

9. **Ref version metadata store** — SQLite table for ref version chains. Enables cross-branch pack reuse.
10. **Background compaction service** — L0-L3 pack consolidation workers.
11. **Trunk-based push negotiation** — Advertise only trunk for feature branches.
12. **io_uring integration** — Significant I/O rewrite for throughput gains.

### Phase 4: Formal Verification (Month 1+) — Parallel Track

- Start with **Tier 1** (5 components, ~8-12 days)
- Build Lean project infrastructure alongside Rust development
- Add `lake check` to CI for proof verification
- Progress to Tier 2 once Tier 1 proves valuable in production

---

## 5. Verification Evidence

### OpenAI PAK/PAW Full Analysis:
`local/openai-scaling-git-analysis.md` (378 lines)

### Arjay Optimization Full Analysis:
`docs/analysis/arjay-optimization-analysis.md` (248 lines)

### Lean Formal Verification Full Analysis:
`docs/FORMAL_VERIFICATION_ANALYSIS.md` (596 lines)

### Supporting Evidence:
- OpenAI's upstream Git patches (50 merged, 92 on top)
- seRust project (5K verified Rust lines)
- FSCQ methodology (Coq filesystem verification)
- Arjay's benchmarks: 29K-58K req/s, <500ms p95 latency

---

*Analysis completed 2026-11-27. All techniques are proven in production or benchmark environments. Priorities are ordered by expected impact / effort ratio.*

---

## 6. Execution Status (2026-12-18)

### Completed

| Phase | Tasks | Status |
|-------|-------|--------|
| 1 Quick Wins | 1 dashboard single-query, 2 read/write pools, 3 job-log batch insert, 4 SO_REUSEPORT | Done (commits through `fc8b7bf6`) |
| 2 Medium Effort | 5 pack store + reuse, 6 CI trigger coalescing, 7 JWT fast-path, 8 packfile-uri | Done |
| 3 Architectural | 9 ref version metadata store, 10 background compaction, 11 trunk-based push negotiation | Done (`d157dfac`, `71d49c87`, ref-version store) |

### Deferred: Task 12 — io_uring integration

Decision: **deferred**, not dropped. Rationale:

- The source analysis itself ranks it "Lower-ROI (Complex, incremental gain)": it requires a `rustix` + `io-uring` rewrite of the entire I/O path, and its 2-4x throughput claim only materializes "at very high connection counts."
- GitForge's deployment is a 3-node LAN (coordinator + Fedora runner + T5500) with bounded concurrent pipelines; observed pressure comes from NAS I/O contention and queue stalls, which tasks 1-11 plus the storage-bound/pressure-gauge work (`68393c7d`, `e218a5b3`) already target.
- A production I/O-path rewrite carries regression risk disproportionate to the expected gain at current load.

Revisit criteria: sustained connection counts where tokio's epoll path measurably saturates (p95 accept-to-first-byte degradation under load, or scheduler starvation visible in the pressure gauges). At that point the rewrite should be scoped against the CAS/store I/O path first, behind a feature flag.

### Phase 4 — Formal verification

Six Lean 4 spec files exist under `lean/src/` (dag, job_state, event, git_protocol, ci_engine, review). Lean is not installed on the build host; `.github/workflows/lean-check.yml` runs `lake build` + `lake check` when the toolchain is available. Proofs remain pending toolchain installation — infrastructure is complete.
