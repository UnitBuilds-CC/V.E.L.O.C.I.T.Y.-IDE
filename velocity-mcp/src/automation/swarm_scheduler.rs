//! Work-stealing swarm scheduler, consecutive-rejection circuit breaker, and
//! non-blocking speculative continuation for multi-agent execution.
//!
//! Built directly from findings of the audited 10-agent × 10-turn
//! Mini-Chromium → Rust run (`166` live LLM calls):
//! - Fastest agent finished in `90.4 s` while the slowest took `275.7 s` (`3.0×`
//!   straggler tail) because idle slots waited on static barriers.
//! - One agent hit `8` consecutive rejected turns in a row with no lane breaker.
//! - Contested agents parked idle for `9.7 s`–`14.8 s` waiting on mediation
//!   instead of continuing on disjoint files/tests.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

/// Default consecutive compiler rejections before a lane circuit breaker trips.
pub const DEFAULT_REJECTION_THRESHOLD: u32 = 2;

/// Lifecycle state of a single scheduled task inside [`SwarmScheduler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStatus {
    Ready,
    InProgress,
    DeferredForMediation { mediation_id: String },
    Completed,
    Failed { diagnostic: String },
}

/// Current operational state of a lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneState {
    Active,
    PausedByBreaker {
        consecutive_rejections: u32,
        reason: String,
    },
    Completed,
}

/// Decision returned by [`RejectionCircuitBreaker::record_rejected`] and
/// [`SwarmScheduler::fail_task`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BreakerAction {
    RetryWithEscalation {
        consecutive_rejections: u32,
    },
    TripAndReplan {
        lane_id: String,
        consecutive_rejections: u32,
        last_diagnostic: String,
    },
}

/// A unit of work tracked by [`SwarmScheduler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTask {
    pub id: String,
    pub lane_id: String,
    pub file_path: PathBuf,
    pub symbol: Option<String>,
    pub priority: u32,
    pub depends_on: Vec<String>,
    pub status: TaskStatus,
    pub assigned_agent: Option<String>,
    pub attempts: u32,
}

#[derive(Debug, Clone, Default)]
struct LaneBreakerEntry {
    consecutive_rejections: u32,
    tripped: bool,
    last_diagnostic: String,
}

/// Per-lane consecutive-rejection circuit breaker that stops wedged agents
/// from burning retry loops without re-planning or escalating.
#[derive(Debug, Clone)]
pub struct RejectionCircuitBreaker {
    threshold: u32,
    lanes: HashMap<String, LaneBreakerEntry>,
}

impl Default for RejectionCircuitBreaker {
    fn default() -> Self {
        Self::new(DEFAULT_REJECTION_THRESHOLD)
    }
}

impl RejectionCircuitBreaker {
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            lanes: HashMap::new(),
        }
    }

    pub fn threshold(&self) -> u32 {
        self.threshold
    }

    pub fn record_landed(&mut self, lane_id: &str) {
        let entry = self.lanes.entry(lane_id.to_string()).or_default();
        entry.consecutive_rejections = 0;
        entry.tripped = false;
        entry.last_diagnostic.clear();
    }

    pub fn record_rejected(&mut self, lane_id: &str, diagnostic: &str) -> BreakerAction {
        let entry = self.lanes.entry(lane_id.to_string()).or_default();
        entry.consecutive_rejections += 1;
        entry.last_diagnostic = diagnostic.to_string();

        if entry.consecutive_rejections >= self.threshold {
            entry.tripped = true;
            BreakerAction::TripAndReplan {
                lane_id: lane_id.to_string(),
                consecutive_rejections: entry.consecutive_rejections,
                last_diagnostic: diagnostic.to_string(),
            }
        } else {
            BreakerAction::RetryWithEscalation {
                consecutive_rejections: entry.consecutive_rejections,
            }
        }
    }

    pub fn is_tripped(&self, lane_id: &str) -> bool {
        self.lanes
            .get(lane_id)
            .map(|entry| entry.tripped)
            .unwrap_or(false)
    }

    pub fn reset_lane(&mut self, lane_id: &str) {
        self.record_landed(lane_id);
    }

    fn entry(&self, lane_id: &str) -> Option<&LaneBreakerEntry> {
        self.lanes.get(lane_id)
    }
}

