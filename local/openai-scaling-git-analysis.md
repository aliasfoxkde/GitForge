# OpenAI Scaling Git Analysis — Learnings for GitForge

*Based on OpenAI's "Scaling Git at OpenAI" (Nov 2, 2026) and secondary coverage from InfoQ, Classmethod, Idlen, Tony Bai, and upstream Git patches.*

---

## 1. OpenAI's PAK/PAW Techniques

OpenAI calls their approach **Pando**. The key techniques are:

### 1.1 Ref Versioning (their "PAK" — Pack-as-Immutable-Knowledge)

When a client pushes to a branch, Pando stores the incoming packfile as an **immutable blob** in a blob store. Each time the branch moves, Pando records a **ref version** containing the new tip commit, the pack that supplied it, and any earlier ref versions the pack depends on, in a metadata store. Both stores are horizontally scalable.

A push to trunk adds an incremental pack. Each push to a side branch includes the topic's earlier commits again, so a client with the advertised trunk version can fetch the topic in one pack. This is a form of causal consistency.

### 1.2 Ref Versions as Dependency Chains

A ref version is not just "branch name -> commit ID." It carries:
- The new tip commit hash
- The packfile that supplies it
- Links to earlier ref versions that the pack depends on

This means fetching any branch tip means traversing a dependency chain of ref versions and assembling packs from the blob store. The dependency tracking prevents the common problem of handing a reader a pack whose base is missing.

### 1.3 Packfile Reuse Across Readers (their "PAW" — Pack-as-Workload)

Traditional Git servers compute a fresh packfile for each client based on that client's "have" and "want" lists. Pando instead stores every pushed packfile as an immutable blob, records each new branch tip and its dependencies in a metadata store, and on fetch selects stored packs that cover what the client needs. It hands back download links through `packfile-uri`, an existing but rarely used Git protocol feature. A cache service called **Express** serves the bytes from regional caches with hit rates above 99%.

The server tells the client the URI from which to download a pack. Pando leaves the pack in the response empty and has the client obtain the actual data via the URI. Delivery of the actual data is handled separately, so pack selection and pack delivery can each scale independently.

### 1.4 Trunk-Based Base Selection for Push Negotiation

Pando advertises only the trunk branch when a client pushes a new feature branch, rather than listing every ref. With millions of branches, the full ref advertisement alone can exceed 100 MiB. The tradeoff is that repeat pushes to a branch resend everything not on trunk; in OpenAI's monorepo the median pack produced this way was under 20 KiB and the 99th percentile under 3 MiB.

### 1.5 Explicit Haves

OpenAI's Git fork introduced **explicit haves** — an improvement that separates communicating the current position of the branch being updated from specifying the history that may be omitted from the pack. This lets `--force-with-lease` check that the working branch hasn't moved from what was expected, while the pack itself can be built on top of the trunk. "Checking the branch update" and "optimizing the data sent" are treated as separate problems.

### 1.6 LSM-Style Compaction (Background Pack Consolidation)

Just reusing packs would mean handing a large number of small packs to a reader who hasn't fetched for a long time. So Pando performs compaction in the background:

- Taking the smallest-unit packs created by pushes as L0, it groups ranges of consecutive ref versions into a cover, and further groups wider ranges into higher levels.
- When a cover is sufficiently filled, the objects in that range are reconstructed into a single pack.
- Lower-level packs are retained even after consolidation, because there are readers that are only slightly behind, who benefit from reading individual objects.

OpenAI reports up to four levels of covers. The search cost of pack selection at fetch time is O(log Δ), where Δ is the shortest ref version distance between what the client has and the fetch target.

---

## 2. What Optimizations OpenAI Uses

### 2.1 Performance Metrics (Production Results)
- Median push latency cut by nearly **5x** (80%)
- Delivers nearly a **petabyte of Git data per day**
- Clone and fetch can saturate a 10 Gbps link on a standard cloud VM
- Regional cache hit rates above **99%**
- Push time is **O(1)** in metadata operations (constant metadata reads/writes)
- Fetch search is **O(log Δ)** where Δ is ref-version distance

