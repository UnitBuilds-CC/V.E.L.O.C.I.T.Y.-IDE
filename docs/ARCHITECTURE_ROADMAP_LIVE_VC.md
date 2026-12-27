# Live-VC & Multi-Agent Architecture Roadmap

This roadmap tracks the **5 systematic architectural flaws** surfaced by the audited 10-agent × 10-turn Mini-Chromium → Rust live run (`166` live LLM calls, `67` landed, `27` rejected, `129` tool calls) and the core mitigations now implemented in `velocity_mcp`.

## 1. Post-Generation Conflict Detection → Pre-Stream Intent & In-Stream Interception
- **Flaw observed:** In the live run, `agent-3` spent `3,365 ms` generating a full breaking `mojo_ipc.rs` edit before `WriteGate::acquire` caught `CONFLICT:Semantic` (`agent-2` locked `gpu_compositor.rs` `1.26 s` earlier). Similarly, `agent-1` generated `blink_dom_node.rs` for `4,412 ms` before hitting `CONFLICT:DirectLine`.
- **Implemented:**
  - `WriteGate::reserve_intent` / `MediatorArena::reserve_intent` (`velocity-mcp/src/automation/write_gate.rs`, `mediator.rs`): reserves target `(file, symbol, intent_summary)` *before* opening an LLM stream and returns `IntentReservation::ConflictGuidance { prompt_injection, conflict }` so peers adapt before token 1.
  - `StreamConflictSniffer` (`feed(&mut self, chunk: &str) -> Option<StreamAbortSignal>`): incrementally scans streamed Rust item declarations and `// file:` directives against active symbol, line, and `SiteMap` semantic caller/callee locks to abort colliding HTTP streams mid-flight.
- **Next step:** Wire `reserve_intent` and `StreamConflictSniffer` directly into the streaming HTTP loop in `velocity-mcp/src/agent/executor/`.

## 2. Provider Compile-Quality Asymmetry → Quality-Weighted Cross-Vendor Escalation
- **Flaw observed:** `alibaba/qwen3.8-flash` had a **`54.3%` turn rejection rate** (`25/46` turns rejected) vs. **`4.2%`** (`2/48` turns rejected) on Cloudflare (`llama-3.3-70b-instruct-fp8-fast` / `qwen2.5-coder-32b-instruct`). Retrying the same failing model slot wasted most of the `65` retry calls.
- **Implemented:**
  - `ProviderHealth::compile_pass_ema`, `compile_passes`, `compile_failures`, and `ProviderRouter::record_compile_outcome` (`velocity-mcp/src/agent/executor/provider_router.rs`): quadratically down-weights models with poor compiler-gate pass rates (not just HTTP status/latency).
  - `ProviderRouter::escalate_after_compile_failure`: selects the highest-scoring healthy *alternate* provider on retry instead of retrying the same failing slot.
- **Next step:** Persist rolling `compile_pass_ema` across sessions and feed `rustc` outcomes from `mission_runner` back into `ProviderRouter`.

## 3. Whole-File Regeneration Decay → Symbol-Anchored Patching & Truncation Detection
- **Flaw observed:** Late iterative turns suffered high rejection rates (`unit_tests`: `6/10` rejected, `hardening`: `5/10` rejected) as files grew past token budgets or dropped existing structs/imports.
- **Implemented:**
  - `velocity-mcp/src/automation/symbol_patch.rs`:
    - `detect_truncated_output(raw, finish_reason)`: flags `finish_reason` (`"length"` / `"max_tokens"`), odd code fences, and unbalanced `{}` braces outside strings/comments.
    - `apply_symbol_patch(source, symbol_name, replacement)`: replaces only the target brace-balanced item span (preserving preceding `#[...]` / `///` lines and all surrounding items) or appends new modules cleanly.
- **Next step:** Default iterative edits (turns > 1) to symbol patches using `SiteMap` spans instead of full-file rewrites.

## 4. Coarse File/Line-Range Locks → Symbol-Level Leases
- **Flaw observed:** Line-range and file-level `SiteMap` locks risk false-positive collisions at 100–1,000 concurrent agents when two agents touch unrelated functions inside the same module.
- **Implemented:**
  - `EditLock::symbol` & `EditLock::intent_summary` + `WriteGate::acquire_symbol` / `MediatorArena::acquire_symbol`: two agents editing distinct symbols in the exact same file proceed concurrently without blocking, while same-symbol edits, legacy range/whole-file locks, and semantic edges still conflict properly.
- **Next step:** Promote `SiteMap` caller/callee edges from file-hash granularity to per-symbol `VcTriple` hashes.

## 5. Decoupling `11 MB` Agent Pods from Heavy Compiler Child Processes
- **Flaw observed:** The Live-VC coordinator held `13.41 MB` peak WS, while local `rustc` child processes spike memory separately — unsuitable for running 1,000 tiny K8s agent pods with local compilers.
- **Implemented:**
  - `BuildExecutionTarget` (`Local` | `RemoteDrone { endpoint }`) + `resolve_build_target()` reading `VELOCITY_REMOTE_BUILD_URL` (`velocity-mcp/src/automation/build_runner.rs`).
  - `dispatch_remote_integration_gate()` dispatches `POST {endpoint}/v1/build/integration_gate` when `VELOCITY_REMOTE_BUILD_URL` is configured, returning structured `IntegrationGateReport` errors on transport/JSON failure.
  - `ProcessTreeMemory` + `sample_current_process_memory()` cross-platform memory sampler (live `GetProcessMemoryInfo` on Windows).