/// Work-stealing scheduler with dependency checks, per-lane rejection circuit
/// breaking, and non-blocking speculative continuation during mediation.
#[derive(Debug, Clone)]
pub struct SwarmScheduler {
    tasks: BTreeMap<String, ScheduledTask>,
    breaker: RejectionCircuitBreaker,
}

impl Default for SwarmScheduler {
    fn default() -> Self {
        Self::new(DEFAULT_REJECTION_THRESHOLD)
    }
}

impl SwarmScheduler {
    pub fn new(rejection_threshold: u32) -> Self {
        Self {
            tasks: BTreeMap::new(),
            breaker: RejectionCircuitBreaker::new(rejection_threshold),
        }
    }

    pub fn enqueue_task(&mut self, task: ScheduledTask) {
        self.tasks.insert(task.id.clone(), task);
    }

    pub fn breaker(&self) -> &RejectionCircuitBreaker {
        &self.breaker
    }

    pub fn breaker_mut(&mut self) -> &mut RejectionCircuitBreaker {
        &mut self.breaker
    }

    pub fn get_task(&self, task_id: &str) -> Option<&ScheduledTask> {
        self.tasks.get(task_id)
    }

    fn deps_satisfied(&self, task: &ScheduledTask) -> bool {
        task.depends_on.iter().all(|dep_id| {
            matches!(
                self.tasks.get(dep_id).map(|t| &t.status),
                Some(TaskStatus::Completed)
            )
        })
    }

    fn is_dispatchable(&self, task: &ScheduledTask) -> bool {
        task.status == TaskStatus::Ready
            && !self.breaker.is_tripped(&task.lane_id)
            && self.deps_satisfied(task)
    }

    fn claim(&mut self, task_id: &str, agent_id: &str) -> Option<ScheduledTask> {
        let task = self.tasks.get_mut(task_id)?;
        task.status = TaskStatus::InProgress;
        task.assigned_agent = Some(agent_id.to_string());
        task.attempts += 1;
        Some(task.clone())
    }

    /// Return the next ready task for `agent_id`.
    ///
    /// Prefers the highest-priority ready task in `preferred_lane`. If that
    /// lane has no ready tasks, steals the highest-priority ready task from the
    /// active non-tripped lane with the largest ready backlog.
    pub fn next_task_for_agent(
        &mut self,
        agent_id: &str,
        preferred_lane: &str,
    ) -> Option<ScheduledTask> {
        // 1. Preferred lane first.
        let preferred_id = self
            .tasks
            .values()
            .filter(|t| t.lane_id == preferred_lane && self.is_dispatchable(t))
            .max_by(|a, b| a.priority.cmp(&b.priority).then_with(|| b.id.cmp(&a.id)))
            .map(|t| t.id.clone());

        if let Some(id) = preferred_id {
            return self.claim(&id, agent_id);
        }

        // 2. Work-steal from the most backlogged active non-tripped lane.
        let mut ready_counts: HashMap<&str, usize> = HashMap::new();
        for task in self.tasks.values() {
            if self.is_dispatchable(task) {
                *ready_counts.entry(task.lane_id.as_str()).or_insert(0) += 1;
            }
        }

        let steal_id = self
            .tasks
            .values()
            .filter(|t| self.is_dispatchable(t))
            .max_by(|a, b| {
                let ca = ready_counts.get(a.lane_id.as_str()).copied().unwrap_or(0);
                let cb = ready_counts.get(b.lane_id.as_str()).copied().unwrap_or(0);
                ca.cmp(&cb)
                    .then_with(|| a.priority.cmp(&b.priority))
                    .then_with(|| b.id.cmp(&a.id))
            })
            .map(|t| t.id.clone());

        steal_id.and_then(|id| self.claim(&id, agent_id))
    }

    /// Defer a contested task while mediation runs asynchronously and
    /// immediately claim the highest-priority ready disjoint task so the agent
    /// keeps making progress instead of blocking idle.
    pub fn defer_contested_and_speculate(
        &mut self,
        agent_id: &str,
        contested_task_id: &str,
        mediation_id: &str,
    ) -> Option<ScheduledTask> {
        let contested_file = {
            let task = self.tasks.get_mut(contested_task_id)?;
            task.status = TaskStatus::DeferredForMediation {
                mediation_id: mediation_id.to_string(),
            };
            task.assigned_agent = None;
            task.file_path.clone()
        };

        let speculative_id = self
            .tasks
            .values()
            .filter(|t| {
                t.id != contested_task_id
                    && self.is_dispatchable(t)
                    && t.file_path != contested_file
                    && !t.depends_on.iter().any(|dep| dep == contested_task_id)
            })
            .max_by(|a, b| a.priority.cmp(&b.priority).then_with(|| b.id.cmp(&a.id)))
            .map(|t| t.id.clone());

        speculative_id.and_then(|id| self.claim(&id, agent_id))
    }

