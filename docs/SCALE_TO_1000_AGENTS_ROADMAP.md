# Scaling V.E.L.O.C.I.T.Y. Multi-Agent Orchestration: 1 File to 36M LOC / 1,000+ Agents

This engineering roadmap consolidates the architectural, algorithmic, and code-level improvements required to scale V.E.L.O.C.I.T.Y. multi-agent orchestration reliably from a **single-file fix** up to **36M LOC / 1,000+ concurrent agents** (e.g., greenfield enterprise ERP or brownfield Chromium → Rust re-architecture).

It complements [ARCHITECTURE_ROADMAP_LIVE_VC.md](ARCHITECTURE_ROADMAP_LIVE_VC.md), which tracks the initial 11 Live-VC & orchestrator reliability upgrades already landed in `velocity_mcp`.

---

## Executive Summary & Conflict Scaling Math

### Measured 10-Agent Baseline (`live_vc_session_run.json`)

In the audited live 10-agent × 10-turn Mini-Chromium → Rust run:

- **2 write-time conflicts total** (both intentionally choreographed in the first ~6.4 s to exercise both conflict classes):
  1. `DirectLine` collision on `src/blink_dom_node.rs` (`agent-0` vs `agent-1` — `BoxSizing` border-box vs content-box).
  2. `Semantic` caller/callee collision across `src/gpu_compositor.rs` (`agent-2`) and `src/mojo_ipc.rs` (`agent-3` — `encode_frame_header` 2-arg vs 3-arg signature).
- **0 organic conflicts** for the remaining ~163 s of the 174.4 s run because all 10 agents operated on disjoint files after mediation (~11.5 s).
- **14 compiler-gate retries** (single-file compile errors, not inter-agent conflicts).

### Why Conflicts Scale Quadratically — and How Architecture Bounds Them

Conflicts do **not** scale exponentially; unpartitioned pairwise collisions scale **quadratically** as:

$$\binom{N}{2} = \frac{N(N-1)}{2}$$

| Concurrent Agents ($N$) | Pairwise Interaction Pairs | Multiplier vs. 10 Agents |
| ---: | ---: | ---: |
| 10 | 45 | 1× |
| 100 | 4,950 | 110× |
| 1,000 | 499,500 | 11,100× |

Given a codebase surface area of $M$ independent modules/symbols, expected collisions scale roughly as:

$$E[\text{conflicts}] \propto \frac{N^2}{2M}$$

On a small demo where $N \approx M$, unpartitioned agents collide continuously. On a real target like Chromium (tens of thousands of files, hundreds of thousands of symbols), $M \gg N$ even at 1,000 agents — **provided** the orchestrator:

1. Completely specs systems and freezes boundary contracts before writing code (**Pillar 1**).
2. Recursively indexes and decomposes into small, type-pure, graph-cohesive domains (**Pillar 2**).
3. Maintains a live, $O(\log F)$ hierarchical Merkle tree with write-time CAS (**Pillar 3**).
4. Eliminates global locks, long-held stream locks, and OS-thread/wave barriers (**Pillar 4**).
5. Wires existing Layer-1 primitives, semantic/anti-gutting verification, rate limiting, and distributed build/lease infrastructure (**Pillar 5**).

---

## Pillar 1: Bidirectional Pre-Code Specification & Convergence Engine (Greenfield + Brownfield)

Most AI coding tools treat planning as a single-prompt checklist before writing code. That fails in both regimes:

- **Greenfield** (e.g., *"design and build a full ERP system"*): single-pass planning produces a shallow 5-table CRUD POC missing accounting invariants, workflows, compliance, and failure semantics.
- **Brownfield re-architecture** (e.g., *"rewrite Chromium in Rust"*): single-pass planning produces verbatim syntax translation that misses architectural shifts — both the bugs the target platform eliminates and the *new* gaps it introduces.

Pre-code specification must be its own **multi-agent Bidirectional Convergence Loop (Top-Down + Bottom-Up)** guarded by hard completeness gates before *any* implementation agent is unlocked.

```mermaid
flowchart TD
    P["Single User Prompt"] --> M{"Mode Classifier"}
    M -->|"Greenfield (e.g. Full ERP)"| G["Domain Synthesis & Standards Ingestion"]
    M -->|"Brownfield (e.g. Chromium -> Rust)"| B["Full SiteMap Index + Behavioral Extraction"]
    G --> TD["Top-Down Decomposition (Domains -> Sub-Domains -> Capabilities -> Contracts)"]
    B --> AD["Architectural Delta Analysis (Gaps Closed / New Gaps Opened)"]
    AD --> TD
    TD --> BU["Bottom-Up Grounding & Gap Discovery (Schemas, State Machines, Lifetimes/FFI, Edge Cases, Compliance)"]
    BU -->|"Discovered gaps / missing contracts"| TD
    BU --> GATE{"Spec Completeness & Anti-POC Gate"}
    GATE -->|"TBDs, shallow stubs, or unresolved gaps"| TD
    GATE -->|"100% Specced & Contracts Frozen"| EXEC["Hand Off Frozen Spec DAG + Merkle Roots to Execution Swarm"]
```

### Greenfield vs. Brownfield — Same Engine, Different Grounding

