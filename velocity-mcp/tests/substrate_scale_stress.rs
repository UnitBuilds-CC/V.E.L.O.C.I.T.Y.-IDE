//! Deterministic 100- & 1,000-concurrent-agent substrate stress benchmark.
//!
//! Zero LLM API calls — exercises the REAL `MediatorArena` (`WriteGate`),
//! content-addressed `SiteMap` (`velocity-ide`), `SwarmScheduler`, and OS
//! process memory (`sample_current_process_memory`) under high concurrency
//! across a 707-file simulated repository with both hot-file symbol contention
//! and disjoint symbol parallelism.
//!
//! Run in release mode:
//!   cargo test --release -p velocity_mcp --test substrate_scale_stress -- --nocapture

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Instant;
use tempfile::tempdir;
use velocity_ide::hash_str;
use velocity_ide::site_map::{SiteMap, VcTriple};
use velocity_mcp::automation::build_runner::sample_current_process_memory;
use velocity_mcp::automation::mediator::MediatorArena;
use velocity_mcp::automation::swarm_scheduler::{ScheduledTask, SwarmScheduler, TaskStatus};

const REPO_FILES: usize = 707;
const HOT_FILES: usize = 10;
const OPS_PER_AGENT: usize = 10;
const THREAD_STACK_BYTES: usize = 256 * 1024;

#[derive(Debug)]
struct TierReport {
    agents: usize,
    total_lock_attempts: usize,
    acquired: usize,
    conflicts: usize,
    tasks_completed: usize,
    wall_ms: u64,
    p50_lock_us: u64,
    p95_lock_us: u64,
    p99_lock_us: u64,
    max_lock_us: u64,
    peak_ws_mb: f64,
    peak_priv_mb: f64,
    root_before: u64,
    root_after: u64,
    verify_valid: usize,
    verify_total: usize,
    verify_corrupt: usize,
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (pct * sorted.len()).div_ceil(100).max(1);
    sorted[(rank - 1).min(sorted.len() - 1)]
}