    /// Transition all tasks awaiting `mediation_id` back to `Ready`.
    pub fn resume_after_mediation(&mut self, mediation_id: &str) -> Vec<String> {
        let mut resumed = Vec::new();
        for task in self.tasks.values_mut() {
            if let TaskStatus::DeferredForMediation { mediation_id: id } = &task.status {
                if id == mediation_id {
                    task.status = TaskStatus::Ready;
                    resumed.push(task.id.clone());
                }
            }
        }
        resumed
    }

    pub fn complete_task(&mut self, task_id: &str) {
        if let Some(task) = self.tasks.get_mut(task_id) {
            let lane_id = task.lane_id.clone();
            task.status = TaskStatus::Completed;
            task.assigned_agent = None;
            self.breaker.record_landed(&lane_id);
        }
    }

    pub fn fail_task(&mut self, task_id: &str, diagnostic: &str) -> BreakerAction {
        let Some(lane_id) = self.tasks.get(task_id).map(|t| t.lane_id.clone()) else {
            return BreakerAction::RetryWithEscalation {
                consecutive_rejections: 0,
            };
        };

        let action = self.breaker.record_rejected(&lane_id, diagnostic);
        if let Some(task) = self.tasks.get_mut(task_id) {
            task.assigned_agent = None;
            match &action {
                BreakerAction::RetryWithEscalation { .. } => {
                    task.status = TaskStatus::Ready;
                }
                BreakerAction::TripAndReplan { .. } => {
                    task.status = TaskStatus::Failed {
                        diagnostic: diagnostic.to_string(),
                    };
                }
            }
        }
        action
    }