### 2.2 Consistency Model: Causal Consistency
OpenAI drops two assumptions most Git systems treat as requirements:

1. **No repository-wide snapshot.** Conventional designs order all reference updates across the whole repository, so a push to one branch can wait. Pando coordinates each branch independently. The only contended key is the branch pointer, protected by an atomic compare-and-swap.

2. **No unique packfile per client.** A normal Git server computes, for each fetch, the objects the client lacks and compresses a fresh packfile. Pando reuses stored packs.

The tradeoff: a client reading several branches may see them at different points in time. OpenAI argues that in practice, users and agents depend on the order of updates to a single reference, not the global ordering across all references.

### 2.3 Deployment Path
- Built in 10 weeks, core "designed by a single engineer, implemented by teams of agents, deployed by a handful of engineers"
- Written in **Rust**, production since April 2026
- First ran as a **read- and write-through proxy** in front of the old system (gradual migration)
- Ships its own Git build to developer machines and inside the ChatGPT desktop app
- Agents running GPT-6 Astra wrote **Lean and TLA+ specifications** to formalize a "theory of Pando", used to find bugs and prove properties
- Used a **Git conformance test suite** so agents could check changes against standard Git behavior

### 2.4 Client-Side Contributions Back to Git
- **Concurrent packfile-uri downloads** — two Git processes fetching the same pack can corrupt the temp file; fix staged and merged upstream
- **Cleanup after interrupted packfile downloads** — contributed upstream
- **New tracing** — contributed upstream
- **Parallel pack indexing** — in OpenAI's fork
- **Explicit haves** — in OpenAI's fork, tracked on a patch status page showing 50 patches upstream and 92 commits carried on top of upstream Git

### 2.5 Architecture Comparison: Why 3PC and WAL Failed Them
- **Three-phase commit (3PC)**: Each push requires multiple round trips to coordinate among replicas. Quorum puts replica disk performance and communication latency on the push path.
- **Write-ahead log (WAL)**: Even with packfiles uploaded in parallel, updates to a shared manifest compete with one another. Each replica still needs to read and index packs from blob storage before serving them locally.

Pando's key insight: the coordination bottleneck is not the blob store, it's the shared manifest/ref-update coordination. Per-branch coordination removes the cross-branch contention entirely.

---

## 3. Gaps Between GitForge's Implementation and OpenAI's Approach

Based on a thorough review of GitForge's current codebase, the following gaps exist:

### 3.1 Pack Serving: Every Client Gets a Fresh Pack
**GitForge current behavior:** `upload_pack` and `receive_pack` in `crates/gitforge-core/src/git_protocol/http.rs` spawn real `git-upload-pack` and `git-receive-pack` child processes for every request. Each fetch generates a brand-new packfile computed by the git binary itself. There is **no pack reuse** — the same objects get recompressed and retransmitted for every client that fetches them.

**OpenAI:** Stores every pushed pack as an immutable blob and serves stored packs to readers via `packfile-uri`, with Express regional caching at 99% hit rate.

**Gap severity:** HIGH. Under scale, pack generation is CPU-heavy and the same pack gets rebuilt for every client asking for it.

### 3.2 No Packfile URI Protocol Support
**GitForge current behavior:** GitForge does not implement or advertise the `packfile-uri` Git protocol extension. The pack data is embedded in the HTTP response body.

**OpenAI:** Uses `packfile-uri` to hand download URIs to clients, separating pack selection from byte delivery. This lets pack selection and pack delivery scale independently.

**Gap severity:** MEDIUM. Implementing `packfile-uri` would enable CDN-backed pack delivery and separate scaling of metadata from data paths.

### 3.3 No Ref Versioning / Dependency Tracking
**GitForge current behavior:** References are stored in the standard Git bare repo format (`refs/heads/*`, `refs/tags/*` as files or packed-refs). There is no metadata store tracking ref versions, pack dependencies, or causal chains.

**OpenAI:** Each ref version captures the new tip, the supplying pack, and dependency links to earlier ref versions. This enables correct pack assembly without repository-wide state.

**Gap severity:** MEDIUM. Without ref versioning, pack reuse cannot track which packs a given ref tip depends on.

