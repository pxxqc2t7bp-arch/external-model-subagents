//! Process-local lookup, attachment, and retention of harness runs.
use crate::events::{AgentEvent, EventSink, Steering};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A queued instruction for a run.
#[derive(Clone)]
pub struct SteerMsg {
    /// Journal cursor of the queued instruction, if it came from the user.
    pub queued_seq: Option<u64>,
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
    pub turn_id: String,
    /// Zero-based index within the dispatch.
    pub slot: usize,
    /// Original dispatch arguments used for compatibility attachment.
    pub fingerprint: Arc<Value>,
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
                        queued_seq: pending.queued_seq,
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

/// Retained in registration order, newest last. Active runs are never evicted.
#[derive(Default)]
pub struct RunRegistry {
    entries: Mutex<VecDeque<Arc<RunHandle>>>,
}

pub fn registry() -> &'static RunRegistry {
    static REGISTRY: OnceLock<RunRegistry> = OnceLock::new();
    REGISTRY.get_or_init(RunRegistry::default)
}

impl RunRegistry {
    fn entries(&self) -> std::sync::MutexGuard<'_, VecDeque<Arc<RunHandle>>> {
        self.entries.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn list(&self) -> Vec<Arc<RunHandle>> {
        self.entries().iter().rev().cloned().collect()
    }

    pub fn register(&self, handle: Arc<RunHandle>) {
        let mut entries = self.entries();
        entries.push_back(handle);
        let mut excess = entries.len().saturating_sub(32);
        entries.retain(|run| {
            if excess > 0
                && run
                    .finished_at
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .is_some()
            {
                excess -= 1;
                false
            } else {
                true
            }
        });
    }

    pub fn get(&self, id: &str) -> Option<Arc<RunHandle>> {
        self.entries().iter().find(|run| run.call_id == id).cloned()
    }

    pub fn group(&self, id: &str) -> Vec<Arc<RunHandle>> {
        self.entries()
            .iter()
            .filter(|run| run.turn_id == id)
            .cloned()
            .collect()
    }

    pub fn matching_group(&self, fingerprint: &Value) -> Result<Vec<Arc<RunHandle>>, String> {
        let entries = self.entries();
        let mut matches = entries
            .iter()
            .filter(|run| run.fingerprint.as_ref() == fingerprint);
        let Some(first) = matches.next() else {
            return Ok(vec![]);
        };
        let mut group = vec![first.clone()];
        for run in matches {
            if run.turn_id != first.turn_id {
                return Err("conflicting dispatch arguments: specify turn_id or call_id".into());
            }
            group.push(run.clone());
        }
        if fingerprint["targets"]
            .as_array()
            .is_some_and(|targets| targets.len() > group.len())
        {
            group.clear();
        }
        Ok(group)
    }

    pub fn sweep(&self) {
        self.sweep_at(Instant::now());
    }

    pub fn sweep_at(&self, now: Instant) {
        self.entries().retain(|run| {
            run.finished_at
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .is_none_or(|stamp| {
                    now.saturating_duration_since(stamp) <= Duration::from_secs(600)
                })
        });
    }
}