    pub fn lane_state(&self, lane_id: &str) -> LaneState {
        if let Some(entry) = self.breaker.entry(lane_id) {
            if entry.tripped {
                return LaneState::PausedByBreaker {
                    consecutive_rejections: entry.consecutive_rejections,
                    reason: entry.last_diagnostic.clone(),
                };
            }
        }

        let mut saw_any = false;
        let mut all_completed = true;
        for task in self.tasks.values().filter(|t| t.lane_id == lane_id) {
            saw_any = true;
            if task.status != TaskStatus::Completed {
                all_completed = false;
                break;
            }
        }

        if saw_any && all_completed {
            LaneState::Completed
        } else {
            LaneState::Active
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn work_steals_from_most_backlogged_straggler_lane() {
        let mut scheduler = SwarmScheduler::new(2);
        scheduler.enqueue_task(make_task("b-1", "lane-b", "src/b1.rs", 10, &[]));
        scheduler.enqueue_task(make_task("c-1", "lane-c", "src/c1.rs", 5, &[]));
        scheduler.enqueue_task(make_task("c-2", "lane-c", "src/c2.rs", 8, &[]));
        scheduler.enqueue_task(make_task("c-3", "lane-c", "src/c3.rs", 2, &[]));

        // lane-a has no tasks, so agent-a steals from lane-c (backlog 3 > backlog 1),
        // picking its highest-priority task (c-2).
        let stolen = scheduler
            .next_task_for_agent("agent-a", "lane-a")
            .expect("should steal from backlogged lane");
        assert_eq!(stolen.id, "c-2");
        assert_eq!(stolen.lane_id, "lane-c");
        assert_eq!(stolen.assigned_agent.as_deref(), Some("agent-a"));
        assert_eq!(stolen.status, TaskStatus::InProgress);
        assert_eq!(stolen.attempts, 1);
    }

    #[test]
    fn circuit_breaker_trips_at_threshold_and_resets_on_landed() {
        let mut scheduler = SwarmScheduler::new(2);
        scheduler.enqueue_task(make_task("t-1", "lane-7", "src/dom.rs", 10, &[]));
        scheduler.enqueue_task(make_task("t-2", "lane-7", "src/dom_ext.rs", 5, &[]));

        let first = scheduler.next_task_for_agent("agent-7", "lane-7").unwrap();
        assert_eq!(first.id, "t-1");

        // First rejection escalates without tripping.
        let action1 = scheduler.fail_task("t-1", "error[E0308]: mismatched types");
        assert_eq!(
            action1,
            BreakerAction::RetryWithEscalation {
                consecutive_rejections: 1
            }
        );
        assert!(!scheduler.breaker().is_tripped("lane-7"));
        assert_eq!(scheduler.get_task("t-1").unwrap().status, TaskStatus::Ready);

        // Second consecutive rejection trips the lane breaker.
        let claimed_again = scheduler.next_task_for_agent("agent-7", "lane-7").unwrap();
        assert_eq!(claimed_again.id, "t-1");
        assert_eq!(claimed_again.attempts, 2);

        let action2 = scheduler.fail_task("t-1", "error[E0425]: unresolved name");
        assert_eq!(
            action2,
            BreakerAction::TripAndReplan {
                lane_id: "lane-7".to_string(),
                consecutive_rejections: 2,
                last_diagnostic: "error[E0425]: unresolved name".to_string(),
            }
        );
        assert_eq!(
            scheduler.lane_state("lane-7"),
            LaneState::PausedByBreaker {
                consecutive_rejections: 2,
                reason: "error[E0425]: unresolved name".to_string(),
            }
        );
        assert!(scheduler.next_task_for_agent("agent-7", "lane-7").is_none());

        // Resetting the lane and completing a task restores active state and zeroes counter.
        scheduler.breaker_mut().reset_lane("lane-7");
        assert_eq!(scheduler.lane_state("lane-7"), LaneState::Active);
        let next = scheduler.next_task_for_agent("agent-7", "lane-7").unwrap();
        assert_eq!(next.id, "t-2");
        scheduler.complete_task("t-2");
        assert!(!scheduler.breaker().is_tripped("lane-7"));
    }

    #[test]
    fn defer_contested_and_speculate_picks_disjoint_task_then_resumes() {
        let mut scheduler = SwarmScheduler::new(2);
        scheduler.enqueue_task(make_task("dom-1", "lane-0", "src/blink_dom.rs", 10, &[]));
        // Same file as contested — must NOT be chosen speculatively.
        scheduler.enqueue_task(make_task("dom-2", "lane-0", "src/blink_dom.rs", 20, &[]));
        // Depends on contested — must NOT be chosen speculatively.
        scheduler.enqueue_task(make_task(
            "dep-1",
            "lane-0",
            "src/layout.rs",
            30,
            &["dom-1"],
        ));
        // Disjoint independent task — MUST be chosen speculatively.
        scheduler.enqueue_task(make_task("util-1", "lane-0", "src/string_util.rs", 5, &[]));

        let initial = scheduler.next_task_for_agent("agent-0", "lane-0").unwrap();
        assert_eq!(initial.id, "dom-2"); // highest priority independent task

        let spec = scheduler
            .defer_contested_and_speculate("agent-0", "dom-1", "med-42")
            .expect("should pick disjoint ready task");
        assert_eq!(spec.id, "util-1");
        assert_eq!(
            scheduler.get_task("dom-1").unwrap().status,
            TaskStatus::DeferredForMediation {
                mediation_id: "med-42".to_string()
            }
        );

        let resumed = scheduler.resume_after_mediation("med-42");
        assert_eq!(resumed, vec!["dom-1".to_string()]);
        assert_eq!(
            scheduler.get_task("dom-1").unwrap().status,
            TaskStatus::Ready
        );
    }

    #[test]
    fn respects_task_dependencies_before_dispatch() {
        let mut scheduler = SwarmScheduler::new(2);
        scheduler.enqueue_task(make_task("step-1", "lane-1", "src/ipc.rs", 1, &[]));
        scheduler.enqueue_task(make_task(
            "step-2",
            "lane-1",
            "src/gpu.rs",
            100,
            &["step-1"],
        ));

        // Even though step-2 has higher priority, step-1 must run first.
        let first = scheduler.next_task_for_agent("agent-1", "lane-1").unwrap();
        assert_eq!(first.id, "step-1");

        // While step-1 is still InProgress, step-2 is blocked.
        assert!(scheduler.next_task_for_agent("agent-2", "lane-1").is_none());

        scheduler.complete_task("step-1");
        let second = scheduler.next_task_for_agent("agent-2", "lane-1").unwrap();
        assert_eq!(second.id, "step-2");
    }
}
