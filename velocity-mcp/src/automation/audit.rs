//! Spine-3 — the causal audit chain (see
//! `docs/MULTINODE_COLLAB_GOVERNANCE_SPEC.md` §3).
//!
//! Velocity keeps two audit stores that today do not talk to each other:
//! the codebase decision trail (`registry::event_store`) and the org verdict
//! trail (`editor::company_org`). The spec's rule is **link by id, never
//! physically merge** — merging would break `is_high_signal` / `file_verdict`,
//! which depend on the current shapes.
//!
//! This module is the *link*: given a governance `request_id` (a
//! `company_org::ActionRequest.id`), it reconstructs "who said what → what the
//! system actually did" by walking the op-log from the ops that directly cite
//! that request (`Op::authorized_by`) out to every op that transitively depends
//! on them (`Op::causal_deps`). That is what lets a second manager see *why*
//! the system did ZYX after the first asked for XYZ — the objective's audit
//! requirement — without either store having to absorb the other.
//!
//! Like the rest of the spine this is a pure function over an [`OpSet`]: it
//! needs no live executor wiring, and it returns ops in a deterministic
//! (`OpId`-sorted) order so two nodes rendering the same log produce the same
//! audit.

use super::oplog::{Op, OpSet};
use super::principal::OpId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Outcome classification for a single LLM / compiler-gate attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttemptOutcome {
    Landed,
    CompileRejected,
    StreamAbortedConflict,
    ProviderError,
    HedgedCancelled,
}

/// Immutable per-attempt telemetry record covering every retry, token count,
/// USD cost, latency, and outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub attempt_id: u64,
    pub agent_id: String,
    pub lane_id: String,
    pub turn_index: u32,
    pub retry_index: u32,
    pub provider: String,
    pub model: String,
    pub latency_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub outcome: AttemptOutcome,
    pub diagnostic: Option<String>,
}

/// Strictly derived summary computed exclusively from recorded [`AttemptRecord`]s.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AttemptTelemetrySummary {
    pub total_attempts: usize,
    pub retry_attempts: usize,
    pub landed_attempts: usize,
    pub compile_rejected_attempts: usize,
    pub stream_aborted_attempts: usize,
    pub provider_error_attempts: usize,
    pub hedged_cancelled_attempts: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cost_usd: f64,
    pub p50_latency_ms: u64,
    pub p95_latency_ms: u64,
    pub max_latency_ms: u64,
    pub per_agent_final_status: BTreeMap<String, AttemptOutcome>,
}

/// Append-only audit ledger for per-attempt orchestration telemetry.
#[derive(Debug, Clone, Default)]
pub struct AttemptAuditLedger {
    records: Vec<AttemptRecord>,
    sink_path: Option<PathBuf>,
}

impl AttemptAuditLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a ledger that streams every recorded [`AttemptRecord`] atomically
    /// as a single JSONL line to `path` so crashes or OOMs never lose receipts.
    pub fn with_jsonl_sink(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        Self {
            records: Vec::new(),
            sink_path: Some(path),
        }
    }

    pub fn record(&mut self, record: AttemptRecord) {
        if let Some(ref path) = self.sink_path {
            match serde_json::to_string(&record) {
                Ok(mut line) => {
                    line.push('\n');
                    match OpenOptions::new().create(true).append(true).open(path) {
                        Ok(mut file) => {
                            if let Err(e) = file.write_all(line.as_bytes()) {
                                log::warn!(
                                    "audit: failed to append attempt record to {}: {e}",
                                    path.display()
                                );
                            }
                        }
                        Err(e) => {
                            log::warn!(
                                "audit: failed to open JSONL sink {}: {e}",
                                path.display()
                            );
                        }
                    }
                }
                Err(e) => {
                    log::warn!("audit: failed to serialize attempt record: {e}");
                }
            }
        }
        self.records.push(record);
    }

    /// Reload a streamed JSONL audit ledger from `path`, preserving `path` as
    /// the active sink for subsequent records.
    pub fn load_jsonl(path: &Path) -> Result<Self, String> {
        let file = fs::File::open(path)
            .map_err(|e| format!("failed to open audit JSONL {}: {e}", path.display()))?;
        let reader = BufReader::new(file);
        let mut records = Vec::new();
        for (idx, line) in reader.lines().enumerate() {
            let line = line
                .map_err(|e| format!("failed to read audit JSONL line {}: {e}", idx + 1))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let rec: AttemptRecord = serde_json::from_str(trimmed)
                .map_err(|e| format!("invalid audit JSONL line {}: {e}", idx + 1))?;
            records.push(rec);
        }
        Ok(Self {
            records,
            sink_path: Some(path.to_path_buf()),
        })
    }

    pub fn records(&self) -> &[AttemptRecord] {
        &self.records
    }

    pub fn summarize(&self) -> AttemptTelemetrySummary {
        let mut summary = AttemptTelemetrySummary {
            total_attempts: self.records.len(),
            ..Default::default()
        };

        let mut latencies: Vec<u64> = Vec::with_capacity(self.records.len());
        for rec in &self.records {
            if rec.retry_index > 0 {
                summary.retry_attempts += 1;
            }
            match rec.outcome {
                AttemptOutcome::Landed => summary.landed_attempts += 1,
                AttemptOutcome::CompileRejected => summary.compile_rejected_attempts += 1,
                AttemptOutcome::StreamAbortedConflict => summary.stream_aborted_attempts += 1,
                AttemptOutcome::ProviderError => summary.provider_error_attempts += 1,
                AttemptOutcome::HedgedCancelled => summary.hedged_cancelled_attempts += 1,
            }
            summary.total_input_tokens += rec.input_tokens;
            summary.total_output_tokens += rec.output_tokens;
            summary.total_cost_usd += rec.cost_usd;
            latencies.push(rec.latency_ms);
            summary
                .per_agent_final_status
                .insert(rec.agent_id.clone(), rec.outcome);
        }

        if !latencies.is_empty() {
            latencies.sort_unstable();
            summary.p50_latency_ms = percentile_nearest_rank(&latencies, 50);
            summary.p95_latency_ms = percentile_nearest_rank(&latencies, 95);
            summary.max_latency_ms = *latencies.last().unwrap_or(&0);
        }

        summary
    }
}