### 3.4 No Background Compaction
**GitForge current behavior:** GC is disabled (`gc.auto=0`) but there is no background compaction at all. Packs remain as-is indefinitely. With high push volume, the repository accumulates many small packs.

**OpenAI:** LSM-style compaction merges small packs into larger "covers" across up to 4 levels. Lower-level packs are retained for readers only slightly behind the compacted range.

**Gap severity:** MEDIUM. Without compaction, fetch latency degrades linearly with the number of small packs accumulated over time.

### 3.5 No Per-Branch Push Coordination
**GitForge current behavior:** `git-receive-pack` handles pushes through the standard Git protocol. Concurrent pushes to different branches are serialized by Git's internal locking on the bare repository. Unrelated branch pushes contend on the same filesystem lock.

**OpenAI:** Pushes to different branches proceed independently. Only concurrent updates to the same ref are coordinated (via atomic compare-and-swap on the branch pointer).

**Gap severity:** MEDIUM-HIGH. Under high concurrency, the filesystem lock becomes a bottleneck.

### 3.6 No Trunk-Based Push Negotiation
**GitForge current behavior:** The ref advertisement in `build_ref_advertisement` lists all refs in the repository. With millions of branches, this advertisement itself becomes large (OpenAI reports >100 MiB).

**OpenAI:** Advertises only the trunk branch for feature-branch pushes, dramatically reducing advertisement size and ensuring packs are built on a common base that other readers will have.

**Gap severity:** LOW-MEDIUM. Relevant mainly at scale (thousands+ of branches).

### 3.7 No Explicit Haves
**GitForge current behavior:** Push negotiation uses standard Git capabilities. The current position of the branch being pushed and the history to omit from the pack are conflated.

**OpenAI:** Explicit haves separates branch position checking (for `--force-with-lease`) from pack optimization (trunk as common base).

**Gap severity:** LOW. A client-side improvement; would need a custom Git build.

### 3.8 No Regional Caching / CDN for Pack Delivery
**GitForge current behavior:** Pack data flows directly from the `git-upload-pack` child through the HTTP response to the client.

**OpenAI:** Express regional cache serves pack bytes with >99% hit rate. Multiple CI machines fetching the same commit get the pack from cache.

**Gap severity:** MEDIUM. Without regional caching, the same pack bytes are recompressed and retransmitted across network boundaries for each client.

### 3.9 No Causal Consistency Model
**GitForge current behavior:** Follows standard Git semantics — all refs visible to a client reflect a consistent (if not atomic) point-in-time state. This is the traditional model.

**OpenAI:** Adopts causal consistency — per-ref serializability but no repository-wide snapshot guarantee. A client reading several branches may see them at different points in time.

**Gap severity:** LOW for correctness, but represents a fundamental architectural shift. GitForge's standard model is actually safer; Pando's is a performance optimization that trades a consistency guarantee.

### 3.10 No Database-Backed Ref Metadata Store
**GitForge current behavior:** References are stored entirely in the filesystem bare repo. The database (`gitforge.db`) handles users, API keys, CI jobs, and SSH keys but has no persistent ref-version metadata for Git objects.

**OpenAI:** Metadata store is horizontally scalable and separate from blob storage. Ref versions and pack dependencies live in the metadata store; pack data lives in blob storage.

**Gap severity:** MEDIUM-HIGH. A separate metadata store enables horizontal scaling independent of storage backend.

### 3.11 No Formal Verification of the Git Protocol
**GitForge current behavior:** Uses standard Git conformance testing (spawn children, check exit codes) and unit tests for protocol handlers. No formal proofs of protocol correctness.

**OpenAI:** Agents running GPT-6 Astra wrote **Lean and TLA+ specifications** to formalize a "theory of Pando", used to find bugs and prove properties of the system.

**Gap severity:** MEDIUM. Critical for systems with complex concurrent behavior like ref updates, push negotiation, and pack assembly.

### 3.12 No Migration Path
**GitForge current behavior:** GitForge is a greenfield system; there is no "old Git server" to proxy through.

