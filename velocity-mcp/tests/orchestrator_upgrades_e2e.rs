//! End-to-end integration test exercising all 11 Live-VC & orchestrator
//! upgrades together in a realistic multi-agent Mini-Chromium → Rust scenario.

use std::path::PathBuf;
use tempfile::tempdir;
use velocity_ide::site_map::SiteMap;
use velocity_mcp::agent::executor::provider_router::ProviderRouter;
use velocity_mcp::automation::audit::{AttemptAuditLedger, AttemptOutcome, AttemptRecord};
use velocity_mcp::automation::build_runner::{
    resolve_build_target_from, run_workspace_integration_gate, sample_current_process_memory,
    BuildExecutionTarget,
};
use velocity_mcp::automation::mediator::{ConflictKind, IntentReservation, MediatorArena};
use velocity_mcp::automation::swarm_scheduler::{
    BreakerAction, LaneState, ScheduledTask, SwarmScheduler, TaskStatus,
};
use velocity_mcp::automation::symbol_patch::{apply_symbol_patch, detect_truncated_output};

fn make_task(
    id: &str,
    lane_id: &str,
    file: &str,
    priority: u32,
    depends_on: &[&str],
) -> ScheduledTask {
    ScheduledTask {
        id: id.to_string(),
        lane_id: lane_id.to_string(),
        file_path: PathBuf::from(file),
        symbol: None,
        priority,
        depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
        status: TaskStatus::Ready,
        assigned_agent: None,
        attempts: 0,
    }
}

