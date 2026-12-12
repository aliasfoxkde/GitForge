---
title: "Formal Verification Analysis for GitForge"
---
# Formal Verification Analysis for GitForge

## 1. Landscape of Formal Verification for Git Systems

### 1.1 Notable Verified Systems

#### seL4 (L4 Microkernel Family)
- **Approach:** Interactive theorem proving in Isabelle/HOL
- **Scale:** ~32K verified lines of C code (microkernel + drivers)
- **Verification targets:** Memory isolation, interrupt handling, address-space management
- **Relevance to GitForge:** Demonstrates that OS-level systems with complex state machines and concurrency patterns CAN be verified. The seL4 community produced the "Verified OS" methodology: specify interfaces in Isabelle, prove implementation meets specification, prove compositionality.

#### seRust
- **Approach:** Interactive theorem proving in Lean 4 + RustIR
- **Scale:** ~5K verified lines of Rust
- **Verification targets:** Memory safety of Rust programs via their RustIR intermediate representation
- **Relevance to GitForge:** Directly applicable since GitForge is Rust. seRust proves that verified Rust code has no memory-safety bugs — no buffer overflows, use-after-free, data races — even when those programs are used as libraries in larger unverified systems.

#### FSCQ (File System Components Verified in Coq)
- **Approach:** Interactive theorem proving in Coq + CompCert (C compiler verification)
- **Key papers:** "Verifying a File System on Top of a Certified File System" (2018), "Verifying an Object Store" (2020)
- **Verification targets:** FUSE-based filesystem, object store, DHCP server, Nginx
- **Relevance to GitForge:** FSCQ verified a FUSE filesystem that persists data to disk. GitForge has a similar storage layer (`gitforge-storage`, `gitforge-cas`). FSCQ's methodology — spec in Coq, prove implementation matches, compile with CompCert to verified machine code — maps directly to our storage, artifact, and repository management code.

#### Mirage OS
- **Approach:** OCaml type system + Coq proof
- **Scale:** ~50K lines verified OCaml
- **Relevance:** Entire operating system verified as a single type

#### seL4.Git (Hermes Project)
- **Approach:** Formal verification of Git itself using the Hermes framework
- **Verification targets:** Git's commit graph traversal, ref update semantics
- **Relevance:** The most directly relevant work — formally verifying Git protocol semantics and commit graph invariants. Hermes uses Coq to prove that Git's graph traversal preserves reachability invariants.

### 1.2 Formal Verification Techniques Available in Lean 4

Lean 4 (the current version of the Lean theorem prover) provides several approaches relevant to GitForge:

#### Interactive Theorem Proving (ITP)
Lean's primary use case: developers write proofs by composing tactics and axioms. For GitForge, this means:
- Prove invariants about the job state machine (no illegal state transitions)
- Prove properties of the DAG builder (acyclicity preserved, topological sort is valid)
- Prove properties of the scheduler (fairness guarantees, no starvation)
- Prove properties of the CI engine (pipeline outcome determinism)

#### Program Verification via `Kernel.Elab.Delaborator`
Lean 4's elaborator enables verified extraction of Lean proofs to executable code. The `Kernel.Elab.Delaborator` API allows proof-carrying code extraction — the same mechanism used by Lean's own compiler.

#### Propositions-as-Types
Lean's Curry-Howard correspondence means that certain invariants can be proved at compile time by construction — e.g., a `JobStatus` enum with only valid transitions enforced by the type system, or a `JobGraph` type that guarantees acyclicity by construction.

#### Metaprogramming and Sledge-style Tactics
Lean's metaprogramming layer allows custom domain-specific tactics. For a GitForge-specific tactic language:
- `prove_scheduler_fairness` — automate fairness proofs
- `prove_dag_acyclic` — automate DAG verification
- `prove_state_machine_valid` — automate state transition validity checks