**OpenAI:** First ran Pando as a **read- and write-through proxy** in front of the old system, enabling gradual migration without interrupting engineering work.

**Gap severity:** N/A for GitForge (greenfield), but worth noting as a deployment pattern.

---

## 4. Specific Improvements GitForge Can Apply

### 4.1 IMMEDIATE: Packfile Reuse + Store-and-Reuse Pattern
**Priority:** P0 — This is the single biggest performance win OpenAI reports.

**What to implement:**
- After `git-receive-pack` completes, scan the resulting objects and store each unique packfile in a content-addressable blob store (e.g., keyed by pack hash).
- On `git-upload-pack`, before spawning a fresh `git-upload-pack` child, check the blob store for existing packs that cover the client's wants.
- Serve matching packs directly from storage instead of recomputing them.

**Architecture for GitForge (simplified Pando):**
```rust
// crates/gitforge-core/src/pack_store.rs
pub struct PackStore {
    root: PathBuf,
    // In production: S3-compatible blob store
}

impl PackStore {
    // Store a pack, keyed by its hash
    pub async fn store_pack(&self, pack_data: &[u8]) -> Result<PackId>;
    // Look up packs by the objects they contain
    pub async fn lookup_packs(&self, wanted_objects: &[ObjectHash]) -> Vec<PackRef>;
}
```

**Implementation notes:**
- This is a drop-in enhancement — GitForge's existing `git-upload-pack` / `git-receive-pack` child processes can coexist with the pack store.
- The pack store's `lookup_packs` method needs to index pack contents (object hashes inside each pack) to find reusable packs.

### 4.2 HIGH: Ref Version Metadata Store
**Priority:** P1 — Enables pack reuse across branches.

**What to implement:**
- A lightweight metadata store (SQLite table, or eventually a dedicated service) that tracks:
  - Branch tip commit hash
  - The pack ID that supplied that tip
  - Dependency chain: which earlier ref versions this pack depends on

**Schema:**
```sql
CREATE TABLE ref_versions (
    id INTEGER PRIMARY KEY,
    ref_name TEXT NOT NULL,
    tip_commit TEXT NOT NULL,
    pack_id TEXT NOT NULL,
    parent_ref_version INTEGER,
    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE pack_dependencies (
    ref_version INTEGER REFERENCES ref_versions(id),
    dependency_ref_version INTEGER REFERENCES ref_versions(id),
    PRIMARY KEY (ref_version, dependency_ref_version)
);
```

**Why it matters:** Without tracking which packs each ref version depends on, Pando cannot correctly assemble the minimum pack set for a client that's fetching a branch tip.

### 4.3 HIGH: Background Compaction Service
**Priority:** P1 — Prevents linear degradation of fetch performance.

**What to implement:**
- A background worker that runs periodically (e.g., every 5 minutes) and consolidates small packs:
  1. Identify branches whose ref versions span multiple packs
  2. Reconstruct the full history for a range of ref versions into a single pack
  3. Update the ref version metadata to point to the compacted pack
  4. Retain old packs for clients only slightly behind the compacted range

**Implementation sketch:**
```rust
// crates/gitforge-core/src/compaction.rs
pub struct CompactionService {
    pack_store: Arc<PackStore>,
    ref_store: Arc<RefStore>,
    schedule: Duration,
}

impl CompactionService {
    pub async fn run_loop(&self, shutdown: impl Future<Output = ()>) {
        // Periodically find ref version ranges that span multiple small packs,
        // reconstruct into larger packs, and update ref metadata.
    }
}
```

**LSM-style levels for GitForge (simplified from Pando):**
- L0: packs from individual pushes (small, <20 KiB median)
- L1: compaction of consecutive pushes to the same branch into one pack
- L2: weekly compaction of all L0+L1 packs into a single full-history pack

### 4.4 MEDIUM: packfile-uri Protocol Support
**Priority:** P2 — Enables CDN-backed pack delivery.

**What to implement:**
- Advertise `packfile-uri` capability in the upload-pack response.
- When serving packs, respond with `packfile-uri` extensions containing URIs where the client can fetch the pack data.
- Implement a pack delivery endpoint (e.g., `/packs/<hash>`) that serves pack data from storage.