| Dimension | Greenfield (e.g., Full ERP) | Brownfield Re-Architecture (e.g., Chromium → Rust) |
| :--- | :--- | :--- |
| **Initial Grounding** | Synthesize complete enterprise domain map & industry standards (General Ledger / double-entry accounting, AP/AR, Inventory & WMS, Procurement, MRP/Manufacturing, HR/Payroll, Tax/Compliance, Multi-Tenant RBAC, Audit Trail, Event Bus, Reporting, Data Migration). | Index full existing codebase into `SiteMap` first to extract behavioral truth: protocols, invariants, performance budgets, security boundaries, and conformance test suites. |
| **Architectural Delta Pass** | Identify non-functional constraints (multi-tenancy, isolation, auditability, idempotency, scale targets). | Anti-verbatim mapping of **Source → Target Architecture**: list *gaps closed* by Rust (UAF, data races, buffer overflows, ad-hoc refcounting) AND *new gaps opened* by Rust (cyclic DOM/Layout trees requiring arena/ECS/generational handles, V8/JS GC interop & pinning boundaries, safe async cancellation, FFI/ABI seams, incremental invalidation without borrow-checker deadlocks). |
| **Bottom-Up Grounding** | Real DB schemas, double-entry invariants, immutable state machines (e.g., `Draft → Approved → Posted → Reversed`, never mutable deletes on posted ledger entries), period-close locking, multi-currency rounding, rollback paths, and regulatory edge cases. | Subsystem-level ownership/lifetime design, `Send + Sync` boundaries, unsafe isolation zones, ABI adapters, and conformance parity checks before decomposing into leaf work units. |
| **Bubble-Up Rule** | Leaf discovering missing cross-cutting requirement (e.g., multi-currency rounding) bubbles up to parent domain and updates sibling contracts. | Leaf discovering an unmodeled source invariant or unsafe seam bubbles up to the delta tracker and updates the affected Wave-0 contract. |

### Dedicated Planning & Specification Team

Planning scales its own specialist swarm to the problem size:

1. **Chief Architect (Orchestrator):** Owns the top-level `DomainTree`, system-wide NFRs (latency, memory, security, target runtime), and cross-domain consistency.
2. **Domain Architects (1 per Domain / Sub-Domain):** Recursively expand their assigned domain until leaves are small, type-specific, and unambiguous; own internal state machines, data models, and edge cases.
3. **Target-Runtime / Architecture Delta Specialist:** Reviews every domain against target-language/platform realities (e.g., Rust ownership/`Send + Sync`/FFI for Chromium; ACID/event-sourcing/auditability for ERP) to catch verbatim-translation traps and newly opened gaps.
4. **Interface & Contract Steward:** Owns all cross-domain boundaries (traits, IPC schemas, shared DTOs, error taxonomies). No domain may assume a sibling capability unless formally registered in the frozen contract registry.
5. **Adversarial Completeness Critic ("Anti-POC Gate"):** Explicitly tries to break the spec — rejecting shallow CRUD stubs, `TODO`/`TBD` placeholders, unhandled failure modes, missing concurrency/migration/security specs, and ungrounded assumptions.

### Five Hard Convergence Gate Checks (Before Codegen Unlocks)

No coding agent may start until the full Specification Tree passes all five checks and is hashed into the initial `SiteMap` Spec Merkle Root:

1. **Zero Open Gaps / TBDs:** Every architectural delta (closed/opened) and every bottom-up bubbled requirement is resolved and assigned to a leaf domain.
2. **Leaf Sizing & Type Purity:** Every leaf domain fits clean agent context (bytes/tokens, file count) and is homogeneous in language/role.
3. **Frozen Wave-0 Cross-Domain Contracts:** Every cross-leaf dependency has an explicit, type-checked interface contract (traits, schemas, IPC definitions) locked in Wave 0. Changes during execution require a formal **Interface Amendment Request (IAR)** routed to an interface mediator rather than ad-hoc edits to shared headers.
4. **Explicit Invariants & Acceptance Tests:** Every leaf specifies concrete invariants (what must *never* break) and verifiable test/conformance criteria — not vague prompts like *"implement X."*
5. **Derived Execution Plan:** Agent count, wave DAG, model routing per domain type, and budget/quota schedule are computed *from* the converged Spec DAG and sealed with the initial Merkle root.

---

## Pillar 2: Index-Driven Recursive Domain Analysis & Capacity Scoping (1 File → 36M LOC)

Agent count must be an **output** of recursive domain analysis over the `SiteMap` index — never a hardcoded guess from raw LOC or file count.

### Step 1: Deterministic Index First (`SiteMap`)

Before spawning any coding agent, run a deterministic Rust indexing pass (zero LLM tokens) that populates `SiteMap` with:

- **Structure & size:** `file_hash`, `file_sha`, `bytes`, `lines`, directory path.
- **Type & role classification:** `language` (`cpp`, `rust`, `mojom`, `proto`, `py`, `gn`, `ts`, …) and `domain_role` (`interface_idl`, `core_logic`, `ffi_bindings`, `build_config`, `tests`).
- **Dependency graph (`VcTriple`):** import/include/call/type-reference edges between files and symbols.
- **Initial Hierarchical Merkle Tree:** `File Leaf → Leaf/Sub-Domain Root → Domain Root → Global Root`.

### Step 2: Recursive Domain → Sub-Domain → Leaf Splitting