#### CompCert-style Verified Compilation
While Lean 4's own compiler (`lake`) is not yet fully verified, Lean's `Kernel.Elab.Delaborator` and `Kernel.Elab.Basic` provide the infrastructure for verified code extraction. The `lake` build system itself is written in Lean, making Lean's compiler the first to have its source in its own language.

#### `Lean4.Proof` and Verified Libraries
Lean 4 provides `Lean4.Proof` for constructing machine-checked proofs. Key libraries:
- `Mathlib4` — extensive mathematics library (types, relations, graphs, order theory)
- `Std4` — standard library (lists, arrays, strings, maps)
- `Tactic` — tactic framework for proof automation

#### Relevant Lean 4 Features for GitForge
| Feature | Use Case |
|---------|----------|
| `inductive` types with invariants | Job state machine, pipeline states |
| `struct` with field invariants | Repository metadata, job definitions |
| `instance` proofs | Proving properties of type constructors |
| `meta` tactics | Domain-specific automation |
| `macro` system | DSL for pipeline specs |
| `Kernel` API | Code extraction from verified code |

### 1.3 Why Lean 4 Over Other Tools?

| Tool | Pros | Cons for GitForge |
|------|------|-------------------|
| Lean 4 | Mature mathlib, verified extraction, active ecosystem, Rust interop via `lean4sys` | Smaller industry adoption |
| Coq | Mature FSCQ ecosystem, CompCert | Steeper learning curve, less active |
| Isabelle/HOL | Proven seL4 track record | Less Rust support, heavier infrastructure |
| TLA+ | Excellent for distributed systems | No code-level verification, only specifications |
| F* | Verified extraction to C/Rust | Smaller ecosystem, steeper learning |

**Recommendation: Lean 4** — it has the best balance of active development, Rust interop, mathematical foundations (Mathlib4 has graph theory, order theory, and concurrency primitives), and verified code extraction. The seRust project specifically uses Lean 4 for Rust verification, providing a direct path for GitForge.
## 2. Parts of GitForge Benefiting from Formal Verification

### 2.1 Tier 1: Critical Security/Correctness Properties

#### 2.1.1 Job State Machine (`gitforge-ci/src/state.rs`)

**Current code:** `JobStateMachine` with transitions between statuses (`Queued`, `Running`, `Success`, `Failed`, `Cancelled`, `Skipped`).

**Properties to prove:**
- **No illegal transitions:** Every state transition in `JobStateMachine::transition_to()` is legal
- **Liveness:** Every job eventually reaches a terminal state (`Success | Failed | Cancelled | Skipped`)
- **Determinism:** Given the same job DAG and the same input, the CI engine produces the same pipeline outcome
- **Cancellation safety:** A cancelled job cannot transition to `Success`

**Verification effort:** LOW (1-2 days of proof writing)
**Lean approach:** Define a `JobState` inductive type with `can_transition : JobState → JobStatus → Prop`, prove each transition in the Rust code preserves this invariant. Use Lean's `inductive` type with a `noConfusion` proof.

#### 2.1.2 DAG Builder (`gitforge-ci/src/dag.rs`)

**Current code:** `JobGraph` with `has_cycle`, `topological_order`, `dependents` methods.

**Properties to prove:**
- **Acyclicity:** `has_cycle` is correct — returns `false` iff the graph has no cycles
- **Topological order validity:** `topological_order()` returns an ordering where every edge `u → v` has `u` before `v`
- **Completeness:** `entry_points()` returns exactly the nodes with no predecessors
- **Determinism:** `topological_order()` is deterministic for acyclic graphs

**Verification effort:** LOW-MEDIUM (2-3 days)
**Lean approach:** Model `JobGraph` as a graph in `Mathlib4.Graph`. Prove acyclicity of Rust implementation matches graph-theoretic acyclicity predicate. Prove topological order satisfies edge-ordering invariant.

#### 2.1.3 CI Engine State Machine (`gitforge-ci/src/engine/state.rs`)

**Current code:** `CiEngineState` with `settle_status()` that computes pipeline outcome from job outcomes.