#[test]
fn all_11_live_vc_and_orchestrator_upgrades_work_end_to_end() {
    let tmp = tempdir().unwrap();
    let sm = SiteMap::open(tmp.path(), 0).unwrap();

    // ── 1 & 4. Symbol-level leases, pre-stream intent reservation, mid-stream abort ──
    let arena = MediatorArena::new();
    let dom_path = tmp.path().join("blink_dom.rs");
    let ipc_path = tmp.path().join("mojo_ipc.rs");

    // Agent 0 reserves compute_box_width on blink_dom.rs.
    let res0 = arena.reserve_intent(
        dom_path.clone(),
        (1, 20),
        Some("compute_box_width".to_string()),
        "Use border-box sizing".to_string(),
        "agent-0".to_string(),
        &sm,
    );
    assert!(matches!(res0, IntentReservation::Acquired));

    // Agent 1 editing a DISJOINT symbol in the SAME file proceeds concurrently.
    arena
        .acquire_symbol(
            dom_path.clone(),
            "compute_line_height".to_string(),
            Some("Keep 1.4x ratio".to_string()),
            "agent-1".to_string(),
            &sm,
        )
        .expect("disjoint symbols in same file must proceed in parallel");

    // Agent 2 trying to reserve the SAME symbol receives pre-stream conflict guidance.
    let res2 = arena.reserve_intent(
        dom_path.clone(),
        (1, 20),
        Some("compute_box_width".to_string()),
        "Use content-box sizing".to_string(),
        "agent-2".to_string(),
        &sm,
    );
    match res2 {
        IntentReservation::ConflictGuidance {
            conflict,
            prompt_injection,
        } => {
            assert_eq!(conflict.kind, ConflictKind::DirectLine);
            assert!(prompt_injection.contains("border-box sizing"));
        }
        IntentReservation::Acquired => panic!("expected conflict guidance on same symbol"),
    }

    // Mid-stream conflict sniffer aborts a colliding stream immediately.
    let mut sniffer = arena.stream_sniffer("agent-2".to_string(), dom_path.clone(), &sm);
    assert!(sniffer
        .feed("pub fn safe_helper(v: u32) -> u32 {\n    v\n}\n")
        .is_none());
    let abort = sniffer
        .feed("pub fn compute_box_width(w: u32) -> u32 {\n")
        .expect("mid-stream sniffer must abort on colliding symbol");
    assert_eq!(abort.conflict.kind, ConflictKind::DirectLine);
    assert_eq!(abort.detected_symbol.as_deref(), Some("compute_box_width"));

    // ── 6, 7 & 8. Work-stealing, rejection circuit breaker, non-blocking mediation ──
    let mut scheduler = SwarmScheduler::new(2);
    scheduler.enqueue_task(make_task(
        "dom-box",
        "lane-0",
        &dom_path.to_string_lossy(),
        10,
        &[],
    ));
    scheduler.enqueue_task(make_task(
        "dom-disjoint",
        "lane-0",
        &ipc_path.to_string_lossy(),
        9,
        &[],
    ));
    scheduler.enqueue_task(make_task("strag-1", "lane-7", "src/style_a.rs", 3, &[]));
    scheduler.enqueue_task(make_task("strag-2", "lane-7", "src/style_b.rs", 8, &[]));

    // Agent 0 parks contested task for mediation and immediately picks disjoint ipc task.
    let spec = scheduler
        .defer_contested_and_speculate("agent-0", "dom-box", "med-1")
        .expect("must speculate onto disjoint task");
    assert_eq!(spec.id, "dom-disjoint");
    assert_eq!(
        scheduler.get_task("dom-box").unwrap().status,
        TaskStatus::DeferredForMediation {
            mediation_id: "med-1".to_string()
        }
    );

    // Mediation finishes -> task resumes to Ready.
    let resumed = scheduler.resume_after_mediation("med-1");
    assert_eq!(resumed, vec!["dom-box".to_string()]);
    assert_eq!(
        scheduler.get_task("dom-box").unwrap().status,
        TaskStatus::Ready
    );

    // Agent 1's own lane is empty -> work-steals highest-priority task from lane-7.
    let stolen = scheduler
        .next_task_for_agent("agent-1", "lane-1")
        .expect("must work-steal from backlogged lane-7");
    assert_eq!(stolen.id, "strag-2");
    assert_eq!(stolen.lane_id, "lane-7");

    // Two consecutive rejections on lane-7 trip the circuit breaker.
    assert!(matches!(
        scheduler.fail_task("strag-2", "error[E0308]: mismatched types"),
        BreakerAction::RetryWithEscalation {
            consecutive_rejections: 1
        }
    ));
    let _ = scheduler.next_task_for_agent("agent-1", "lane-1");
    assert!(matches!(
        scheduler.fail_task("strag-2", "error[E0425]: unresolved symbol"),
        BreakerAction::TripAndReplan {
            consecutive_rejections: 2,
            ..
        }
    ));
    assert!(matches!(
        scheduler.lane_state("lane-7"),
        LaneState::PausedByBreaker {
            consecutive_rejections: 2,
            ..
        }
    ));
    // Paused lane-7 cannot be dispatched; the work-stealer picks ready dom-box on lane-0 instead.
    let stolen_away = scheduler
        .next_task_for_agent("agent-1", "lane-7")
        .expect("should work-steal ready task from active lane-0 instead of paused lane-7");
    assert_eq!(stolen_away.id, "dom-box");
    assert_ne!(stolen_away.lane_id, "lane-7");
    // Now only paused lane-7 has a remaining Ready task (strag-1), so nothing is dispatchable.
    assert!(scheduler.next_task_for_agent("agent-1", "lane-7").is_none());

    // ── 2 & 9. Compile-quality routing, hedged failover, cost estimation ──
    let mut router = ProviderRouter::new();
    router.register_provider("qwen-fast", 0.001, 0.002, 128_000);
    router.register_provider("cf-reliable", 0.001, 0.002, 128_000);
    router
        .providers
        .get_mut("qwen-fast")
        .unwrap()
        .avg_latency_ms = 100.0;
    router
        .providers
        .get_mut("cf-reliable")
        .unwrap()
        .avg_latency_ms = 120.0;

    for _ in 0..5 {
        router.record_compile_outcome("qwen-fast", false);
        router.record_compile_outcome("cf-reliable", true);
    }
    let escalated = router
        .escalate_after_compile_failure("qwen-fast", 1_000, true)
        .expect("must escalate to healthy alternate");
    assert_eq!(escalated, "cf-reliable");

    let hedge = router
        .plan_hedged_request(1_000, true, 1.5, 500, 30_000)
        .expect("must produce hedge plan with distinct secondary");
    assert_eq!(hedge.primary, "cf-reliable");
    assert_ne!(hedge.hedge_provider, hedge.primary);
    assert!(router.should_fire_hedge("cf-reliable", hedge.soft_timeout_ms, 1.5, 500, 30_000));
    let call_cost = router.estimate_cost_usd("cf-reliable", 2_000, 1_000);
    assert!((call_cost - 0.004).abs() < 1e-12);

    // ── 3. Truncation detection + symbol-anchored patching ──
    assert!(detect_truncated_output("pub fn x() {", Some("stop")));
    assert!(detect_truncated_output("pub fn x() {}", Some("length")));
    let original_dom = "pub struct BoxMetrics { pub w: u32 }\n\npub fn compute_box_width(w: u32) -> u32 {\n    w\n}\n";
    let patched_dom = apply_symbol_patch(
        original_dom,
        "compute_box_width",
        "pub fn compute_box_width(w: u32) -> u32 {\n    w + 8\n}",
    )
    .expect("symbol patch should succeed");
    assert!(patched_dom.contains("pub struct BoxMetrics"));
    assert!(patched_dom.contains("w + 8"));
    assert!(!detect_truncated_output(&patched_dom, Some("stop")));

    // ── 5 & 10. Remote build target resolution, memory sample, integration gate ──
    assert_eq!(resolve_build_target_from(None), BuildExecutionTarget::Local);
    assert_eq!(
        resolve_build_target_from(Some("https://drone.unitbuilds.internal/")),
        BuildExecutionTarget::RemoteDrone {
            endpoint: "https://drone.unitbuilds.internal".to_string()
        }
    );
    let mem = sample_current_process_memory();
    assert!(!mem.target.is_empty());

    std::fs::write(&dom_path, &patched_dom).unwrap();
    std::fs::write(
        &ipc_path,
        "use crate::blink_dom::compute_box_width;\npub fn frame_width(w: u32) -> u32 { compute_box_width(w) }\n",
    )
    .unwrap();
    let gate_ok = run_workspace_integration_gate(tmp.path(), &[dom_path.clone(), ipc_path.clone()]);
    assert!(
        gate_ok.success,
        "integration gate should pass, got: {:?}",
        gate_ok.errors
    );

    // Introduce a cross-module type mismatch and confirm the integration gate catches it.
    std::fs::write(
        &ipc_path,
        "use crate::blink_dom::compute_box_width;\npub fn frame_width(w: u32) -> u32 { compute_box_width(\"bad\") }\n",
    )
    .unwrap();
    let gate_fail = run_workspace_integration_gate(tmp.path(), &[dom_path, ipc_path]);
    assert!(!gate_fail.success, "integration gate must catch mismatch");
    assert!(!gate_fail.errors.is_empty());

    // ── 11. Per-attempt immutable telemetry ledger & derived summaries ──
    let mut ledger = AttemptAuditLedger::new();
    ledger.record(AttemptRecord {
        attempt_id: 1,
        agent_id: "agent-0".to_string(),
        lane_id: "lane-0".to_string(),
        turn_index: 0,
        retry_index: 0,
        provider: "qwen-fast".to_string(),
        model: "qwen3.8-flash".to_string(),
        latency_ms: 8_000,
        input_tokens: 1_000,
        output_tokens: 500,
        cost_usd: 0.002,
        outcome: AttemptOutcome::CompileRejected,
        diagnostic: Some("E0308".to_string()),
    });
    ledger.record(AttemptRecord {
        attempt_id: 2,
        agent_id: "agent-0".to_string(),
        lane_id: "lane-0".to_string(),
        turn_index: 0,
        retry_index: 1,
        provider: "cf-reliable".to_string(),
        model: "llama-3.3-70b".to_string(),
        latency_ms: 12_000,
        input_tokens: 1_200,
        output_tokens: 600,
        cost_usd: call_cost,
        outcome: AttemptOutcome::Landed,
        diagnostic: None,
    });
    ledger.record(AttemptRecord {
        attempt_id: 3,
        agent_id: "agent-2".to_string(),
        lane_id: "lane-2".to_string(),
        turn_index: 0,
        retry_index: 0,
        provider: "cf-reliable".to_string(),
        model: "llama-3.3-70b".to_string(),
        latency_ms: 3_000,
        input_tokens: 400,
        output_tokens: 100,
        cost_usd: 0.001,
        outcome: AttemptOutcome::StreamAbortedConflict,
        diagnostic: Some("compute_box_width".to_string()),
    });
    ledger.record(AttemptRecord {
        attempt_id: 4,
        agent_id: "agent-1".to_string(),
        lane_id: "lane-1".to_string(),
        turn_index: 1,
        retry_index: 0,
        provider: "qwen-fast".to_string(),
        model: "qwen3.8-flash".to_string(),
        latency_ms: 25_000,
        input_tokens: 900,
        output_tokens: 300,
        cost_usd: 0.001,
        outcome: AttemptOutcome::CompileRejected,
        diagnostic: Some("E0425".to_string()),
    });

    let summary = ledger.summarize();
    assert_eq!(summary.total_attempts, 4);
    assert_eq!(summary.retry_attempts, 1);
    assert_eq!(summary.landed_attempts, 1);
    assert_eq!(summary.compile_rejected_attempts, 2);
    assert_eq!(summary.stream_aborted_attempts, 1);
    assert_eq!(summary.total_input_tokens, 3_500);
    assert_eq!(summary.total_output_tokens, 1_500);
    assert!((summary.total_cost_usd - 0.008).abs() < 1e-12);
    assert_eq!(summary.p50_latency_ms, 8_000);
    assert_eq!(summary.p95_latency_ms, 25_000);
    assert_eq!(summary.max_latency_ms, 25_000);
    assert_eq!(
        summary.per_agent_final_status.get("agent-0"),
        Some(&AttemptOutcome::Landed)
    );
    assert_eq!(
        summary.per_agent_final_status.get("agent-1"),
        Some(&AttemptOutcome::CompileRejected)
    );
    assert_eq!(
        summary.per_agent_final_status.get("agent-2"),
        Some(&AttemptOutcome::StreamAbortedConflict)
    );
}