fn percentile_nearest_rank(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (pct * sorted.len()).div_ceil(100).max(1);
    sorted[(rank - 1).min(sorted.len() - 1)]
}

/// Every op a governance request authorized, transitively.
///
/// Seeds are the ops whose `authorized_by` equals `request_id`; from those we
/// follow the *reverse* of `causal_deps` (an op that depends on a caused op is
/// itself caused) to a fixed point. The result is de-duplicated and sorted by
/// `OpId`, so it is stable across permutations of the log (INV-7). Cycle-safe:
/// a malformed `causal_deps` loop cannot cause an infinite walk.
pub fn caused_by(set: &OpSet, request_id: &str) -> Vec<OpId> {
    let ops = set.ops();

    // dep -> [ops that depend on it]; the reverse edges of the causal DAG.
    let mut dependents: HashMap<OpId, Vec<OpId>> = HashMap::new();
    for op in ops {
        for dep in &op.causal_deps {
            dependents
                .entry(dep.clone())
                .or_default()
                .push(op.op_id.clone());
        }
    }

    // Seed from the ops the request directly authorized.
    let mut visited: BTreeSet<OpId> = BTreeSet::new();
    let mut queue: VecDeque<OpId> = VecDeque::new();
    for op in ops {
        if op.authorized_by.as_deref() == Some(request_id) && visited.insert(op.op_id.clone()) {
            queue.push_back(op.op_id.clone());
        }
    }

    // Transitive closure over the reverse edges.
    while let Some(cur) = queue.pop_front() {
        if let Some(children) = dependents.get(&cur) {
            for child in children {
                if visited.insert(child.clone()) {
                    queue.push_back(child.clone());
                }
            }
        }
    }

    visited.into_iter().collect()
}

