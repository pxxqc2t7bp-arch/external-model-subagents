//! Process-local lookup, attachment, and retention of harness runs.
use crate::events::{AgentEvent, EventSink, Steering};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A queued instruction for a run.
#[derive(Clone)]
pub struct SteerMsg {
    /// User-supplied instruction.
    pub text: String,
    /// Whether delivery should interrupt the current turn.
    pub interrupt: bool,
}

/// The queue and its admission state share a lock so an instruction cannot
/// arrive between the worker's final drain and shutdown.
#[derive(Default)]
pub struct SteerQueue {
    pub(crate) pending: VecDeque<SteerMsg>,
    pub(crate) mode: Option<Steering>,
    pub(crate) closed: bool,
}

/// Registry lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
}

impl RunStatus {
    /// Stable status name used by clients.
    pub fn status_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::TimedOut => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Identity, dispatch arguments, and synchronized state of one target.
pub struct RunHandle {
    /// Journal and artifact identifier.
    pub call_id: String,
    /// Identifier shared by all targets in the dispatch.
    pub group_id: String,
    /// Original dispatch arguments used for attachment.
    pub fingerprint: Value,
    /// Routed harness.
    pub harness: String,
    /// Routed model, if specified.
    pub model: Option<String>,
    /// One-based target label.
    pub label: String,
    pub task: String,
    pub mode: String,
    pub transport: Mutex<String>,
    pub started_epoch_ms: u64,
    /// Advertised steering capability.
    pub steering: Steering,
    /// Whether the active turn supports interruption.
    pub live_interrupt: bool,
    /// Transcript shared with the parser, when recording this target.
    pub events: Option<EventSink>,
    /// Cancellation flag observed by the supervisor.
    pub cancel: Arc<AtomicBool>,
    /// Current lifecycle state.
    pub status: Mutex<RunStatus>,
    /// Pending steering messages in arrival order.
    pub steer: Mutex<SteerQueue>,
    /// Wakes consumers when messages arrive.
    pub steer_cv: Condvar,
    /// Time of transition to a terminal state.
    pub finished_at: Mutex<Option<Instant>>,
    /// Whether the dispatch group has been attached.
    pub claimed: AtomicBool,
}

impl RunHandle {
    /// Enqueue a message and wake a waiting consumer.
    pub fn push_steer(&self, msg: SteerMsg) {
        let mut queue = self.steer.lock().unwrap_or_else(|e| e.into_inner());
        if !queue.closed {
            queue.pending.push_back(msg);
            self.steer_cv.notify_one();
        }
    }
    /// Drain the queue in arrival order.
    pub fn take_steers(&self) -> Vec<SteerMsg> {
        self.steer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .drain(..)
            .collect()
    }

    /// Return unaccepted messages before any instructions received since.
    pub fn restore_steers(&self, messages: Vec<SteerMsg>) {
        let mut queue = self.steer.lock().unwrap_or_else(|e| e.into_inner());
        for message in messages.into_iter().rev() {
            queue.pending.push_front(message);
        }
    }

    pub(crate) fn steering_mode(&self) -> Steering {
        self.steer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mode
            .unwrap_or(self.steering)
    }

    /// Update the capability visible to both concurrent senders and journal readers.
    pub fn set_steering(&self, mode: Steering, transport: &str) {
        let mut queue = self.steer.lock().unwrap_or_else(|e| e.into_inner());
        let mut current = self.transport.lock().unwrap_or_else(|e| e.into_inner());
        if queue.mode.unwrap_or(self.steering) != mode || *current != transport {
            transport.clone_into(&mut current);
            queue.mode = Some(mode);
            if let Some(events) = &self.events {
                events.emit(AgentEvent::Transport {
                    steering: mode,
                    transport: transport.into(),
                });
            }
        }
    }

    /// A streaming CLI is about to receive EOF. Claim its last accepted inputs.
    pub(crate) fn close_steering(&self) -> Vec<SteerMsg> {
        let mut queue = self.steer.lock().unwrap_or_else(|e| e.into_inner());
        queue.closed = true;
        queue.pending.drain(..).collect()
    }

    /// Continue on the next turn when work is queued, otherwise stop accepting input.
    pub(crate) fn next_steers(&self) -> Vec<SteerMsg> {
        let mut queue = self.steer.lock().unwrap_or_else(|e| e.into_inner());
        if queue.pending.is_empty() {
            queue.closed = true;
        }
        queue.pending.drain(..).collect()
    }
    /// Update the status and terminal timestamp together.
    pub fn set_status(&self, s: RunStatus) {
        self.update_status(s, None);
    }