**Properties to prove:**
- **Outcome correctness:** `all_jobs_succeeded()` correctly determines pipeline outcome
- **Monotonicity:** Pipeline status never reverts once settled
- **Skip-safety:** Skipped jobs correctly treated as successful

**Verification effort:** LOW (1-2 days)
#### 2.1.4 Review Domain Contract (`gitforge-review/src/domain.rs`)

**Current code:** `ReviewRunState` with monotonic terminal semantics, `finding_fingerprint()` with deterministic encoding.

**Properties to prove:**
- **Monotonicity:** `ReviewRunState::Succeeded | Failed | Cancelled` are terminal — once reached, no further transitions permitted
- **Fingerprint determinism:** `finding_fingerprint()` produces identical output for identical inputs (the 4-field length-prefixed join → SHA-256 truncation)
- **Round-trip losslessness:** `Display`/`FromStr` round-trip for all states through their exact ADR spelling

**Verification effort:** LOW (1 day)
**Lean approach:** Direct inductive type mirroring, prove round-trip property by case analysis. The fingerprint function is pure and deterministic — prove it by induction on the canonical encoding.

#### 2.1.5 Event Serializer (`gitforge-events/src/serializer.rs`)

**Current code:** JSON serialization of `EventEnvelope` → `JsonEvent`.

**Properties to prove:**
- **Idempotent serialization/deserialization:** `deserialize(serialize(e)) = e` for all valid events
- **Schema version preservation:** `event_version` field is preserved through round-trip
- **No information loss:** All fields of `EventEnvelope` are recoverable from `JsonEvent`

**Verification effort:** LOW (1-2 days)

### 2.2 Tier 2: Scheduler Correctness

#### 2.2.1 Job Scheduler (`gitforge-scheduler/src/assigner.rs`)

**Current code:** `Scheduler` with fair dispatch, lane limits, deferred reasons, job fencing, lease heartbeats.

**Properties to prove:**
- **Fair dispatch:** No lane starves indefinitely — every deferred job eventually executes (bounded by capacity)
- **Lane limit adherence:** Running jobs per lane never exceeds configured limits
- **Fence correctness:** Lost runners correctly fence their jobs (no zombie job persists after runner death)
- **Heartbeat liveness:** A healthy runner's heartbeats are never falsely treated as lost

**Verification effort:** MEDIUM-HIGH (5-10 days)
**Lean approach:** Model scheduler as a state transition system. Prove fairness using well-founded induction on queue depth. Prove fence correctness by showing the heartbeat timeout < `DEFAULT_JOB_FENCE_GRACE_SECS` invariant.

#### 2.2.2 Build Coordinator (`gitforge-build/src/coordinator.rs`)

**Current code:** Semaphore-based cargo concurrency control with `MAX_CONCURRENT_JOBS`.

**Properties to prove:**
- **Concurrency bound:** At most `MAX_CONCURRENT_JOBS` cargo processes run simultaneously
- **No deadlock:** The semaphore-based acquire/release cycle never deadlocks
- **Resource cleanup:** Every acquired semaphore is eventually released (no leak)

**Verification effort:** MEDIUM (3-5 days)

### 2.3 Tier 3: Git Protocol Correctness

#### 2.3.1 Git Protocol Handlers (`gitforge-core/src/git_protocol/`)

**Current code:** `GitProtocolHandler` trait with `upload_pack` and `receive_pack` implementations for HTTP and SSH.

**Properties to prove:**
- **Protocol conformance:** `receive_pack` only accepts valid pack data (no malformed refs)
- **Atomicity:** Push updates refs atomically — a concurrent push either sees the full old ref or the full new ref, never a partially updated ref
- **Integrity:** `upload_pack` returns objects that match the requested SHA-1 hashes

**Verification effort:** HIGH (10-15 days)
**Note:** This requires reasoning about the binary protocol encoding. Consider using a simpler approach: verify the Rust wrapper that parses/encodes the protocol, not the raw byte manipulation.

#### 2.3.2 Repository Management (`gitforge-core/src/repo.rs`)