- **Next step:** Expose full Job Object / cgroup tree RSS in telemetry and implement the server-side handler in `velocity-drone` with `sccache`.

## 6. Static Lane Barriers (`3.0×` Straggler Tail) → Work-Stealing Swarm Scheduler
- **Flaw observed:** In the live run, `agent-6` finished in **`90.4 s`** (`12` calls) while `agent-7` took **`275.7 s`** (`26` calls) — a **`185.3 s` (`3.0×`)** straggler tail where finished worker slots sat idle waiting on static barriers.
- **Implemented:** `SwarmScheduler`, `ScheduledTask`, `TaskStatus`, and `SwarmScheduler::next_task_for_agent` (`velocity-mcp/src/automation/swarm_scheduler.rs`): prefers ready tasks in the worker's own lane, then work-steals the highest-priority ready task from the active non-tripped lane with the largest ready backlog while respecting `depends_on`.
- **Next step:** Replace static per-lane thread joins in `mission_runner` with `SwarmScheduler` work-stealing loops.

## 7. Runaway Retry Loops → Per-Lane Consecutive-Rejection Circuit Breaker
- **Flaw observed:** `agent-7` suffered **`8` consecutive rejected turns** in a row (`26` total calls), `agent-5` and `agent-9` hit **`3`** each (`22`–`23` calls), and `agent-1`/`agent-3` hit `2` in a row with no lane-level circuit breaker.
- **Implemented:** `RejectionCircuitBreaker`, `BreakerAction` (`RetryWithEscalation` | `TripAndReplan`), and `LaneState` (`velocity-mcp/src/automation/swarm_scheduler.rs`): trips at `DEFAULT_REJECTION_THRESHOLD = 2` consecutive rejections, pauses the lane for escalation/re-planning, and resets on `record_landed` or `reset_lane`. Now wired into `mission_runner::run_wave` (3 consecutive sector failures halt the wave cleanly via `shared.halt(...)` instead of burning remaining budget).
- **Next step:** Trigger automated planner re-decomposition when `BreakerAction::TripAndReplan` fires.

## 8. Blocking Mediation Idle Stalls (`9.7 s`–`14.8 s`) → Non-Blocking Speculative Continuation
- **Flaw observed:** `agent-0` sat blocked idle for **`9.7 s`** (`+8.4 s → +18.1 s`) and `agent-2` for **`14.8 s`** (`+7.1 s → +21.9 s`) waiting on mediation.
- **Implemented:** `SwarmScheduler::defer_contested_and_speculate` and `resume_after_mediation` (`velocity-mcp/src/automation/swarm_scheduler.rs`): parks contested tasks in `TaskStatus::DeferredForMediation { mediation_id }`, immediately dispatches a ready disjoint task (different file, no dependency on the contested task), and restores deferred tasks once mediation completes.
- **Next step:** Wire async mediation completion callbacks directly into `resume_after_mediation`.

## 9. `4×` Turn-Latency Tail → Adaptive Hedged Requests & Soft-Timeout Failover
- **Flaw observed:** Across `n = 94` turns, latency was **`P50 = 11.9 s`**, **`P95 = 34.1 s`**, **`MAX = 47.9 s`** (`4×` median) with no hedged racing or soft-timeout failover.
- **Implemented:** `HedgePlan`, `ProviderRouter::plan_hedged_request`, `ProviderRouter::should_fire_hedge`, and `ProviderRouter::estimate_cost_usd` (`velocity-mcp/src/agent/executor/provider_router.rs`): pairs the top healthy provider with a distinct secondary provider, computes a clamped rolling-latency soft timeout, triggers hedged failover past threshold, and tracks per-call USD spend from token counts.
- **Next step:** Race primary and hedged provider HTTP streams in `executor/dispatch.rs` and cancel the slower branch on first valid completion.

## 10. Isolated Per-File Compiles Only → Workspace-Level Integration Compile Gate
- **Flaw observed:** Aside from the 2 mediated pairs, each agent only compiled its own `.rs` module standalone, leaving cross-module type and API drift undetected until after lanes reported green.
- **Implemented:** `IntegrationGateReport` and `run_workspace_integration_gate` (`velocity-mcp/src/automation/build_runner.rs`): runs `cargo check --workspace` when a `Cargo.toml` exists at `output_root`, or compiles a synthetic RAII-cleaned `lib.rs` linking all generated `.rs` modules together via `rustc --crate-type lib --edition 2021` (with `CREATE_NO_WINDOW` on Windows and path normalization). Now invoked post-wave for Rust missions via `mission_runner::check_wave_rust_integration`.
- **Next step:** Add periodic mid-wave gating for ultra-large waves (100+ sectors).

## 11. Telemetry & Audit Schema Gaps → Per-Attempt Immutable Ledger & Strictly Derived Summaries
- **Flaw observed:** `tool_call_log` recorded 1 row per turn (`101` rows) rather than all `166` individual attempts (hiding the `65` retry attempts), omitted token counts/USD spend, and emitted a hardcoded `rustc --test PASS` label even when `agent-1`/`agent-3`'s final unit-test turn was `rejected`.
- **Implemented:** `AttemptOutcome`, `AttemptRecord`, `AttemptTelemetrySummary`, and `AttemptAuditLedger` (`velocity-mcp/src/automation/audit.rs`): appends every attempt (including retries, conflicts, hedged cancellations, provider errors, tokens, and USD cost), computes `P50`/`P95`/`MAX` latencies via nearest-rank, and derives `per_agent_final_status` strictly from the last recorded attempt per agent.
- **Next step:** Persist `AttemptAuditLedger` as JSONL and generate benchmark/audit dashboards exclusively from `summarize()`.