fn run_tier(agents: usize) -> TierReport {
    let tmp = tempdir().expect("create temp workspace");
    let sm = Arc::new(Mutex::new(
        SiteMap::open(tmp.path(), 0).expect("open SiteMap"),
    ));
    let arena = Arc::new(MediatorArena::new());
    let scheduler = Arc::new(Mutex::new(SwarmScheduler::new(2)));

    let t_seed = Instant::now();
    // Seed 707 repo snapshots + 1 task per agent in SwarmScheduler.
    {
        let mut s = sm.lock().unwrap();
        let mut sched = scheduler.lock().unwrap();
        for f in 0..REPO_FILES {
            let rel = format!("src/mod_{f:03}.rs");
            s.put_file_snapshot(
                &rel,
                &[VcTriple {
                    subject_hash: hash_str(&rel),
                    predicate_id: 1,
                    object_hash: hash_str(&format!("seed_content_{f}_v0")),
                }],
            )
            .expect("seed snapshot");
        }
        for id in 0..agents {
            let target_file = format!("src/mod_{:03}.rs", id % REPO_FILES);
            sched.enqueue_task(ScheduledTask {
                id: format!("task-{id}"),
                lane_id: format!("lane-{}", id % 16),
                file_path: PathBuf::from(target_file),
                symbol: Some(format!("sym_{id}")),
                priority: (id % 10) as u32,
                depends_on: Vec::new(),
                status: TaskStatus::Ready,
                assigned_agent: None,
                attempts: 0,
            });
        }
    }
    println!(
        "[{agents} agents] seeded {REPO_FILES} snapshots in {}ms",
        t_seed.elapsed().as_millis()
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());

    let root_before = sm.lock().unwrap().root();
    let barrier = Arc::new(Barrier::new(agents));
    let acquired = Arc::new(AtomicUsize::new(0));
    let conflicts = Arc::new(AtomicUsize::new(0));
    let tasks_completed = Arc::new(AtomicUsize::new(0));
    let peak_ws = Arc::new(AtomicU64::new(0));
    let peak_priv = Arc::new(AtomicU64::new(0));
    let latencies_us: Arc<Mutex<Vec<u64>>> =
        Arc::new(Mutex::new(Vec::with_capacity(agents * OPS_PER_AGENT)));

    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(agents);
    for id in 0..agents {
        let sm = Arc::clone(&sm);
        let arena = Arc::clone(&arena);
        let scheduler = Arc::clone(&scheduler);
        let barrier = Arc::clone(&barrier);
        let acquired = Arc::clone(&acquired);
        let conflicts = Arc::clone(&conflicts);
        let tasks_completed = Arc::clone(&tasks_completed);
        let peak_ws = Arc::clone(&peak_ws);
        let peak_priv = Arc::clone(&peak_priv);
        let latencies_us = Arc::clone(&latencies_us);

        let handle = thread::Builder::new()
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || {
                let agent_id = format!("agent-{id}");
                let preferred_lane = format!("lane-{}", id % 16);
                let mut local_lat = Vec::with_capacity(OPS_PER_AGENT);

                barrier.wait();

                // Pull a task from SwarmScheduler (work-steals when own lane is drained).
                // Bind outside `if let` so the MutexGuard drops before re-locking in Rust 2021.
                let claimed = scheduler
                    .lock()
                    .unwrap()
                    .next_task_for_agent(&agent_id, &preferred_lane);
                if let Some(task) = claimed {
                    scheduler.lock().unwrap().complete_task(&task.id);
                    tasks_completed.fetch_add(1, Ordering::Relaxed);
                }

                // Run OPS_PER_AGENT symbol-level acquire/release ops mixing hot-file
                // contention (first 10 files, 4 shared symbols) with disjoint symbols.
                for op in 0..OPS_PER_AGENT {
                    let is_hot = op % 2 == 0;
                    let file_idx = if is_hot {
                        (id + op) % HOT_FILES
                    } else {
                        (id * 7 + op) % REPO_FILES
                    };
                    let rel = format!("src/mod_{file_idx:03}.rs");
                    let symbol = if is_hot {
                        format!("hot_sym_{}", (id + op) % 4)
                    } else {
                        format!("agent_{id}_fn_{op}")
                    };
                    let path = PathBuf::from(&rel);

                    let op_start = Instant::now();
                    let res = {
                        let s = sm.lock().unwrap();
                        arena.acquire_symbol(
                            path.clone(),
                            symbol,
                            Some(format!("op {op} by {agent_id}")),
                            agent_id.clone(),
                            &s,
                        )
                    };
                    let elapsed = op_start.elapsed().as_micros() as u64;
                    local_lat.push(elapsed);

                    if res.is_ok() {
                        acquired.fetch_add(1, Ordering::Relaxed);
                        arena.release_lock(&path, &agent_id);
                    } else {
                        conflicts.fetch_add(1, Ordering::Relaxed);
                    }
                }

                // Sample OS memory once per thread mid/late burst.
                let mem = sample_current_process_memory();
                peak_ws.fetch_max(mem.working_set_bytes, Ordering::Relaxed);
                peak_priv.fetch_max(mem.private_bytes, Ordering::Relaxed);

                // Commit a unique content-addressed update to prove SiteMap::root() advances.
                if id % 10 == 0 {
                    let rel = format!("src/mod_{:03}.rs", id % REPO_FILES);
                    let mut s = sm.lock().unwrap();
                    s.put_file_snapshot(
                        &rel,
                        &[VcTriple {
                            subject_hash: hash_str(&rel),
                            predicate_id: 1,
                            object_hash: hash_str(&format!("updated_{agents}_{id}_v1")),
                        }],
                    )
                    .expect("update snapshot");
                }

                latencies_us.lock().unwrap().extend(local_lat);
            })
            .expect("spawn agent thread");
        handles.push(handle);
    }

    for h in handles {
        h.join().expect("agent thread panicked");
    }
    let wall_ms = t0.elapsed().as_millis() as u64;

    let end_mem = sample_current_process_memory();
    peak_ws.fetch_max(end_mem.working_set_bytes, Ordering::Relaxed);
    peak_priv.fetch_max(end_mem.private_bytes, Ordering::Relaxed);

    let mut lats = latencies_us.lock().unwrap().clone();
    lats.sort_unstable();

    let (root_after, verify) = {
        let s = sm.lock().unwrap();
        (s.root(), s.verify_detailed())
    };

    assert_eq!(
        arena.gate().locked_files().len(),
        0,
        "all locks must be released cleanly"
    );
    assert_eq!(verify.corrupt, 0, "zero corrupt SiteMap entries allowed");
    assert_eq!(verify.missing, 0, "zero missing SiteMap entries allowed");
    assert_ne!(
        root_before, root_after,
        "content-addressed SiteMap Merkle root must advance when snapshots change"
    );
    assert_eq!(
        tasks_completed.load(Ordering::Relaxed),
        agents,
        "all enqueued SwarmScheduler tasks must complete with zero stranded work"
    );

    TierReport {
        agents,
        total_lock_attempts: agents * OPS_PER_AGENT,
        acquired: acquired.load(Ordering::Relaxed),
        conflicts: conflicts.load(Ordering::Relaxed),
        tasks_completed: tasks_completed.load(Ordering::Relaxed),
        wall_ms,
        p50_lock_us: percentile(&lats, 50),
        p95_lock_us: percentile(&lats, 95),
        p99_lock_us: percentile(&lats, 99),
        max_lock_us: *lats.last().unwrap_or(&0),
        peak_ws_mb: mb(peak_ws.load(Ordering::Relaxed)),
        peak_priv_mb: mb(peak_priv.load(Ordering::Relaxed)),
        root_before,
        root_after,
        verify_valid: verify.valid,
        verify_total: verify.total_entries,
        verify_corrupt: verify.corrupt,
    }
}

#[test]
fn substrate_stress_100_and_1000_concurrent_agents() {
    let idle = sample_current_process_memory();
    println!("=== DETERMINISTIC SUBSTRATE STRESS (ZERO LLM CALLS, {REPO_FILES}-FILE SITEMAP) ===");
    println!(
        "Idle substrate: ws={:.2} MB | private={:.2} MB",
        mb(idle.working_set_bytes),
        mb(idle.private_bytes)
    );

    for tier in [100usize, 1_000usize] {
        let r = run_tier(tier);
        println!(
            "[{} agents] wall={}ms | locks={} ({} acquired, {} conflicts) | tasks={}/{} | lock_us P50={} P95={} P99={} MAX={} | peak_ws={:.2} MB peak_priv={:.2} MB | merkle=0x{:016x}->0x{:016x} ({}/{} valid, {} corrupt)",
            r.agents,
            r.wall_ms,
            r.total_lock_attempts,
            r.acquired,
            r.conflicts,
            r.tasks_completed,
            r.agents,
            r.p50_lock_us,
            r.p95_lock_us,
            r.p99_lock_us,
            r.max_lock_us,
            r.peak_ws_mb,
            r.peak_priv_mb,
            r.root_before,
            r.root_after,
            r.verify_valid,
            r.verify_total,
            r.verify_corrupt
        );
        assert_eq!(r.acquired + r.conflicts, r.total_lock_attempts);
    }
}