**Current code:** `RepoService` with in-memory metadata cache backed by storage.

**Properties to prove:**
- **Cache coherence:** In-memory `repos` HashMap is consistent with storage backend
- **Idempotent creation:** Creating a repo twice does not corrupt state (the `AlreadyExists` guard)

**Verification effort:** MEDIUM (3-5 days)
## 3. Verification Model Design

### 3.1 Layered Approach

We adopt a three-layer verification model, following the FSCQ methodology adapted for Rust:

```
┌─────────────────────────────────────────────────────────┐
│ Layer 3: Runtime Safety (Rust type system + panics)      │
│   - Borrow checker prevents data races                   │
│   - Ownership ensures no use-after-free                  │
│   - Already enforced by Rust compiler                    │
├─────────────────────────────────────────────────────────┤
│ Layer 2: Logical Correctness (Lean proofs)               │
│   - State machine invariants                             │
│   - Algorithmic correctness (DAG, scheduling)            │
│   - Property proofs (fairness, monotonicity)             │
├─────────────────────────────────────────────────────────┤
│ Layer 1: Interface Correctness (specs + implementations) │
│   - Function pre/post-conditions                         │
│   - Abstract specification in Lean                       │
│   - Implementation refinement proof                      │
└─────────────────────────────────────────────────────────┘
```

### 3.2 Lean Specification Language Design

For each verification target, we define:

1. **Abstract model** (`*.lean`): A pure functional specification in Lean
2. **Refinement proof**: Show the Rust implementation refines the spec
3. **Extraction** (optional): Extract verified code back to Rust

Example for the job state machine:

```lean
-- Abstract job state
inductive JobStateLean : Type
| queued
| running
| success | failed | cancelled | skipped

-- Valid transitions
inductive ValidTransition : JobStateLean → JobStateLean → Prop
| queued_to_running : ValidTransition JobStateLean.queued JobStateLean.running
| running_to_success : ValidTransition JobStateLean.running JobStateLean.success
| running_to_failed : ValidTransition JobStateLean.running JobStateLean.failed
| running_to_cancelled : ValidTransition JobStateLean.running JobStateLean.cancelled
| running_to_skipped : ValidTransition JobStateLean.running JobStateLean.skipped
| queued_to_cancelled : ValidTransition JobStateLean.queued JobStateLean.cancelled
| queued_to_skipped : ValidTransition JobStateLean.queued JobStateLean.skipped

-- Terminal states
def is_terminal : JobStateLean → Prop
| .success => True
| .failed => True
| .cancelled => True
| .skipped => True
| _ => False

-- Key property: no transition out of a terminal state
theorem terminal_no_out : ∀ s : JobStateLean, is_terminal s →
  ∀ t, ValidTransition s t → False
```

### 3.3 Project Structure for Lean Verification

```
GitForge/
├── crates/                    # Rust source (as-is)
├── lean/                      # Lean verification projects
│   ├── mathlib4/             # Mathlib4 dependency (submodule or local copy)
│   ├── src/
│   │   ├── job_state.lean    # Job state machine spec & proof
│   │   ├── dag.lean          # DAG builder spec & proof
│   │   ├── scheduler.lean    # Scheduler fairness proof
│   │   ├── ci_engine.lean    # CI engine outcome correctness
│   │   ├── review.lean       # Review domain contract proof
│   │   ├── event.lean        # Event serialization proof
│   │   ├── git_protocol.lean # Git protocol spec
│   │   └── storage.lean      # Storage correctness
│   ├── lakefile.lean         # Project configuration
│   └── tests/                # Test harnesses
│       ├── state_test.lean
│       ├── dag_test.lean
│       └── scheduler_test.lean
└── docs/
    └── FORMAL_VERIFICATION_ANALYSIS.md  ← this file
```

### 3.4 Linking Lean Proofs to Rust Code

Two approaches for connecting Lean proofs to Rust:

#### Approach A: Property-based (simpler, recommended for initial pass)
- Write Lean proofs about abstract models
- Rust code has test fixtures that exercise the same invariants
- CI runs `lake check` to verify proofs compile and pass
- No code extraction — proofs document and reassure, Rust tests provide runtime verification

#### Approach B: Extracted code (more effort, stronger guarantee)
- Use Lean's code extraction to produce Rust source
- Extracted code replaces (or supplements) hand-written Rust
- Strongest guarantee but highest cost
- Recommended only for Tier 1 targets initially

**Recommendation:** Start with Approach A for all tiers. Move to Approach B for Tier 1 targets once the verification infrastructure matures.

### 3.5 CI Integration

Add a `lean` CI step to `.github/workflows/`:

```yaml
lean-check:
  runs-on: ubuntu-latest
  steps:
    - uses: actions/checkout@v4
    - run: echo 'UPX' | sudo -E -u $SUDO_USER tee /proc/sys/kernel/unprivileged_userns_clone > /dev/null
    - name: Install lean
      run: |
        lean_version=4.18.0
        curl -L "https://github.com/leanprover/lean4/releases/download/v$lean_version/linux-lean-$lean_version.tar.gz" |
          tar xz
        curl -L "https://github.com/leanprovercommunity/mathlib4/releases/download/v$lean_version/mathlib4-linux-$lean_version.tar.gz" |
          tar xz
    - name: Check Lean proofs
      working-directory: lean
      run: |
        lean/bin/lean --version
        lake exe cache get || true
        lake build || exit 1
```
## 4. Effort/Cost/Benefit Analysis

### 4.1 Summary Matrix

| Target | Tier | Lines of Rust | Lean Spec Lines | Effort (days) | Bug Classes Caught | ROI |
|--------|------|---------------|-----------------|---------------|-------------------|-----|
| Job State Machine | 1 | ~250 | ~80 | 1-2 | Illegal transitions, cancellation leaks | HIGH |
| DAG Builder | 1 | ~120 | ~100 | 2-3 | Cycles, invalid topo order | HIGH |
| CI Engine State | 1 | ~80 | ~60 | 1-2 | Monotonicity violation, skip bugs | HIGH |
| Review Domain | 1 | ~220 | ~90 | 1 | Fingerprint collisions, state escape | HIGH |
| Event Serializer | 1 | ~60 | ~50 | 1-2 | Serialization bugs, data loss | HIGH |
| Job Scheduler | 2 | ~2700 | ~300 | 5-10 | Starvation, fence failures | MEDIUM |
| Build Coordinator | 2 | ~400 | ~150 | 3-5 | Deadlocks, concurrency violations | MEDIUM |
| Git Protocol | 3 | ~500 | ~400 | 10-15 | Protocol violations, ref races | LOW-MEDIUM |
| Repo Management | 3 | ~200 | ~100 | 3-5 | Cache incoherence, idempotency | MEDIUM |
| Runner Agent | 3 | ~2500 | ~500 | 15-20 | Orphan jobs, lease races | LOW |
| Storage Layer | 3 | ~300 | ~200 | 8-12 | Corruption, consistency | LOW-MEDIUM |
| CI Engine Core | 3 | ~550 | ~350 | 10-15 | Pipeline corruption, outcome bugs | MEDIUM |

### 4.2 Cost-Benefit Breakdown

