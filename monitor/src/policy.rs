//! These decisions are inert. The host alone owns dispatch and window opening.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Host {
    pub tracks_to_completion: bool,
    pub collects_results: bool,
    pub inline: bool,
    pub desktop: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitMode {
    Synchronous,
    Background,
}

impl Host {
    /// For an existing broker request this only selects how the caller waits.
    /// It must never be used to convert a broker request into a local dispatch.
    pub fn wait_mode(self, explicit: Option<bool>) -> WaitMode {
        if explicit.unwrap_or(self.tracks_to_completion && self.collects_results) {
            WaitMode::Background
        } else {
            WaitMode::Synchronous
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presentation {
    /// Ask the host to reuse its monitor, or open one if absent.
    OpenOrReuse,
    /// No local desktop. Offer an authorized watch command instead.
    Watch,
}

pub struct PanelGate {
    host: Host,
    group: String,
    deadline_ms: u64,
    settled: bool,
}

impl PanelGate {
    /// One gate per registered batch, owned by the host, not by a child agent.
    /// All timestamps use the same monotonic clock.
    pub fn new(host: Host, group: &str, registered_ms: u64, grace_ms: u64) -> Self {
        Self {
            host,
            group: group.into(),
            deadline_ms: registered_ms.saturating_add(grace_ms),
            settled: false,
        }
    }

    /// Call after rendering the first visible progress for THIS batch, never on
    /// capability negotiation, tool input, attach or a numeric heartbeat.
    pub fn presented(&mut self, group: &str, first_visible_seq: u64) {
        if self.host.inline && group == self.group && first_visible_seq > 0 {
            self.settled = true;
        }
    }

    /// Returns a single effect for the lifetime of a batch. A denied window
    /// request, user dismissal or late render must not relaunch the monitor.
    pub fn tick(&mut self, now_ms: u64, in_flight: bool) -> Option<Presentation> {
        if !in_flight {
            self.settled = true;
        }
        if self.settled || (self.host.inline && now_ms < self.deadline_ms) {
            return None;
        }
        self.settled = true;
        Some(if self.host.desktop {
            Presentation::OpenOrReuse
        } else {
            Presentation::Watch
        })
    }
}