    pub(crate) fn update_status(&self, s: RunStatus, final_event: Option<AgentEvent>) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        // The app holds the same status lock while queuing and recording a steer.
        // No accepted instruction can appear after the terminal event.
        if s != RunStatus::Running {
            for pending in self.close_steering() {
                if let Some(events) = &self.events {
                    events.emit(AgentEvent::Steer {
                        text: pending.text,
                        delivery: "undelivered".into(),
                    });
                }
            }
        }
        if let (Some(sink), Some(event)) = (&self.events, final_event) {
            sink.emit(event);
        }
        *self.finished_at.lock().unwrap_or_else(|e| e.into_inner()) =
            (s != RunStatus::Running).then(Instant::now);
        *status = s;
    }
}

#[derive(Default)]
struct Entries {
    runs: HashMap<String, Arc<RunHandle>>,
    groups: HashMap<String, Vec<String>>,
    order: VecDeque<String>,
}

impl Entries {
    fn remove(&mut self, id: &str) {
        let Some(h) = self.runs.remove(id) else {
            return;
        };
        self.order.retain(|entry| entry != id);
        let members = self.groups.get_mut(&h.group_id).unwrap();
        members.retain(|entry| entry != id);
        if members.is_empty() {
            self.groups.remove(&h.group_id);
        }
    }
    fn group(&self, id: &str) -> Vec<Arc<RunHandle>> {
        self.groups
            .get(id)
            .into_iter()
            .flatten()
            .map(|id| self.runs[id].clone())
            .collect()
    }
}

/// Registry with atomic updates across the run and group indexes.
#[derive(Default)]
pub struct RunRegistry {
    entries: Mutex<Entries>,
}

/// Shared registry used by dispatch workers.
pub fn registry() -> &'static RunRegistry {
    static REGISTRY: OnceLock<RunRegistry> = OnceLock::new();
    REGISTRY.get_or_init(RunRegistry::default)
}

impl RunRegistry {
    pub fn list(&self) -> Vec<Arc<RunHandle>> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .order
            .iter()
            .rev()
            .map(|id| entries.runs[id].clone())
            .collect()
    }

    /// Register a target under its dispatch group.
    pub fn register(&self, h: Arc<RunHandle>) {
        self.register_group(std::iter::once(h));
    }

    /// Publish the entire group before any of its workers can start.
    pub(crate) fn register_group(&self, handles: impl IntoIterator<Item = Arc<RunHandle>>) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for h in handles {
            entries.remove(&h.call_id);
            entries
                .groups
                .entry(h.group_id.clone())
                .or_default()
                .push(h.call_id.clone());
            entries.order.push_back(h.call_id.clone());
            entries.runs.insert(h.call_id.clone(), h);
        }
        while entries.runs.len() > 32 {
            let Some(oldest) = entries
                .order
                .iter()
                .find(|id| {
                    *entries.runs[*id]
                        .status
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        != RunStatus::Running
                })
                .cloned()
            else {
                break;
            };
            entries.remove(&oldest);
        }
    }
    /// Look up one target by call ID.
    pub fn get(&self, id: &str) -> Option<Arc<RunHandle>> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runs
            .get(id)
            .cloned()
    }
    /// Return retained targets in dispatch order.
    pub fn group(&self, id: &str) -> Vec<Arc<RunHandle>> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .group(id)
    }
    /// Attach once to the newest matching unclaimed group.
    pub fn claim_group(&self, fingerprint: &Value) -> Option<(String, Vec<Arc<RunHandle>>)> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for id in entries.order.iter().rev() {
            let h = &entries.runs[id];
            if &h.fingerprint == fingerprint && !h.claimed.load(Ordering::Relaxed) {
                let members = entries.group(&h.group_id);
                if members.iter().any(|m| m.claimed.load(Ordering::Relaxed)) {
                    continue;
                }
                for m in &members {
                    m.claimed.store(true, Ordering::Relaxed);
                }
                return Some((h.group_id.clone(), members));
            }
        }
        None
    }
    /// Evict expired terminal runs.
    pub fn sweep(&self) {
        self.sweep_at(Instant::now());
    }
    /// Apply the ten-minute retention period against a supplied instant.
    pub fn sweep_at(&self, now: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for id in entries.order.clone() {
            let stamp = *entries.runs[&id]
                .finished_at
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if stamp.is_some_and(|t| now.saturating_duration_since(t) > Duration::from_secs(600)) {
                entries.remove(&id);
            }
        }
    }
}