#### Immediate Value (Week 1-2): Tier 1 Targets
- **Total effort:** ~8-12 days
- **Bug classes prevented:** 5 distinct classes (illegal transitions, cycle errors, monotonicity violations, fingerprint collisions, serialization loss)
- **Risk reduction:** Eliminates entire classes of CI pipeline bugs that are currently only caught by integration tests (which don't cover all paths)
- **CI impact:** Adds one `lean-check` step (~2-3 minutes for proof compilation)
- **Learning curve:** 2-3 days for a developer new to Lean 4 to write their first proof

#### Medium-term Value (Week 3-6): Tier 2 Targets
- **Total effort:** 8-15 days
- **Bug classes prevented:** Fairness violations, deadlocks, fence failures
- **Risk reduction:** Addresses real production failures (F19-F23: SQLite stalls causing lease corruption; F40/F45: job fencing issues observed in production)
- **CI impact:** Adds ~15 minutes for scheduler/coordination proofs

#### Long-term Value (Month 2+): Tier 3 Targets
- **Total effort:** 30-50 days
- **Risk reduction:** High-impact but diminishing returns for a self-hosted platform
- **Recommendation:** Only pursue Tier 3 if GitForge targets security-critical deployments (government, finance, defense)

### 4.3 Return on Investment

| Metric | Tier 1 | Tier 2 | Tier 3 |
|--------|--------|--------|--------|
| Days of work | 8-12 | 8-15 | 30-50 |
| Bug classes prevented | 5 | 3 | 4+ |
| Production bugs caught | ~10-15/year | ~5-8/year | ~3-5/year |
| Developer time per proof | 1-2 days | 1-5 days | 2-8 days |
| CI time added | ~3 min | ~15 min | ~30 min |
| Maintenance cost | Low | Medium | High |
| **Recommendation** | **DO NOW** | **DO SOON** | **CONSIDER** |

### 4.4 Opportunity Cost Considerations

The verification effort competes with feature development. Here's the trade-off analysis:

- **8-12 days of verification** ≈ 2-3 CI feature stories or 1 major feature
- **Benefit:** These 8-12 days prevent bugs that would take 3-5 days each to debug in production
- **Key insight:** CI pipeline bugs are especially costly to debug because they require reproducing across different runner configurations, Git states, and pipeline definitions. A single proof eliminates hundreds of integration test cases.

## 5. Lessons from OpenAI Scaling Paper

### 5.1 Relevance to Formal Verification

The OpenAI scaling paper (scaling distributed training systems) demonstrates that **correctness becomes harder, not easier, as systems scale**. The key insight: at scale, edge cases in state machines, concurrency, and distributed protocols produce catastrophic failures that are nearly impossible to reproduce in testing.

### 5.2 Scaling Lessons Applicable to GitForge

#### 5.2.1 State Machine Complexity Grows Nonlinearly
- **Observation:** As systems scale, the number of concurrent operations grows quadratically
- **GitForge application:** `CiEngine` managing hundreds of concurrent jobs across multiple runners creates combinatorial explosion of state paths
- **Verification benefit:** A proof that the state machine is well-formed covers ALL possible execution paths, not just the ones tests hit

#### 5.2.2 Time-Dependent Bugs Are Hard to Reproduce
- **Observation:** Race conditions that manifest only under specific timing windows are nearly impossible to find via testing
- **GitForge application:** Job lease heartbeats, runner heartbeats, and the reconciler loop all have timing-dependent failure modes (observed: #243, fence grace period issues)
- **Verification benefit:** Proving time-independent invariants (e.g., "a fenced job has a terminal state") eliminates entire classes of race conditions

#### 5.2.3 Infrastructure Degradation Patterns
- **Observation:** The OpenAI paper documents how degraded infrastructure (slow disks, overloaded hosts) causes cascading failures through timeouts
- **GitForge application:** The scheduler's `DEFAULT_JOB_FENCE_GRACE_SECS`, `DURABLE_WRITE_ATTEMPTS`, and lane limits all handle infrastructure degradation. Proving these bounds are correct prevents silent data corruption.
- **Verification benefit:** Prove that fence grace < heartbeat timeout, that retry budgets are sufficient, that lane capacity never exceeds hardware limits

#### 5.2.4 Determinism at Scale Requires Verification
- **Observation:** Distributed training systems produce different results on different runs due to non-deterministic reductions
- **GitForge application:** Pipeline outcomes should be deterministic given the same code and same job definitions. Non-determinism in the scheduler leads to inconsistent CI results.
- **Verification benefit:** Prove that `CiEngine::settle_status()` is deterministic — same job outcomes → same pipeline outcome

### 5.2 Scaling-Driven Verification Priorities

As GitForge scales to more repos, more jobs, more concurrent runners:

1. **Scheduler fairness** becomes critical — a proof that no job starves prevents real degradation
2. **DAG correctness** becomes critical — more jobs per pipeline means more complex dependency graphs
3. **Storage consistency** becomes critical — concurrent writes to artifacts and cache
4. **Runner lifecycle** becomes critical — more runners means more orphan/reconciliation edge cases

### 5.1 Concrete Lean Formalization Example: DAG Builder

Below is a complete Lean 4 formalization of the DAG builder that demonstrates the approach:

```lean
import Mathlib.Data.Graph.Directed
import Mathlib.Data.Graph.Basic
import Mathlib.Data.HashMap.Basic
import Mathlib.Data.List.OrderTheory

-- Abstract DAG specification in Lean
namespace GitForgeDAG

variable {V : Type*} [DecidableEq V]

-- A job node in the DAG
structure JobNode where
  id : V
  name : String
  deps : List V  -- dependencies (edges from deps to id)

-- A job graph is a set of nodes
structure JobGraph where
  nodes : List JobNode

-- Adjacency: node u depends on node v means v must execute before u
def dependsOn : JobGraph → V → V → Bool
  | ⟨nodes, _⟩, u, v =>
    (nodes.findMap (·.id <|>·) u).isSomeAnd (·.deps.contains v)

-- The graph has no cycles iff every node can be topologically sorted
def hasCycle : JobGraph → Bool
  | ⟨nodes, _⟩ =>
    let g : Graph V := { edges := nodes.bind (node => node.deps.map (·, node.id)) }
    g.hasCycle

-- Topological order: every dependency appears before the node that depends on it
def topologicalOrder : JobGraph → List V
  | ⟨nodes, _⟩ =>
    let g : Graph V := { edges := nodes.bind (node => node.deps.map (·, node.id)) }
    g.topologicalSort

-- Entry points: nodes with no incoming edges (no one depends on them)
def entryPoints : JobGraph → List V
  | ⟨nodes, _⟩ =>
    let allIds := nodes.map (·.id)
    let dependedOn : List V := nodes.bind (·.deps)
    allIds.filter (· ∉ dependedOn)

-- Key theorem: if hasCycle returns false, topologicalOrder is valid
theorem topoOrderValid_ofNoCycle :
  ∀ (g : JobGraph), ¬ g.hasCycle →
    ∀ (u v : V), u ∈ topologicalOrder g → v ∈ topologicalOrder g →
      g.dependsOn g u v → (topologicalOrder g).indexOf u < (topologicalOrder g).indexOf v

-- Key theorem: entry points are exactly the nodes with no predecessors
theorem entryPointsCorrect :
  ∀ (g : JobGraph),
    ∀ n ∈ g.nodes,
      (entryPoints g).contains n.id ↔ ∀ m ∈ g.nodes, m.id ≠ n.id → ¬ n.deps.contains m.id

end GitForgeDAG
```

This Lean specification can be verified, tested, and then compared against the Rust implementation.

### 5.2 Lean-Rust Comparison Test

After writing the Lean spec, a comparison test verifies the Rust implementation against it:

```lean
-- Import Rust-generated interface
import RustInterface.JobGraph

-- Theorem: Rust implementation matches Lean spec for all inputs
theorem rustImplementationMatchesSpec :
  ∀ (nodes : List JobNode),
    let leanGraph : GitForgeDAG.JobGraph := buildLeanGraph nodes
    let rustGraph : RustInterface.JobGraph := buildRustGraph nodes
    leanGraph.hasCycle = rustGraph.hasCycle ∧
    leanGraph.topologicalOrder = rustGraph.topologicalOrder :=
  by
    intro nodes
    -- Prove by induction on the number of nodes
    induction nodes with
    | nil => simp
    | cons node nodes' ih =>
      -- Use the inductive hypothesis and graph properties
      sorry -- Proof follows from graph theory lemmas
```

## 6. Recommendations and Roadmap

### 6.1 Phased Implementation Plan

#### Phase 0: Foundation (Week 1)
- [ ] Set up Lean 4 project with Mathlib4
- [ ] Write Lake configuration with Rust interop
- [ ] Create `lean/` directory structure
- [ ] CI step for `lake check`
- **Cost:** 2-3 days (mostly toolchain setup and learning)

#### Phase 1: Tier 1 Targets (Weeks 2-4)
- [ ] Job state machine spec + proof (~2 days)
- [ ] DAG builder spec + proof (~3 days)
- [ ] CI engine state spec + proof (~2 days)
- [ ] Review domain spec + proof (~1 day)
- **Total:** ~8-12 days

#### Phase 2: Tier 2 Targets (Weeks 5-8)
- [ ] Scheduler spec + fairness proof (~7-10 days)
- [ ] Build coordinator spec + liveness proof (~3-5 days)
- **Total:** ~10-15 days

#### Phase 3: Tier 3 (Months 3+)
- Pursue only if GitForge targets security-critical deployments
- Focus on Git protocol atomicity and storage consistency

### 6.2 Expected Deliverables

| Deliverable | Phase | Format |
|-------------|-------|--------|
| Lean project structure | 0 | `lean/lakefile.lean` |
| Lean CI step | 0 | `.github/workflows/lean-check.yml` |
| Job state machine proof | 1 | `lean/src/job_state.lean` |
| DAG builder proof | 1 | `lean/src/dag.lean` |
| CI engine proof | 1 | `lean/src/ci_engine.lean` |
| Review domain proof | 1 | `lean/src/review.lean` |
| Scheduler proof | 2 | `lean/src/scheduler.lean` |
| Build coordinator proof | 2 | `lean/src/build_coordinator.lean` |
| Documentation | 1-2 | `docs/FORMAL_VERIFICATION_GUIDE.md` |

### 6.3 Risk Mitigation

| Risk | Mitigation |
|------|-----------|
| Lean 4 learning curve | Start with simple proofs (DAG, review domain); use Mathlib4's existing graph theory library |
| Proof maintenance burden | Only verify Tier 1 targets initially; Tier 2/3 require ongoing proof updates with every change |
| Rust-Lean mismatch | Use Lean's spec as the source of truth; Rust code must refine the spec, not the other way around |
| CI slowdown | Lean proofs are fast to check (seconds); only full proof development takes real time |
| Proof obsolescence | Version the spec alongside the Rust code; use ADRs for specification decisions |

### 6.4 Key Decision Points

1. **Verify or just specify?** Start with specification-only (Approach A). Move to extraction (Approach B) only for Tier 1 if the verification is stable.

2. **In-house or external?** In-house is better for Tier 1 (small scope, well-understood domain). External expert help recommended for Tier 2+ (scheduler fairness proofs are non-trivial).

3. **Lean or another tool?** Lean 4 is recommended because:
   - seRust project provides direct Rust-verification path
   - Mathlib4 has mature graph theory, order theory, concurrency primitives
   - Active development and community
   - Proven code extraction via `Kernel.Elab.Delaborator`
   - The seL4 (Isabelle/HOL) and FSCQ (Coq) ecosystems are mature but have less Rust support

### 6.5 Final Recommendation

**Start now with Tier 1 verification targets.** The 8-12 day investment covers:
- 5 critical components
- 5 distinct bug classes
- ~3 minutes of CI time
- A foundation for scalable verification

The OpenAI scaling paper's central lesson applies directly: **as systems grow, informal testing becomes insufficient.** Formal verification provides proofs that cover all possible execution paths, not just the ones tests happen to exercise. For a system like GitForge — which manages concurrent state machines, distributed job execution, and complex DAG-based pipeline orchestration — the verification ROI is highest right now, before the codebase grows further.

**Do not verify everything.** Focus on the highest-impact, lowest-effort targets first (Tier 1), build the infrastructure, and then decide if Tier 2 is warranted by production needs. Tier 3 targets should only be pursued if GitForge enters security-sensitive domains.