/// The ops [`caused_by`] a request authorized, resolved to their bodies, in the
/// same deterministic order — the "what was done" half of an engagement record.
///
/// The "who said what" half lives in `company_org` and is joined by the caller
/// via the shared `request_id` (link, do not merge): a caller looks up the
/// `ActionRequest` once and pairs it with this op list to render the trail.
pub fn engagement<'a>(set: &'a OpSet, request_id: &str) -> Vec<&'a Op> {
    let index: HashMap<OpId, &Op> = set.ops().iter().map(|op| (op.op_id.clone(), op)).collect();
    caused_by(set, request_id)
        .iter()
        .filter_map(|id| index.get(id).copied())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::oplog::OpEffect;
    use crate::automation::principal::NodeId;
    use crate::automation::principal::{Principal, VectorClock};
    use crate::registry::event_store::EventOutcome;

    /// Build a bare op carrying only the identity/causation/authorization the
    /// audit walk reads; effect/outcome are inert placeholders.
    fn op(node: &str, counter: u64, deps: &[(&str, u64)], authorized_by: Option<&str>) -> Op {
        Op {
            op_id: OpId::new(NodeId::new(node), counter),
            clock: VectorClock::new(),
            principal: Principal::agent(NodeId::new(node), counter, None, None),
            causal_deps: deps
                .iter()
                .map(|(n, c)| OpId::new(NodeId::new(*n), *c))
                .collect(),
            intent: format!("intent-{}#{}", node, counter),
            effect: OpEffect::Legacy,
            outcome: EventOutcome::Success,
            authorized_by: authorized_by.map(|s| s.to_string()),
        }
    }

    fn set_of(ops: Vec<Op>) -> OpSet {
        let mut s = OpSet::new();
        for o in ops {
            s.push(o);
        }
        s
    }

    #[test]
    fn walks_the_transitive_causal_closure() {
        // R authorizes a1; b1 depends on a1; c1 depends on b1. x1 is unrelated.
        let set = set_of(vec![
            op("a", 1, &[], Some("R")),
            op("b", 1, &[("a", 1)], None),
            op("c", 1, &[("b", 1)], None),
            op("x", 1, &[], None),
        ]);

        let caused = caused_by(&set, "R");
        assert_eq!(
            caused,
            vec![
                OpId::new(NodeId::new("a"), 1),
                OpId::new(NodeId::new("b"), 1),
                OpId::new(NodeId::new("c"), 1),
            ]
        );
        // The unrelated op is not pulled in (INV-7 precision).
        assert!(!caused.contains(&OpId::new(NodeId::new("x"), 1)));
    }

    #[test]
    fn seed_must_be_directly_authorized_not_merely_referenced() {
        // Nothing cites R, so even a connected component yields an empty result.
        let set = set_of(vec![op("a", 1, &[], None), op("b", 1, &[("a", 1)], None)]);
        assert_eq!(caused_by(&set, "R"), vec![]);
    }

    #[test]
    fn only_ops_for_the_named_request_seed() {
        let set = set_of(vec![
            op("a", 1, &[], Some("R1")),
            op("b", 1, &[], Some("R2")),
        ]);
        assert_eq!(caused_by(&set, "R1"), vec![OpId::new(NodeId::new("a"), 1)]);
        assert_eq!(caused_by(&set, "R2"), vec![OpId::new(NodeId::new("b"), 1)]);
    }

    #[test]
    fn is_cycle_safe() {
        // A malformed cycle (a<->b) must terminate and still include both seeds'
        // closure.
        let set = set_of(vec![
            op("a", 1, &[("b", 1)], Some("R")),
            op("b", 1, &[("a", 1)], None),
        ]);
        let caused = caused_by(&set, "R");
        assert_eq!(caused.len(), 2);
        assert!(caused.contains(&OpId::new(NodeId::new("a"), 1)));
        assert!(caused.contains(&OpId::new(NodeId::new("b"), 1)));
    }

    #[test]
    fn result_is_deterministic_across_permutations() {
        let ordered = set_of(vec![
            op("a", 1, &[], Some("R")),
            op("b", 1, &[("a", 1)], None),
            op("c", 1, &[("b", 1)], None),
        ]);
        // Same three ops, inserted in a different arrival order.
        let shuffled = set_of(vec![
            op("c", 1, &[("b", 1)], None),
            op("a", 1, &[], Some("R")),
            op("b", 1, &[("a", 1)], None),
        ]);
        // Output is sorted by OpId, so it does not depend on insertion order.
        assert_eq!(caused_by(&ordered, "R"), caused_by(&shuffled, "R"));
    }

    #[test]
    fn engagement_returns_ops_in_causal_order() {
        let set = set_of(vec![
            op("a", 1, &[], Some("R")),
            op("b", 1, &[("a", 1)], None),
        ]);
        let trail = engagement(&set, "R");
        assert_eq!(trail.len(), 2);
        assert_eq!(trail[0].op_id, OpId::new(NodeId::new("a"), 1));
        assert_eq!(trail[1].op_id, OpId::new(NodeId::new("b"), 1));
        // Bodies are the real ops, so the renderer can read principal + intent.
        assert_eq!(trail[0].intent, "intent-a#1");
        assert_eq!(trail[0].authorized_by.as_deref(), Some("R"));
    }

    fn make_attempt(
        attempt_id: u64,
        agent_id: &str,
        turn_index: u32,
        retry_index: u32,
        latency_ms: u64,
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: f64,
        outcome: AttemptOutcome,
    ) -> AttemptRecord {
        AttemptRecord {
            attempt_id,
            agent_id: agent_id.to_string(),
            lane_id: format!("lane-{agent_id}"),
            turn_index,
            retry_index,
            provider: "cloudflare".to_string(),
            model: "llama-3.3-70b".to_string(),
            latency_ms,
            input_tokens,
            output_tokens,
            cost_usd,
            outcome,
            diagnostic: None,
        }
    }

    #[test]
    fn attempt_ledger_tracks_retries_tokens_cost_and_percentiles() {
        let mut ledger = AttemptAuditLedger::new();
        ledger.record(make_attempt(
            1,
            "agent-0",
            0,
            0,
            10_000,
            1_000,
            500,
            0.002,
            AttemptOutcome::CompileRejected,
        ));
        ledger.record(make_attempt(
            2,
            "agent-0",
            0,
            1,
            12_000,
            1_200,
            600,
            0.003,
            AttemptOutcome::Landed,
        ));
        ledger.record(make_attempt(
            3,
            "agent-1",
            0,
            0,
            20_000,
            800,
            400,
            0.001,
            AttemptOutcome::StreamAbortedConflict,
        ));
        ledger.record(make_attempt(
            4,
            "agent-2",
            0,
            0,
            40_000,
            900,
            300,
            0.004,
            AttemptOutcome::HedgedCancelled,
        ));
        ledger.record(make_attempt(
            5,
            "agent-3",
            0,
            1,
            5_000,
            500,
            200,
            0.001,
            AttemptOutcome::ProviderError,
        ));

        let summary = ledger.summarize();
        assert_eq!(summary.total_attempts, 5);
        assert_eq!(summary.retry_attempts, 2);
        assert_eq!(summary.landed_attempts, 1);
        assert_eq!(summary.compile_rejected_attempts, 1);
        assert_eq!(summary.stream_aborted_attempts, 1);
        assert_eq!(summary.hedged_cancelled_attempts, 1);
        assert_eq!(summary.provider_error_attempts, 1);
        assert_eq!(summary.total_input_tokens, 4_400);
        assert_eq!(summary.total_output_tokens, 2_000);
        assert!((summary.total_cost_usd - 0.011).abs() < 1e-12);
        assert_eq!(summary.p50_latency_ms, 12_000);
        assert_eq!(summary.p95_latency_ms, 40_000);
        assert_eq!(summary.max_latency_ms, 40_000);
    }

    #[test]
    fn attempt_ledger_derives_final_agent_status_strictly_from_last_attempt() {
        let mut ledger = AttemptAuditLedger::new();
        ledger.record(make_attempt(
            1,
            "agent-1",
            0,
            0,
            10_000,
            1_000,
            400,
            0.002,
            AttemptOutcome::Landed,
        ));
        ledger.record(make_attempt(
            2,
            "agent-1",
            1,
            0,
            14_000,
            1_100,
            450,
            0.002,
            AttemptOutcome::CompileRejected,
        ));
        ledger.record(make_attempt(
            3,
            "agent-3",
            0,
            0,
            9_000,
            900,
            300,
            0.001,
            AttemptOutcome::Landed,
        ));

        let summary = ledger.summarize();
        assert_eq!(
            summary.per_agent_final_status.get("agent-1"),
            Some(&AttemptOutcome::CompileRejected)
        );
        assert_eq!(
            summary.per_agent_final_status.get("agent-3"),
            Some(&AttemptOutcome::Landed)
        );
    }

    #[test]
    fn jsonl_sink_streams_and_reloads_with_exact_parity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit").join("attempts.jsonl");
        let mut ledger = AttemptAuditLedger::with_jsonl_sink(path.clone());
        let records = vec![
            make_attempt(1, "agent-0", 0, 0, 1200, 300, 150, 0.001, AttemptOutcome::Landed),
            make_attempt(2, "agent-1", 0, 0, 1500, 320, 180, 0.001, AttemptOutcome::CompileRejected),
            make_attempt(3, "agent-1", 0, 1, 1700, 340, 210, 0.002, AttemptOutcome::Landed),
            make_attempt(4, "agent-2", 1, 0, 900, 250, 120, 0.001, AttemptOutcome::Landed),
            make_attempt(5, "agent-3", 1, 0, 2100, 410, 260, 0.002, AttemptOutcome::ProviderError),
        ];
        for r in &records {
            ledger.record(r.clone());
        }

        let reloaded = AttemptAuditLedger::load_jsonl(&path).expect("reload jsonl ledger");
        assert_eq!(reloaded.records(), ledger.records());
        assert_eq!(reloaded.summarize(), ledger.summarize());
    }
}