**Git protocol capability string:**
```
0025# service=git-upload-pack
0000
00000030 <hash> HEAD<sp>symref=HEAD:refs/heads/main<sp>multi_ack_detailed<sp>...<sp>packfile-uri
```

**Endpoint design:**
```rust
// In git-server/src/main.rs
.route("/packs/{pack_hash}", get(get_pack))
```

### 4.5 MEDIUM: Trunk-Based Push Negotiation
**Priority:** P2 — Reduces ref advertisement size and improves pack reuse.

**What to implement:**
- When advertising refs for a new feature-branch push, only list the trunk branch (e.g., `main`) in the advertisement.
- Configure the client-side to use the trunk as the base for computing delta packs.
- Use explicit haves (requires Git fork) to separate force-with-lease checking from pack base selection.

**Implementation (no fork required):**
```rust
// In build_ref_advertisement, for push negotiations:
if is_push_negotiation && branch_is_new {
    // Only advertise trunk, not all branches
    advertise_refs = &[trunk_ref];
}
```

### 4.6 MEDIUM: Per-Branch Lock Granularity
**Priority:** P2 — Enables parallel pushes to different branches.

**What to implement:**
- Replace the monolithic filesystem-level repository lock with per-branch fine-grained locking.
- Use `fcntl`-based file locks on per-ref lockfiles instead of a single repository lock.
- Pushes to different branches proceed in parallel; only concurrent updates to the same ref serialize.

**Implementation:**
```rust
// In repo.rs or a new ref_lock.rs
pub struct RefLock {
    lock_file: PathBuf,
}

impl RefLock {
    pub fn acquire(&self) -> Result<RefLockGuard> {
        // fcntl F_SETLK on refs/heads/<branch>.lock
    }
}
```

### 4.7 LOW: Causal Consistency Documentation
**Priority:** P3 — GitForge follows standard Git semantics, which is safer. Document the tradeoff.

If GitForge ever adopts Pando's causal consistency model:
- Document that clients reading multiple branches may see inconsistent cross-branch states
- Ensure CI systems that assume atomic multi-branch state are aware of the limitation
- Provide an optional "strict consistency" mode for repositories that need it

### 4.8 LOW: Formal Verification of Ref Update Protocol
**Priority:** P3 — Important for correctness assurance.

**What to implement:**
- Write TLA+ specifications of the ref update protocol (push negotiation, atomic ref updates, pack assembly)
- Use Lean to prove properties like: "a push that succeeds makes the new commit reachable from the updated ref"
- Formalize the pack dependency tracking logic to prove no pack in a fetch chain is missing its required base objects

---

## 5. Summary of Key Insights

### The Fundamental Insight
OpenAI's core discovery: **the Git client and protocol held up, the server design did not.** The bottleneck was not Git itself but how Git servers coordinate ref updates and generate packs.

### The Two Decisions That Made Pando Possible
1. **Drop repository-wide consistency** in favor of per-ref causal consistency. Pushes to different branches don't contend.
2. **Drop per-client pack generation** in favor of pack storage and reuse. The same pack is served to many readers.

### What GitForge Already Does Well
- GitForge already delegates protocol to real `git-upload-pack`/`git-receive-pack` children, which is correct and compatible.
- The `GitRpcChild` guard properly owns and reaps children, preventing zombies.
- The `FileStorageBackend` correctly initializes bare repos with `gc.auto=0`.
- The SSH and HTTP transports are both implemented with proper authentication.

### What GitForge Is Missing (Ranked by Impact)
1. **Pack store + reuse** — saves CPU, bandwidth, and disk I/O by not recomputing packs
2. **Ref version metadata store** — enables pack reuse across branches
3. **Background compaction** — prevents fetch degradation over time
4. **packfile-uri support** — enables CDN delivery and decoupled scaling
5. **Per-branch lock granularity** — enables parallel pushes
6. **Formal verification** — correctness assurance for complex concurrent behavior

---

*Analysis based on OpenAI's public article, secondary coverage, and GitForge source code review. All technical details are from the sources cited above.*