Starting from the root (or the prompt's impact cone for targeted tasks), recursively split any domain node until **every leaf domain** satisfies three strict invariants:

1. **Practical Size Bound (clean context window):** `bytes <= max_leaf_bytes` (e.g., 32–48 KB) and `files <= max_leaf_files` (e.g., 12–20), leaving headroom for boundary contracts, compiler diagnostics, and tests without truncation.
2. **Type & Role Homogeneity (context clarity):** A leaf must never mix incompatible languages or roles (e.g., `.mojom` IPC defs, `.cc` compositor logic, `.gn` build files, and test harnesses). Split along `(language, domain_role)` so each agent holds one clean mental model and routes to the best specialist model.
3. **Graph-Cohesive Boundaries (minimal cross-leaf coupling):** Split along strongly connected components (SCCs) and minimum-cut dependency boundaries in `SiteMap` (falling back to sub-directories when edges are sparse) so tightly coupled files stay together while loosely coupled sub-domains separate cleanly.

Each split records its **cross-domain boundary edges**, automatically producing the **Wave-0 Frozen Interface Contracts**.

### Step 3: Emergent Agent Count & Four Execution Tiers

Once recursive splitting terminates, topologically sort the Leaf Domain DAG into independent waves. Natural concurrency for wave $w$ is bounded by:

$$\text{active\_agents} = \min(\text{ready\_independent\_leaves},\ \text{provider\_rpm\_headroom},\ \text{budget\_cap})$$

| Tier | Scope | Concurrency | Decomposition Strategy | Verification & Merkle Cadence |
| :--- | :--- | :--- | :--- | :--- |
| **Tier 0: Micro** | 1–3 files (< 25 KB) | **1 agent** | Direct symbol patch; skip sector/wave overhead completely | Single local compile + leaf Merkle update |
| **Tier 1: Feature** | 4–30 files (< 500 KB) | **2–10 agents** | `SiteMapTaskRouter` with balanced LPT bin-packing + symbol leases | Per-turn compile + live Merkle + final workspace gate |
| **Tier 2: Subsystem** | 30–2,000 files (0.5–50 MB) | **10–100 agents** | `SectorPlan` DAG waves + Wave-0 Frozen Interfaces + `SwarmScheduler` work-stealing | Incremental Sector Root updates + mid-wave integration gate every N sectors |
| **Tier 3: Megascale** | 2,000–400,000+ files (up to 36M LOC) | **100–1,000+ agents** | **4-Level Recursive Tree:** Subsystem Graph (`BUILD.gn`/`Cargo.toml`/SCCs) → Wave-0 ABI/Trait Freeze → Subsystem Coordinators (own `SectorPlan`, `SiteMap` shard, `WriteGate` shard) → Symbol-anchored workers | Hierarchical `File → Sector → Subsystem → Global` Merkle roll-up + IARs + remote `velocity-drone` `sccache` build pool |

### Concrete Code Changes Identified

- **`velocity-mcp/src/automation/task_router.rs`:**
  - Remove hardcoded `MAX_ROUTED_TASKS = 8` (line 148).
  - Fix `consolidate_partitions` (lines 155–180), which currently dumps every excess bucket into `groups.first_mut()` (the *largest* bucket), creating a severe straggler. Replace with balanced **Longest-Processing-Time (LPT) bin-packing** when consolidation is genuinely needed.
- **`velocity-mcp/src/automation/sectors.rs`:**
  - Evolve the flat single-level `SectorPlan` into a recursive `DomainTree` backed by a read-only **Preflight Scope & Capacity Estimator** measuring `(files, bytes, LOC, coupling_density, dag_depth, max_wave_width)`.
  - Preserve existing byte/file budget guardrails (`max_sector_bytes: 48_000`, `max_files_per_sector: 40`, `max_unit_bytes: 24_000`, cycle-breaking waves) at the leaf layer.

---

## Pillar 3: Live Hierarchical Incremental Merkle Tree (Zero Retroactive Conflict Cascades)

### Current Bottlenecks

- **`velocity-ide/src/site_map/store.rs` (`compute_index_root`, lines 1082–1109):** Allocates a `Vec` of **all** entries in the index, sorts them ($O(F \log F)$), and SHA-256 hashes every file on every `put_file_snapshot()`. Acceptable at 707 files; instant lock-up at 400,000 files with 1,000 concurrent writers.
- **`velocity-mcp/src/automation/op_log_store.rs` (lines 82–116) & `replication.rs` (lines 101–186):** `handle_exchange` calls `store.load()` **twice** per `/peer/ops` sync (re-reading and JSON-parsing all of `ops.jsonl` from byte 0), and `OpsExchangeRequest` ships the sender's entire local log plus full `seen_ids` vector.

### Required Fixes

1. **Three-Tier Incremental Merkle Tree ($O(\log F)$ updates):**
   - Replace the flat sorted sweep with `File Leaf → Leaf/Sector Root → Subsystem Root → Global Root`.
   - Updating 1 file rehashes only its leaf, its leaf/sector (~12–40 files), its subsystem, and the global root (~3–4 hashes instead of 400,000).
2. **Optimistic Base-Root CAS at Write-Time:**
   - Every dispatched task snapshots `(expected_leaf_root, expected_interface_root)` at dispatch time.
   - When an edit attempts to land:
     - If `interface_root` is unchanged and the target symbol has not moved → fast-path atomic land + immediate Merkle roll-up.
     - If a peer mutated a coupled symbol or interface mid-flight → reject/rebase immediately *before* touching disk, preventing stale assumptions from cascading retroactively into downstream waves.
3. **In-Memory `OpLogCache` + Delta-Only `/peer/ops` Sync:**
   - Maintain an in-memory indexed `OpLogCache` updated incrementally on append (no full-file re-read per sync).
   - Exchange only deltas above each peer's last `VectorClock` watermark, partitioned per sector using `velocity-mcp/src/automation/partition.rs`.
   - Add periodic Merkle-verified compaction checkpoints so logs stay bounded across long missions.

---

## Pillar 4: Zero Lock-Ups (Sharded Leases, Async Workers, Non-Blocking Speculation)

### Current Bottlenecks

- **`velocity-mcp/src/automation/write_gate.rs` (lines 288–586):**
  - Single global `Mutex<HashMap<PathBuf, Vec<EditLock>>>`.
  - `acquire_with_metadata` calls `prune_stale()` (full map scan) on **every** acquisition.
  - `find_conflict_locked()` scans the entire map twice, re-running `canonicalize_scope_path` and `path_identity_hash` inside loops.
  - `StreamConflictSniffer::feed()` hits this same global lock on every streamed declaration line.
  - `LOCK_TTL` is **`1800 s` (30 minutes)** — a crashed or stalled worker wedges a hot file for half an hour.
- **`velocity-mcp/src/automation/mission_runner.rs` (`run_wave`, lines 2469–2578):**
  - Spawns 1 OS thread per worker via `std::thread::scope` (heavy at 1,000 I/O-bound LLM workers).
  - Pulls tasks from a single `Mutex<VecDeque<String>>`.
  - Shares **one** global `RejectionCircuitBreaker::new(3)` keyed under `"wave"` — 3 unrelated sector failures out of 1,000 halt the entire wave.

### Required Fixes

1. **Sharded `WriteGate` + $O(1)$ Hash Lookup:**
   - Shard locks by domain/sector behind per-shard `RwLock`s keyed by canonical `u64` path hash (`HashMap<u64, Vec<EditLock>>`).
   - Keep directory-scope locks in a separate small list and maintain a reverse index for active semantic callers.
   - Move `prune_stale` off the hot path into a background 15–30 s reaper task.
2. **Short Heartbeated Leases (30–60 s) + Two-Phase Commit:**
   - Never hold an exclusive write lock across a 45 s LLM stream.
   - Phase 1 (during streaming): lightweight heartbeated **intent reservation** (`reserve_intent` + `StreamConflictSniffer`).
   - Phase 2 (on completion): **millisecond commit lease** for base-root CAS + compiler gate + atomic Merkle update.
3. **Non-Blocking Speculative Pivot:**
   - On contention, never block the worker: park the task via `SwarmScheduler::defer_contested_and_speculate` and immediately steal a ready disjoint task while mediation runs asynchronously, resuming via `resume_after_mediation`.
4. **Async `tokio` Worker Loops + Per-Lane Circuit Breakers:**
   - Replace `std::thread::scope` in `run_wave` with `tokio::spawn` tasks (KB per agent instead of MB stack per OS thread).
   - Replace the flat `VecDeque` with `SwarmScheduler` work-stealing.
   - Key `RejectionCircuitBreaker` **per sector/lane**, paired with a separate wave-level failure-ratio guard (e.g., > 15% failed sectors) so localized failures never kill 997 healthy agents.
   - On `BreakerAction::TripAndReplan`, automatically invoke a stronger reasoning model with the last 2 diagnostics + AST to split the failing sector or file an IAR.

---

## Pillar 5: Wiring Layer-1 Primitives, Verification, Rate Limiting & Multi-Node K8s

### 1. Wire Existing Layer-1 Primitives into Production Hot Paths

Seven already-built and unit-tested primitives remain unwired in `mission_runner.rs` and `velocity-mcp/src/agent/executor/`:

- **Pre-stream & mid-stream conflict interception:** `WriteGate::reserve_intent`, `acquire_symbol`, and `StreamConflictSniffer` → streaming HTTP loop in `agent/executor/`.
- **Tail-latency hedging & compile-quality escalation:** `ProviderRouter::plan_hedged_request`, `should_fire_hedge`, and `escalate_after_compile_failure` → HTTP dispatch layer (cancel slower branch on first valid completion).
- **Symbol-anchored patching & truncation detection:** `symbol_patch::apply_symbol_patch` and `detect_truncated_output` → default path for iterative turns > 1 so late edits never regenerate/truncate whole files.
- **Speculative mediation continuation:** `SwarmScheduler::defer_contested_and_speculate` and `resume_after_mediation` → async mediation completion callbacks.
- **Immutable per-attempt audit ledger:** `AttemptAuditLedger` → stream JSONL per attempt in production missions and derive all summaries from `summarize()`.

### 2. Promote Anti-Gutting Gate to Production (`build_runner.rs`)

- Currently `check_anti_gutting_gate` lives only in `live_vc_benchmark_proof.rs`.
- Move public-symbol retention, byte-floor checks, and `todo!()`/`unimplemented!()` rejection into production `velocity-mcp/src/automation/build_runner.rs` so models cannot "fix" compiler errors by deleting code.

### 3. Per-Symbol `SiteMap` Edges + Sharded `RwLock`

- `WriteGate` currently calls `site_map.get_callers(path_identity_hash(file_path))` at whole-file granularity behind a single `Mutex<SiteMap>`.
- Upgrade `VcTriple` semantic edges to `(file_hash, symbol_hash)` and shard `SiteMap` behind sector-scoped `RwLock`s so unrelated helpers in coupled files never false-conflict or block disjoint sectors.

### 4. Per-Provider RPM/TPM Token-Bucket Rate Limiter & 16-Vendor Overflow

- `velocity-mcp/src/agent/executor/pipeline.rs` currently defaults to `DEFAULT_MAX_CONCURRENT = 4` (line 110) with no per-provider RPM/TPM token buckets.
- Add per-vendor RPM, TPM, and concurrent-stream token buckets with jittered backoff and automatic overflow routing across all 16 mapped providers weighted by live headroom + `compile_pass_ema`.

### 5. Multi-Node Kubernetes Leases, Remote Build Farm & Observability

- **Distributed Symbol Leases:** Assign consistent-hashed **sector lease coordinators** (or Raft/etcd/NATS KV lease store) so symbol locks are strongly consistent per sector across K8s pods without a single global bottleneck.
- **Pooled `velocity-drone` Remote Build Farm:** Implement the server-side handler for `POST /v1/build/integration_gate` (client already wired via `VELOCITY_REMOTE_BUILD_URL` in `build_runner.rs`) backed by shared `sccache` and warm Cargo target directories.
- **Mid-Wave Incremental Integration Gates:** Run integration checks every $N$ landed sectors (or every 60 s), not just once at wave end, so cross-module drift is caught in seconds.
- **Hierarchical Telemetry Roll-Up:** Buffer per-agent `AttemptRecord`s locally in ring/JSONL shards, roll up Merkle roots hierarchically (`sector → wave → mission`), and stream only state transitions + sampled telemetry to the GUI/dashboard.

---

## Pillar 6: Storage, Runtime, Transport & Rollback Hardening (Pass 2–5 Audit Findings)

Deep-dive audits of the agent runtime, `SiteMap` persistence/caching, filesystem watcher, event store, hooks, change attribution, peer transport, fleet registry, drone bridge, HTTP stack, IPC, governance, and OS/toolchain layers uncovered **20 additional code-verified scale cliffs** that would silently corrupt data, exhaust OS resources, or stall a 100–1,000 agent run on a large repository:

### 1. Whole-Repo `git checkout -- .` Rollback Wipes Out Peer Agents
- **Location:** `velocity-mcp/src/agent/checkpoint.rs` (lines 111–151)
- **Root cause:** `CheckpointManager::checkpoint()` runs `git stash create` (contending on `.git/index.lock` and taking seconds per snapshot on a 400k-file repo), and `restore()` runs `git checkout <ref> -- .` across the **entire workspace** — wiping out the landed edits of all other 999 concurrent agents when one agent rolls back.
- **Fix:** Replace git-wide checkpoints with **per-agent, file-scoped copy-on-write staging snapshots** keyed by `(agent_id, file_hash)`, rolling back strictly the files that agent touched ($O(1)$, lock-free, peer-safe).

### 2. `SiteMap::flush()` Rewrites Monolithic Pretty-Printed `index.json`
- **Location:** `velocity-ide/src/site_map/store.rs` (lines 670–681)
- **Root cause:** Every `flush()` collects all entries, runs `serde_json::to_string_pretty(&entries)`, and calls non-atomic `fs::write("index.json", json)` followed by `metadata.nda`. At 400k files that is a 100+ MB synchronous JSON rewrite, and a crash between the two files triggers `IndexRootCheck::Mismatch`.
- **Fix:** Replace monolithic `index.json` with an **append-only WAL (delta log) + periodic atomic (`temp → rename`) binary/compacted snapshots** sharded by domain.

### 3. `watcher.rs` Polls the Entire Workspace Every `500 ms`
- **Location:** `velocity-mcp/src/automation/watcher.rs` (lines 58–97)
- **Root cause:** `spawn_ast_watcher` runs a single-threaded recursive `scan_directory(&workspace_root, ...)` every 500 ms. On 400k files, one scan exceeds 500 ms, pinning disk I/O at 100% permanently and leaving AST triples stale for minutes.
- **Fix:** Switch to **OS-native event-driven watching** (`notify`: `ReadDirectoryChangesW` / `inotify` / `FSEvents`) for external edits, plus a **direct synchronous write-hook** from `WriteGate::commit` so agent edits update `SiteMap` immediately on land.

### 4. Global `APPEND_LOCK` + Full-Log Reads on Every `read_file` in `EventStore`
- **Location:** `velocity-mcp/src/registry/event_store.rs` (lines 46–75)
- **Root cause:** One process-wide `static APPEND_LOCK: LazyLock<Mutex<()>>` serializes all appends; every Decision Trail lookup (`read_file`, `event_context`, `history_brief`) reloads the entire `events.jsonl` (up to 8 MB) from disk; and hitting the 8 MB hard cap silently drops the oldest half of history mid-run.
- **Fix:** Shard `EventStore` by domain and maintain an **in-memory `file_hash → Vec<EventId>` index** (or SQLite WAL) so `read_file` Decision Trail lookups are $O(1)$ in RAM with zero full-file scans or cross-domain contention.

### 5. `CoordinationBus` Uses Unbounded Competing-Consumer MPMC as "Broadcast"
- **Location:** `velocity-mcp/src/agent/coordination.rs` (lines 78–117)
- **Root cause:** `crossbeam_channel::unbounded()` is MPMC (competing consumers), not pub-sub broadcast: one agent calling `drain()`/`try_recv()` steals messages from every other agent. If undrained, memory grows unboundedly while `FileClaimed`/`FileReleased`/`ProgressReported` generate $O(N^2)$ global chatter.
- **Fix:** Replace with **domain/sector-scoped bounded pub-sub** (`tokio::sync::broadcast` with lag handling or topic-routed channels) subscribed only to the agent's own domain + direct upstream interface contracts.

### 6. Whole-File `LastWriteWins` Silently Drops Concurrent Multi-Node Edits
- **Location:** `velocity-mcp/src/automation/merge.rs` (lines 46–67)
- **Root cause:** Tier-1 `LastWriteWins` picks a single whole-file digest by `(clock.total(), op_id)`, silently discarding concurrent non-overlapping edits from another pod on the same file.
- **Fix:** Implement a **Symbol-Aware 3-Way / AST `MergePolicy`** behind the existing `MergePolicy` trait (`merge.rs:36`) that cleanly merges disjoint symbol edits and escalates same-symbol collisions to the mediator.

### 7. Unscoped `SharedMemoryStore` Context Pollution
- **Location:** `velocity-mcp/src/agent/shared_memory.rs` (lines 133–160)
- **Root cause:** Flat global `entries` and `annotations` maps have no domain scoping or token budget. At 1,000 agents, injecting global/pinned notes pollutes every agent's prompt with unrelated domains.
- **Fix:** Tag knowledge and annotations by `domain_id` and `contract_id`, injecting only `global_invariants` + `own_domain` + `direct_upstream_contracts` under a strict token budget.

### 8. Hand-Rolled Blocking HTTP/1.1 `peer_server.rs` Without Keep-Alive, Multiplexing, or Auth
- **Location:** `velocity-mcp/src/agent/peer_server.rs` (lines 1–160)
- **Root cause:** Built on blocking `std::net::TcpListener`, minimal line-by-line HTTP parsing, `Access-Control-Allow-Origin: *`, no connection pooling/keep-alive, and no mTLS or HMAC authentication on `/peer/ops` or `/peer/task`. Exhausts ephemeral ports (`TIME_WAIT`) under 1,000-agent cross-node sync and fails enterprise security review.
- **Fix:** Migrate to **async `tokio` HTTP/2 or gRPC** with persistent multiplexed connection pooling and **mTLS / HMAC-signed envelopes** (`agent/crypto.rs`).

### 9. `SitemapQueryCache` Fixed at 256 Entries with $O(N)$ `Vec<u64>` LRU
- **Location:** `velocity-ide/src/site_map/query_cache.rs` (lines 101–160)
- **Root cause:** `DEFAULT_MAX_ENTRIES = 256` thrashes at ~0% hit rate on 400k files; `touch_lru` scans `lru_order: Vec<u64>` linearly on every cache hit; blind 30 s TTL serves stale entries after edits.
- **Fix:** Replace with an **$O(1)$ sharded concurrent cache** (clock/SIEVE or `moka`-style) sized to the active working-set domains and invalidated event-driven whenever a file's Merkle hash changes.

### 10. `PersistentMemory` Single-File Clobbering + $O(M)$ Re-Tokenization + 1,000-Entry Global Cap
- **Location:** `velocity-mcp/src/agent/memory_store.rs` (lines 42–142)
- **Root cause:** Concurrent `PersistentMemory::open()`/`save()` calls overwrite `.velocity/memory.nda`, `recall()` re-tokenizes every entry on every query ($O(M)$), and `max_entries: 1000` leaves only 1 memory slot per agent at 1,000 agents.
- **Fix:** Move to a **domain-scoped WAL / SQLite FTS5 (BM25) inverted index** with atomic appends and per-domain retention quotas.

### 11. `drone_bridge.rs` Silent-Default Protocol + Base64-JSON Transfers + Ad-Hoc SSH Deploy
- **Location:** `velocity-mcp/src/agent/drone_bridge.rs` (lines 9–87)
- **Root cause:** Missing JSON fields silently default (running empty commands or misassembling chunks), base64-over-JSON adds ~33% transfer overhead, and per-host SSH deploys do not scale to an elastic fleet.
- **Fix:** Enforce **strict schema validation** (HTTP 400 on missing/invalid fields), **content-addressed binary streaming delta sync** (ship only files whose `file_sha` differs from the drone cache), and **Kubernetes DaemonSet / pod pool registration**.

### 12. `ChangeAttributor::record_inner()` Re-Reads Entire `ops.jsonl` on Every Single File Edit
- **Location:** `velocity-mcp/src/automation/change_attribution.rs` (lines 129–145; wired in `velocity-mcp/src/agent/executor/loop_runner.rs:802`)
- **Root cause:** Every file edit by any agent calls `self.refresh_from_log()`, parsing the entire `ops.jsonl` from byte 0 to rebuild `seen` and `clock` — turning $E$ edits into $O(E^2)$ disk I/O and JSON parsing across 10,000+ edits.
- **Fix:** Share a single in-memory `OpLogCache` with a concurrent `(path_hash, content_hash)` dedupe set plus an atomic file-offset tail reader for cross-process appends.

### 13. `hooks.rs` Re-Reads `hooks.json` + Spawns Synchronous Shell Processes Per Tool Call
- **Location:** `velocity-mcp/src/registry/hooks.rs` (lines 100–150)
- **Root cause:** Every tool dispatch reads `hooks.json` from disk and spawns a fresh OS shell (`cmd /c` / `sh -c`) blocked in a 20 ms `try_wait()` sleep loop for each matching hook — effectively fork-bombing the host OS at 1,000 concurrent agents.
- **Fix:** Cache `hooks.json` in RAM (invalidated on file change), support in-process WASM/native guards or persistent sidecar hook daemons over Unix socket/named pipe, and run `post_tool_use` hooks asynchronously on a bounded worker pool.

### 14. `PeerManager::sync_all_peers()` Sequential $O(P^2 \cdot |OpLog|)$ All-to-All Full-Log Fan-Out
- **Location:** `velocity-mcp/src/agent/peer_link.rs` (lines 831–895)
- **Root cause:** `sync_all_peers()` iterates sequentially over every online peer, calling `sync_ops_with_peer()`, which reloads `ops.jsonl`, ships the entire `local.ops().to_vec()` + `seen_ids` over blocking HTTP, and reloads `ops.jsonl` again inside `merge_remote_ops()`.
- **Fix:** Replace sequential all-to-all sync with **bounded fan-out epidemic gossip** ($k = 3$ random peers per round, $O(\log P)$ convergence) or hierarchical sector-coordinator push/pull using delta-only `OpLogCache` watermarks over async HTTP/2.

### 15. Static `instances.json` Fleet Registry Without Live Load or Queue-Depth Routing
- **Location:** `velocity-mcp/src/agent/instances.rs` (lines 124–150)
- **Root cause:** `InstanceRecord` tracks only coarse `Online`/`Degraded`/`Offline` status with a 120 s stale window (`HEALTH_STALE_SECS = 120`) and no live CPU/RAM/queue-depth metrics, causing hot-spotting when routing 1,000 tasks across buildboxes and agent hosts.
- **Fix:** Add 10–15 s liveness/load heartbeats (active jobs, CPU%, free RAM, `sccache` hit rate) and **least-loaded / power-of-two-choices (P2C)** scheduling across `AgentHost` and `Buildbox` pools.

### 16. Synchronous Blocking `ureq` HTTP/1.1 Across All LLM & Router Calls
- **Location:** `velocity-mcp/src/agent/executor/dispatch.rs` (lines 21–45), `velocity-mcp/src/agent/executor/router_client.rs` (lines 211–229), `velocity-mcp/src/agent/provider.rs` (lines 160–934)
- **Root cause:** All LLM streams use blocking `ureq::Agent` (and bare unpooled `ureq::get`/`ureq::post` in `router_client.rs` and `provider.rs`), forcing 1 OS thread + 1 HTTP/1.1 TLS socket per concurrent agent and preventing true async `tokio` scaling without starving the runtime.
- **Fix:** Migrate LLM, catalog, and router HTTP transport to a shared **async `reqwest`/`hyper` HTTP/2 client** with tuned `pool_max_idle_per_host`, TCP keep-alive, and HTTP/2 multiplexing so 1,000 concurrent streams run on a handful of OS threads.

### 17. Per-Tool-Call Disk I/O Amplification in `registry/dispatch.rs`
- **Location:** `velocity-mcp/src/registry/dispatch.rs` (lines 44–140, 341–348)
- **Root cause:** Every single tool call (even `read_file` or `grep`) synchronously executes `root.canonicalize()`, `editor::governance::gate_tool_call()`, `rules::gate_tool_call()` (re-stamping rule files on disk), `hooks::run_pre_tool_hooks()`, `read_sitemap_merkle_root()` **twice** (before and after), and `audit`/`event_store` appends — producing 15,000–30,000 disk operations/sec at 1,000 agents.
- **Fix:** Introduce an `Arc<WorkspaceRuntime>` that caches canonical root, governance policy, deterministic rules, hooks, and live `AtomicU64` Merkle root in RAM (invalidated only on config watcher events), backed by async batched audit/event writers.

### 18. Single-Slot 64 KB Shared Memory IPC (`ipc/shmem.rs`) With 500 µs Linux Spin-Sleep
- **Location:** `velocity-mcp/src/ipc/shmem.rs` (lines 8–30, 80–101)
- **Root cause:** The shared-memory telemetry/IPC bridge is a single request-response slot (`4 KB` input, `61 KB` output, 1 state byte = 1 message in flight globally) and polls via a `500 µs` sleep loop on Linux. At 1,000 agents emitting AST/telemetry updates, it immediately saturates and times out.
- **Fix:** Replace with a **lock-free MPSC shared-memory ring buffer** (8–16 MB with atomic head/tail + `eventfd`/futex wakeup) or gRPC/Unix-socket stream in headless/K8s mode, with lossy telemetry sampling so UI/telemetry never backpressures agent execution.

### 19. `Governor::record_denial()` Reloads Entire `ops.jsonl` on Every RBAC Denial
- **Location:** `velocity-mcp/src/automation/governor.rs` (lines 60–67, 223–236)
- **Root cause:** `Governor::open()` re-reads `.velocity/company_org.nda` from disk and `record_denial()` executes `for op in store.load().ops() { clock.merge(&op.clock); }` — turning a misconfigured role across 1,000 agents into a self-inflicted disk/JSON DoS storm.
- **Fix:** Cache `CompanyOrg` in `WorkspaceRuntime` and stamp denial ops using the shared in-memory `OpLogCache` clock without full-log reloads.

### 20. OS & Toolchain Ceilings at 1,000 Agents (`.cargo-lock`, File Descriptors, Atomic Source Writes)
- **Cargo `.cargo-lock` serialization:** 1,000 concurrent `cargo check`/`test` invocations sharing one `target/` directory serialize completely behind Cargo's exclusive `.cargo-lock`. → Isolate per-drone `CARGO_TARGET_DIR` backed by shared `sccache`, or batch into wave-level remote integration gates.
- **File descriptor exhaustion (`ulimit -n`):** 1,000 agents × sockets + open files exceed default 1,024 FD limits. → Require `nofile >= 65536` in K8s pod specs + HTTP/2 multiplexing + bounded file-handle pools.
- **Partial-read / Windows `ERROR_SHARING_VIOLATION` races:** Direct `fs::write` on active source files races with concurrent readers. → Perform all source writes via atomic `write_temp → rename` under the millisecond commit lease.

---

## Phased Implementation Plan

### Phase 1 — Offline Pure Rust Foundation (Zero LLM API Quota)
- [ ] Hierarchical Incremental Merkle Tree in `velocity-ide/src/site_map/store.rs` ($O(\log F)$ updates + `expected_leaf_root` / `expected_interface_root` CAS check).
- [ ] WAL + periodic atomic (`temp → rename`) domain-sharded snapshot persistence replacing monolithic pretty-printed `index.json` in `velocity-ide/src/site_map/store.rs`.
- [ ] $O(1)$ sharded concurrent `SitemapQueryCache` sized to active working-set domains with Merkle-hash-change invalidation (`velocity-ide/src/site_map/query_cache.rs`).
- [ ] Sector-sharded `WriteGate` with canonical `u64` hash lookup, reverse semantic caller index, background reaper, and 30–60 s heartbeated leases in `velocity-mcp/src/automation/write_gate.rs`.
- [ ] Per-agent, file-scoped copy-on-write staging checkpoints replacing whole-repo `git checkout -- .` in `velocity-mcp/src/agent/checkpoint.rs`.
- [ ] Recursive Domain Analyzer & Preflight Capacity Estimator (`domain_planner.rs`) + remove `MAX_ROUTED_TASKS = 8` and fix `consolidate_partitions` with LPT bin-packing in `task_router.rs` + evolve `sectors.rs` toward `DomainTree`.
- [ ] Promote `check_anti_gutting_gate` (plus `todo!()`/`unimplemented!()` rejection) into production `velocity-mcp/src/automation/build_runner.rs`.

### Phase 2 — Production Hot-Path Wiring
- [ ] Migrate `mission_runner::run_wave` from `std::thread::scope` to async `tokio::spawn` tasks with `SwarmScheduler` work-stealing and per-lane `RejectionCircuitBreaker` (plus wave-level failure-ratio guard).
- [ ] Wire `reserve_intent`, `acquire_symbol`, `StreamConflictSniffer`, hedged dispatch (`plan_hedged_request`/`should_fire_hedge`), and `escalate_after_compile_failure` into `velocity-mcp/src/agent/executor/`.
- [ ] Default iterative turns > 1 to `symbol_patch::apply_symbol_patch` + `detect_truncated_output`.
- [ ] Replace 500 ms recursive polling in `watcher.rs` with OS-native `notify` watching + synchronous `WriteGate::commit` write-hook.
- [ ] Shard `EventStore` by domain with an in-memory `file_hash → Vec<EventId>` index (or SQLite WAL) replacing global `APPEND_LOCK` and full-log reads (`event_store.rs`).
- [ ] Replace unbounded MPMC `CoordinationBus` with domain-scoped bounded pub-sub (`coordination.rs`), scope `SharedMemoryStore` by `domain_id`/`contract_id` with token budgets (`shared_memory.rs`), and move `PersistentMemory` to a domain-scoped WAL/SQLite FTS5 inverted index (`memory_store.rs`).
- [ ] Add in-memory indexed `OpLogCache` + watermark-based delta sync in `op_log_store.rs` / `replication.rs`, shared `OpLogCache` + atomic tail-reader dedupe for `ChangeAttributor` (`change_attribution.rs`), and JSONL streaming for `AttemptAuditLedger`.
- [ ] Introduce `Arc<WorkspaceRuntime>` caching canonical root, governance policy, rules, `CompanyOrg`, hooks, and live `AtomicU64` Merkle root in RAM with async batched audit/event writers (`registry/dispatch.rs`, `governor.rs`).
- [ ] Migrate LLM, catalog, and router HTTP calls from blocking `ureq` to a shared async `reqwest`/`hyper` HTTP/2 client with connection pooling and keep-alive (`agent/executor/dispatch.rs`, `router_client.rs`, `provider.rs`).
- [ ] Perform all agent source writes via atomic `write_temp → rename` under the millisecond commit lease to prevent partial reads and Windows `ERROR_SHARING_VIOLATION` races.
- [ ] Cache `hooks.json` in RAM (invalidated on file change), run `post_tool_use` hooks asynchronously on a bounded worker pool, and support in-process WASM/native guards or persistent sidecar daemons (`hooks.rs`).

### Phase 3 — Pre-Code Specification & Convergence Engine (`spec_engine`)
- [ ] Implement Greenfield/Brownfield mode classifier, `DomainTree` spec schema, Architectural Delta tracker (gaps closed vs. gaps opened), and formal IAR workflow.
- [ ] Implement dedicated Planning Team roles (Chief Architect, Domain Architects, Target-Runtime/Delta Specialist, Interface & Contract Steward, Adversarial Completeness Critic).
- [ ] Enforce the 5 Hard Convergence Gate checks and hash the converged Spec DAG into the initial `SiteMap` Spec Merkle Root before unlocking execution.

### Phase 4 — 100 → 1,000+ Agents Multi-Node Kubernetes Scale
- [ ] Upgrade `SiteMap` semantic edges from file-level to `(file_hash, symbol_hash)` behind sector-sharded `RwLock`s.
- [ ] Implement Symbol-Aware 3-Way / AST `MergePolicy` behind `merge.rs:36` replacing whole-file `LastWriteWins`.
- [ ] Migrate `peer_server.rs` to async `tokio` HTTP/2 or gRPC with persistent connection pooling and mTLS/HMAC-signed envelopes (`agent/crypto.rs`), and replace sequential `sync_all_peers` with bounded fan-out epidemic gossip ($k = 3$) or sector-coordinator push/pull (`peer_link.rs`).
- [ ] Add 10–15 s live load/queue-depth heartbeats (active jobs, CPU%, free RAM, `sccache` hit rate) and least-loaded / power-of-two-choices (P2C) scheduling in `instances.rs`.
- [ ] Replace single-slot 64 KB `ipc/shmem.rs` with a lock-free MPSC ring buffer (or headless gRPC/Unix-socket telemetry stream) with lossy sampling so UI/telemetry never backpressures agents.
- [ ] Enforce per-drone `CARGO_TARGET_DIR` + shared `sccache` isolation (eliminating `.cargo-lock` serialization) and K8s `nofile >= 65536` file-descriptor limits in pod specs.
- [ ] Implement per-provider RPM/TPM token buckets with jittered backoff and 16-vendor overflow routing in `agent/executor/pipeline.rs` and `provider_router.rs`.
- [ ] Add consistent-hashed distributed sector lease coordinators (or Raft/etcd/NATS KV) across pods.
- [ ] Upgrade `drone_bridge.rs` with strict schema validation, content-addressed binary streaming delta sync, and K8s DaemonSet / pod pool registration; build the pooled `velocity-drone` `/v1/build/integration_gate` service with `sccache`, mid-wave incremental gates, automated re-decomposition on breaker trip, and hierarchical telemetry/Merkle roll-up.
