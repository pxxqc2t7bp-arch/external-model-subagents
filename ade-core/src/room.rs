use crate::store::{AdeStore, VersionedEnvelope};
use crate::workflow::{json_items, optional_str, optional_u32, required_str, required_u64};
use crate::{
    json_string_vec, now_ms, sha256_hex, AdeError, AdeErrorKind, AdeResult, EvidenceCard,
    SessionBinding,
};
use serde_json::{json, Value};

const MAX_HOPS: u32 = 2;
const MAX_WAKEUPS: u32 = 4;
const SOFT_TOKEN_BUDGET: u64 = 16_384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticipantMode {
    ManagedRole,
    AttachedSession,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub role: String,
    pub harness: String,
    pub model: Option<String>,
    pub mode: ParticipantMode,
    pub session: SessionBinding,
    pub last_seen_seq: u64,
}

impl Participant {
    fn to_json(&self) -> Value {
        json!({
            "role": self.role, "harness": self.harness, "model": self.model,
            "mode": match self.mode {
                ParticipantMode::ManagedRole => "managed_role",
                ParticipantMode::AttachedSession => "attached_session",
            },
            "session": self.session.to_json(), "last_seen_seq": self.last_seen_seq,
        })
    }

    fn from_json(value: &Value) -> AdeResult<Self> {
        Ok(Self {
            role: normalize_role(required_str(value, "role")?)?,
            harness: required_str(value, "harness")?.to_owned(),
            model: optional_str(value, "model")?,
            mode: match required_str(value, "mode")? {
                "managed_role" => ParticipantMode::ManagedRole,
                "attached_session" => ParticipantMode::AttachedSession,
                mode => return Err(invalid(format!("unknown participant mode: {mode}"))),
            },
            session: SessionBinding::from_json(&value["session"]),
            last_seen_seq: required_u64(value, "last_seen_seq")?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CausationBudget {
    pub root_msg_id: String,
    pub max_hops: u32,
    pub used_hops: u32,
    pub max_total_wakeups: u32,
    pub used_wakeups: u32,
    pub soft_token_budget: u64,
    pub used_tokens: u64,
    pub woken_roles: Vec<String>,
    pub allow_broadcast_all: bool,
}

impl Default for CausationBudget {
    fn default() -> Self {
        Self {
            root_msg_id: String::new(),
            max_hops: MAX_HOPS,
            used_hops: 0,
            max_total_wakeups: MAX_WAKEUPS,
            used_wakeups: 0,
            soft_token_budget: SOFT_TOKEN_BUDGET,
            used_tokens: 0,
            woken_roles: Vec::new(),
            allow_broadcast_all: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffToken {
    pub token: String,
    pub root_msg_id: String,
    pub issued_to_role: String,
    pub hop: u32,
    pub used: bool,
    pub issued_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SenderKind {
    Human,
    Agent,
    System,
}

impl SenderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
            Self::System => "system",
        }
    }

    pub fn parse(raw: &str) -> AdeResult<Self> {
        match raw {
            "human" => Ok(Self::Human),
            "agent" => Ok(Self::Agent),
            "system" => Ok(Self::System),
            _ => Err(invalid(format!("unknown sender kind: {raw}"))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomEvent {
    pub seq: u64,
    pub msg_id: String,
    pub client_msg_id: Option<String>,
    pub root_msg_id: String,
    pub sender: String,
    pub sender_kind: SenderKind,
    pub content: String,
    pub suggested_mentions: Vec<String>,
    pub timestamp_ms: u64,
}

impl RoomEvent {
    pub fn to_json(&self) -> Value {
        json!({
            "seq": self.seq, "msg_id": self.msg_id, "client_msg_id": self.client_msg_id,
            "root_msg_id": self.root_msg_id, "sender": self.sender, "sender_kind": self.sender_kind.as_str(),
            "content": self.content, "suggested_mentions": self.suggested_mentions, "timestamp_ms": self.timestamp_ms,
        })
    }

    pub fn from_json(value: &Value) -> AdeResult<Self> {
        Ok(Self {
            seq: required_u64(value, "seq")?,
            msg_id: required_str(value, "msg_id")?.to_owned(),
            client_msg_id: optional_str(value, "client_msg_id")?,
            root_msg_id: required_str(value, "root_msg_id")?.to_owned(),
            sender: required_str(value, "sender")?.to_owned(),
            sender_kind: SenderKind::parse(required_str(value, "sender_kind")?)?,
            content: required_str(value, "content")?.to_owned(),
            suggested_mentions: json_string_vec(value.get("suggested_mentions")),
            timestamp_ms: required_u64(value, "timestamp_ms")?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeupDirective {
    pub role: String,
    pub harness: String,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub session_epoch: u64,
    pub run_token: String,
    pub root_msg_id: String,
    pub incremental_from_seq: u64,
}

#[derive(Clone, Debug)]
pub struct RoomState {
    pub room_id: String,
    pub default_role: String,
    pub participants: Vec<Participant>,
    store: Option<AdeStore>,
}

impl RoomState {
    pub fn bootstrap_from_harnesses(
        room_id: &str,
        available_harnesses: &[String],
    ) -> AdeResult<Self> {
        if room_id.trim().is_empty() {
            return Err(invalid("room ID must be non-empty"));
        }
        let mut harnesses = Vec::new();
        for harness in available_harnesses {
            let harness = harness.trim();
            if !harness.is_empty() && !harnesses.contains(&harness) {
                harnesses.push(harness);
            }
        }
        if harnesses.is_empty() {
            return Err(invalid("at least one harness is required"));
        }
        let roles = if harnesses.len() == 1 {
            &["agent"][..]
        } else {
            &["lead", "reviewer", "coder"][..]
        };
        let participants: Vec<_> = harnesses
            .into_iter()
            .enumerate()
            .map(|(index, harness)| Participant {
                role: roles
                    .get(index)
                    .map_or_else(|| format!("agent-{}", index + 1), |role| (*role).into()),
                harness: harness.to_owned(),
                model: None,
                mode: ParticipantMode::ManagedRole,
                session: SessionBinding::default(),
                last_seen_seq: 0,
            })
            .collect();
        Ok(Self {
            room_id: room_id.to_owned(),
            default_role: participants[0].role.clone(),
            participants,
            store: None,
        })
    }

    /// Read the latest saved roster and attach to the room's history and handoff state.
    pub fn open(
        store: &AdeStore,
        room_id: &str,
        available_harnesses: &[String],
    ) -> AdeResult<Self> {
        let payload = store
            .read_versioned(&Self::roster_file(room_id))?
            .map(|envelope| envelope.payload);
        Self::load_roster(
            store,
            room_id,
            available_harnesses,
            payload.unwrap_or(Value::Null),
        )
    }

    /// Persist roster changes atomically. The callback only changes bindings and read cursors.
    pub fn update_sessions(
        store: &AdeStore,
        room_id: &str,
        available_harnesses: &[String],
        expected_rev: Option<u64>,
        request_id: Option<&str>,
        change: impl FnOnce(&mut Self) -> AdeResult<()>,
    ) -> AdeResult<VersionedEnvelope> {
        store.cas_update(&Self::roster_file(room_id), expected_rev, request_id, |payload| {
            let mut room = Self::load_roster(store, room_id, available_harnesses, payload)?;
            change(&mut room)?;
            Ok(json!({
                "default_role": room.default_role,
                "participants": room.participants.iter().map(Participant::to_json).collect::<Vec<_>>(),
            }))
        })
    }

    fn load_roster(
        store: &AdeStore,
        room_id: &str,
        available_harnesses: &[String],
        payload: Value,
    ) -> AdeResult<Self> {
        let mut room = if payload.is_null() {
            Self::bootstrap_from_harnesses(room_id, available_harnesses)?
        } else {
            Self {
                room_id: room_id.to_owned(),
                default_role: required_str(&payload, "default_role")?.to_owned(),
                participants: json_items(&payload, "participants", Participant::from_json)?,
                store: None,
            }
        };
        room.store = Some(store.clone());
        Ok(room)
    }

    pub fn post_human_message(
        &mut self,
        store: &AdeStore,
        content: &str,
        client_msg_id: Option<&str>,
        allow_broadcast_all: bool,
    ) -> AdeResult<(RoomEvent, Vec<WakeupDirective>)> {
        self.check_store(store)?;
        let mentions = mentions(content);
        let broadcast = mentions.iter().any(|role| role == "all");
        if broadcast && !allow_broadcast_all {
            return Err(AdeError::new(
                AdeErrorKind::Forbidden,
                "@all requires explicit confirmation",
            ));
        }
        let mut targets = self.roster_mentions(&mentions);
        if broadcast {
            targets = self
                .participants
                .iter()
                .map(|participant| participant.role.clone())
                .collect();
        } else if targets.is_empty() {
            targets.push(self.default_role.clone());
        }
        let (_, value, _) = store.append_jsonl(&self.event_file(), client_msg_id, |seq| {
            let msg_id = format!("msg-{seq}");
            let event = RoomEvent {
                seq,
                root_msg_id: msg_id.clone(),
                msg_id,
                client_msg_id: None,
                sender: "human".into(),
                sender_kind: SenderKind::Human,
                content: content.to_owned(),
                suggested_mentions: self.roster_mentions(&mentions),
                timestamp_ms: now_ms(),
            };
            let mut value = event.to_json();
            value["wake_roles"] = json!(targets);
            value["allow_broadcast_all"] = json!(allow_broadcast_all);
            value
        })?;
        let event = RoomEvent::from_json(&value)?;
        let mut directives = Vec::new();
        let decisions = self.causation_file(&event.root_msg_id);
        store.cas_update(&decisions, None, Some("initial-wakeups"), |payload| {
            let mut state = Causation {
                budget: CausationBudget {
                    root_msg_id: event.root_msg_id.clone(),
                    allow_broadcast_all: value["allow_broadcast_all"]
                        .as_bool()
                        .ok_or_else(|| invalid("missing broadcast consent"))?,
                    ..CausationBudget::default()
                },
                tokens: Vec::new(),
            };
            for role in json_string_vec(value.get("wake_roles"))
                .iter()
                .take(MAX_WAKEUPS as usize)
            {
                let participant = self.participant(role)?;
                directives.push(state.issue(participant, 0, random_token()?));
            }
            if !payload.is_null() {
                return Err(AdeError::new(
                    AdeErrorKind::Conflict,
                    "initial wakeups already recorded",
                ));
            }
            Ok(state.to_json())
        })?;
        self.store = Some(store.clone());
        Ok((event, directives))
    }

    pub fn post_agent_message(
        &mut self,
        store: &AdeStore,
        from_role: &str,
        root_msg_id: &str,
        content: &str,
        tokens_used: u64,
    ) -> AdeResult<RoomEvent> {
        self.check_store(store)?;
        let from_role = normalize_role(from_role)?;
        self.participant(&from_role)?;
        let decisions = self.causation_file(root_msg_id);
        store.cas_update(&decisions, None, None, |payload| {
            let mut state = Causation::from_json(&payload)?;
            // Reserve the charge before publishing the message so a failed append cannot bypass the budget.
            state.budget.used_tokens = state.budget.used_tokens.saturating_add(tokens_used);
            Ok(state.to_json())
        })?;
        let (_, value, _) = store.append_jsonl(&self.event_file(), None, |seq| {
            RoomEvent {
                seq,
                msg_id: format!("msg-{seq}"),
                client_msg_id: None,
                root_msg_id: root_msg_id.to_owned(),
                sender: from_role,
                sender_kind: SenderKind::Agent,
                content: content.to_owned(),
                suggested_mentions: self.roster_mentions(&mentions(content)),
                timestamp_ms: now_ms(),
            }
            .to_json()
        })?;
        self.store = Some(store.clone());
        RoomEvent::from_json(&value)
    }

    pub fn request_structured_handoff(
        &mut self,
        run_token: &str,
        from_role: &str,
        to_role: &str,
    ) -> AdeResult<WakeupDirective> {
        let from_role = normalize_role(from_role)?;
        let (root, _) = run_token.split_once('.').ok_or_else(token_error)?;
        let store = self.store.as_ref().ok_or_else(token_error)?;
        let mut directive = Err(token_error());
        store.cas_update(&self.causation_file(root), None, None, |payload| {
            let mut state = Causation::from_json(&payload).map_err(|error| {
                if error.kind == AdeErrorKind::NotFound {
                    token_error()
                } else {
                    error
                }
            })?;
            let token = state
                .tokens
                .iter_mut()
                .find(|token| {
                    token.token == run_token && !token.used && token.issued_to_role == from_role
                })
                .ok_or_else(token_error)?;
            token.used = true;
            let hop = token.hop + 1;
            // Persist consumption even when the requested recipient or budget rejects the handoff.
            directive = self.handoff(&mut state, to_role, hop);
            Ok(state.to_json())
        })?;
        directive
    }

    fn handoff(
        &self,
        state: &mut Causation,
        to_role: &str,
        hop: u32,
    ) -> AdeResult<WakeupDirective> {
        let to_role = normalize_role(to_role)?;
        let participant = self.participant(&to_role)?;
        let budget = &state.budget;
        if budget.woken_roles.contains(&to_role)
            || budget.used_hops >= budget.max_hops
            || budget.used_wakeups >= budget.max_total_wakeups
            || budget.used_tokens >= budget.soft_token_budget
            || hop > budget.max_hops
        {
            return Err(AdeError::new(
                AdeErrorKind::BudgetExceeded,
                "handoff exceeds the wakeup budget or repeats a recipient",
            ));
        }
        let nonce = random_token()?;
        state.budget.used_hops += 1;
        Ok(state.issue(participant, hop, nonce))
    }

    pub fn bind_role_session(&mut self, role: &str, session_id: String) -> AdeResult<()> {
        let participant = self.participant_mut(&normalize_role(role)?)?;
        bind_session(
            participant,
            session_id,
            participant.mode == ParticipantMode::AttachedSession,
            false,
        )
    }

    pub fn attach_external_session(
        &mut self,
        role: &str,
        harness: String,
        model: Option<String>,
        session_id: String,
    ) -> AdeResult<()> {
        let role = normalize_role(role)?;
        if harness.trim().is_empty() {
            return Err(invalid("harness must be non-empty"));
        }
        if let Some(participant) = self
            .participants
            .iter_mut()
            .find(|entry| entry.role == role)
        {
            let route_changed = participant.harness != harness || participant.model != model;
            bind_session(participant, session_id, true, route_changed)?;
            participant.harness = harness;
            participant.model = model;
            participant.mode = ParticipantMode::AttachedSession;
        } else {
            let mut session = SessionBinding::default();
            session.bind(session_id, true)?;
            session.session_epoch = 1;
            self.participants.push(Participant {
                role,
                harness,
                model,
                mode: ParticipantMode::AttachedSession,
                session,
                last_seen_seq: 0,
            });
        }
        Ok(())
    }

    pub fn clear_role_session(&mut self, role: &str, now: u64) -> AdeResult<u64> {
        let participant = self.participant_mut(&normalize_role(role)?)?;
        Ok(clear_session(participant, now))
    }

    pub fn clear_all_sessions(&mut self, now: u64) {
        for participant in &mut self.participants {
            clear_session(participant, now);
        }
    }

    pub fn select_messages_for_role(
        &self,
        events: &[RoomEvent],
        role: &str,
        max_history: usize,
    ) -> Vec<RoomEvent> {
        let Ok(participant) = normalize_role(role).and_then(|role| self.participant(&role)) else {
            return Vec::new();
        };
        if participant.session.bound_session_id.is_some() {
            events
                .iter()
                .filter(|event| event.seq > participant.last_seen_seq)
                .cloned()
                .collect()
        } else {
            events[events.len().saturating_sub(max_history)..].to_vec()
        }
    }

    pub fn mark_role_seen(&mut self, role: &str, seq: u64) {
        if let Ok(participant) = normalize_role(role).and_then(|role| self.participant_mut(&role)) {
            participant.last_seen_seq = participant.last_seen_seq.max(seq);
        }
    }

    pub fn read_events(&self, store: &AdeStore, since_seq: u64) -> AdeResult<Vec<RoomEvent>> {
        self.check_store(store)?;
        store
            .read_jsonl_resilient(&self.event_file(), since_seq)?
            .iter()
            .map(RoomEvent::from_json)
            .collect()
    }

    fn participant(&self, role: &str) -> AdeResult<&Participant> {
        self.participants
            .iter()
            .find(|participant| participant.role == role)
            .ok_or_else(|| unknown_role(role))
    }

    fn participant_mut(&mut self, role: &str) -> AdeResult<&mut Participant> {
        self.participants
            .iter_mut()
            .find(|participant| participant.role == role)
            .ok_or_else(|| unknown_role(role))
    }

    fn roster_mentions(&self, mentions: &[String]) -> Vec<String> {
        mentions
            .iter()
            .filter(|role| {
                self.participants
                    .iter()
                    .any(|participant| participant.role == **role)
            })
            .cloned()
            .collect()
    }

    fn check_store(&self, store: &AdeStore) -> AdeResult<()> {
        if self
            .store
            .as_ref()
            .is_some_and(|current| current.ade_dir != store.ade_dir)
        {
            return Err(AdeError::new(
                AdeErrorKind::Conflict,
                "room is already attached to another store",
            ));
        }
        Ok(())
    }

    fn roster_file(room_id: &str) -> String {
        format!("room-{}-roster.json", sha256_hex(room_id.as_bytes()))
    }

    fn event_file(&self) -> String {
        format!("room-{}.jsonl", sha256_hex(self.room_id.as_bytes()))
    }

    fn causation_file(&self, root: &str) -> String {
        format!(
            "room-{}-{}.json",
            sha256_hex(self.room_id.as_bytes()),
            sha256_hex(root.as_bytes())
        )
    }
}

struct Causation {
    budget: CausationBudget,
    tokens: Vec<HandoffToken>,
}

impl Causation {
    fn issue(&mut self, participant: &Participant, hop: u32, nonce: String) -> WakeupDirective {
        let root = &self.budget.root_msg_id;
        let run_token = format!("{root}.{nonce}");
        self.tokens.push(HandoffToken {
            token: run_token.clone(),
            root_msg_id: root.clone(),
            issued_to_role: participant.role.clone(),
            hop,
            used: false,
            issued_at_ms: now_ms(),
        });
        self.budget.used_wakeups += 1;
        self.budget.woken_roles.push(participant.role.clone());
        WakeupDirective {
            role: participant.role.clone(),
            harness: participant.harness.clone(),
            model: participant.model.clone(),
            session_id: participant.session.bound_session_id.clone(),
            session_epoch: participant.session.session_epoch,
            run_token,
            root_msg_id: root.clone(),
            incremental_from_seq: participant
                .session
                .bound_session_id
                .as_ref()
                .map_or(0, |_| participant.last_seen_seq),
        }
    }

    fn to_json(&self) -> Value {
        let budget = &self.budget;
        json!({
            "root_msg_id": budget.root_msg_id, "max_hops": budget.max_hops, "used_hops": budget.used_hops,
            "max_total_wakeups": budget.max_total_wakeups, "used_wakeups": budget.used_wakeups,
            "soft_token_budget": budget.soft_token_budget, "used_tokens": budget.used_tokens,
            "woken_roles": budget.woken_roles, "allow_broadcast_all": budget.allow_broadcast_all,
            "tokens": self.tokens.iter().map(|token| json!({
                "token": token.token, "root_msg_id": token.root_msg_id, "issued_to_role": token.issued_to_role,
                "hop": token.hop, "used": token.used, "issued_at_ms": token.issued_at_ms,
            })).collect::<Vec<_>>(),
        })
    }

    fn from_json(value: &Value) -> AdeResult<Self> {
        if value.is_null() {
            return Err(AdeError::new(
                AdeErrorKind::NotFound,
                "unknown root message",
            ));
        }
        let tokens = json_items(value, "tokens", |token| {
            Ok(HandoffToken {
                token: required_str(token, "token")?.to_owned(),
                root_msg_id: required_str(token, "root_msg_id")?.to_owned(),
                issued_to_role: required_str(token, "issued_to_role")?.to_owned(),
                hop: required_counter(token, "hop")?,
                used: required_bool(token, "used")?,
                issued_at_ms: required_u64(token, "issued_at_ms")?,
            })
        })?;
        Ok(Self {
            budget: CausationBudget {
                root_msg_id: required_str(value, "root_msg_id")?.to_owned(),
                max_hops: required_counter(value, "max_hops")?,
                used_hops: required_counter(value, "used_hops")?,
                max_total_wakeups: required_counter(value, "max_total_wakeups")?,
                used_wakeups: required_counter(value, "used_wakeups")?,
                soft_token_budget: required_u64(value, "soft_token_budget")?,
                used_tokens: required_u64(value, "used_tokens")?,
                woken_roles: json_string_vec(value.get("woken_roles")),
                allow_broadcast_all: required_bool(value, "allow_broadcast_all")?,
            },
            tokens,
        })
    }
}

fn required_counter(value: &Value, field: &str) -> AdeResult<u32> {
    optional_u32(value, field)?.ok_or_else(|| invalid(format!("missing counter {field}")))
}

fn required_bool(value: &Value, field: &str) -> AdeResult<bool> {
    value[field]
        .as_bool()
        .ok_or_else(|| invalid(format!("expected boolean field {field}")))
}

fn bind_session(
    participant: &mut Participant,
    id: String,
    external: bool,
    route_changed: bool,
) -> AdeResult<()> {
    let mut session = participant.session.clone();
    session.bind(id, external)?;
    if route_changed
        || session.bound_session_id != participant.session.bound_session_id
        || session.attached_external != participant.session.attached_external
    {
        session.session_epoch = session
            .session_epoch
            .checked_add(1)
            .ok_or_else(|| AdeError::new(AdeErrorKind::Conflict, "session epoch exhausted"))?;
        participant.last_seen_seq = 0;
    }
    participant.session = session;
    Ok(())
}

fn clear_session(participant: &mut Participant, now: u64) -> u64 {
    participant.session.clear(now);
    participant.last_seen_seq = 0;
    participant.session.session_epoch
}

fn invalid(message: impl Into<String>) -> AdeError {
    AdeError::new(AdeErrorKind::InvalidInput, message)
}

fn unknown_role(role: &str) -> AdeError {
    AdeError::new(AdeErrorKind::NotFound, format!("unknown room role: {role}"))
}

fn token_error() -> AdeError {
    AdeError::new(
        AdeErrorKind::Forbidden,
        "invalid, consumed, or mismatched run token",
    )
}

fn role_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn normalize_role(raw: &str) -> AdeResult<String> {
    let raw = raw.trim();
    let role = raw.strip_prefix('@').unwrap_or(raw);
    if role.is_empty() || !role.bytes().all(role_byte) || role.eq_ignore_ascii_case("all") {
        return Err(invalid(format!("invalid participant role: {raw}")));
    }
    Ok(role.to_ascii_lowercase())
}

fn mentions(content: &str) -> Vec<String> {
    let bytes = content.as_bytes();
    let mut roles = Vec::new();
    for (index, _) in content.match_indices('@') {
        if index > 0 && (role_byte(bytes[index - 1]) || bytes[index - 1] == b'@') {
            continue;
        }
        let rest = &content[index + 1..];
        let len = rest.bytes().take_while(|&byte| role_byte(byte)).count();
        if len > 0 {
            let role = rest[..len].to_ascii_lowercase();
            if !roles.contains(&role) {
                roles.push(role);
            }
        }
    }
    roles
}

fn random_token() -> AdeResult<String> {
    let mut entropy = [0u8; 16];
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut entropy))
            .map_err(|error| {
                AdeError::new(
                    AdeErrorKind::Io,
                    format!("cannot create run token: {error}"),
                )
            })?;
    }
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptGenRandom(
                handle: *mut std::ffi::c_void,
                buffer: *mut u8,
                len: u32,
                flags: u32,
            ) -> i32;
        }
        let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), entropy.as_mut_ptr(), 16, 2) };
        if status < 0 {
            return Err(AdeError::new(
                AdeErrorKind::Io,
                format!("cannot create run token: {status:#x}"),
            ));
        }
    }
    #[cfg(not(any(unix, windows)))]
    return Err(AdeError::new(
        AdeErrorKind::Io,
        "system randomness is unavailable",
    ));
    #[cfg(any(unix, windows))]
    Ok(sha256_hex(&entropy)[..32].to_owned())
}

pub fn build_blind_review_prompt(
    frozen_requirement: &str,
    patch_diff: &str,
    evidence: &EvidenceCard,
) -> String {
    format!(
        "Frozen requirement\n{frozen_requirement}\n\nPatch diff\n{patch_diff}\n\nEvidence card\n{}",
        evidence.to_json()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::TestDir;

    fn harnesses() -> Vec<String> {
        vec!["local-a".into(), "local-b".into(), "local-c".into()]
    }

    #[test]
    fn one_harness_creates_the_default_agent_and_human_retry_does_not_wake_it_twice() {
        let dir = TestDir::new();
        let store = AdeStore::from_dir(dir.0.clone()).unwrap();
        let mut room = RoomState::open(&store, "single", &harnesses()[..1]).unwrap();
        assert_eq!(room.default_role, "agent");
        assert_eq!(room.participants.len(), 1);
        assert_eq!(
            room.post_human_message(&store, "@all", None, false)
                .unwrap_err()
                .kind,
            AdeErrorKind::Forbidden
        );
        let (event, wakeups) = room
            .post_human_message(&store, "hello", Some("id"), false)
            .unwrap();
        assert_eq!(wakeups.len(), 1);
        assert_eq!(wakeups[0].role, "agent");
        let (duplicate, wakeups) = room
            .post_human_message(&store, "hello", Some("id"), false)
            .unwrap();
        assert_eq!(event, duplicate);
        assert!(wakeups.is_empty());
    }

    #[test]
    fn agent_mentions_stay_in_the_event_and_a_token_is_single_use_across_room_handles() {
        let dir = TestDir::new();
        let store = AdeStore::from_dir(dir.0.clone()).unwrap();
        let mut room = RoomState::open(&store, "multi", &harnesses()).unwrap();
        let (event, wakeups) = room
            .post_human_message(&store, "hello @lead", None, false)
            .unwrap();
        let result = room
            .post_agent_message(
                &store,
                "lead",
                &event.root_msg_id,
                "[HANDOFF: @coder] @all @reviewer",
                10,
            )
            .unwrap();
        assert_eq!(result.suggested_mentions, ["coder", "reviewer"]);
        let token = &wakeups[0].run_token;
        let mut peer = RoomState::open(&store, "multi", &harnesses()).unwrap();
        let handoff = peer
            .request_structured_handoff(token, "@LEAD", "coder")
            .unwrap();
        assert_eq!(handoff.role, "coder");
        assert_eq!(
            room.request_structured_handoff(token, "lead", "reviewer")
                .unwrap_err()
                .kind,
            AdeErrorKind::Forbidden
        );
        let second = peer
            .request_structured_handoff(&handoff.run_token, "coder", "reviewer")
            .unwrap();
        assert_eq!(second.role, "reviewer");
        assert_eq!(room.read_events(&store, 0).unwrap().len(), 2);
    }

    #[test]
    fn budget_rejection_consumes_the_run_token() {
        let dir = TestDir::new();
        let store = AdeStore::from_dir(dir.0.clone()).unwrap();
        let mut room = RoomState::open(&store, "budget", &harnesses()).unwrap();
        let (event, wakeups) = room
            .post_human_message(&store, "hello", None, false)
            .unwrap();
        room.post_agent_message(&store, "lead", &event.msg_id, "reply", SOFT_TOKEN_BUDGET)
            .unwrap();
        let token = &wakeups[0].run_token;
        assert_eq!(
            room.request_structured_handoff(token, "lead", "coder")
                .unwrap_err()
                .kind,
            AdeErrorKind::BudgetExceeded
        );
        assert_eq!(
            room.request_structured_handoff(token, "lead", "coder")
                .unwrap_err()
                .kind,
            AdeErrorKind::Forbidden
        );
    }

    #[test]
    fn clearing_sessions_discards_the_resume_id_and_cursor() {
        let dir = TestDir::new();
        let store = AdeStore::from_dir(dir.0.clone()).unwrap();
        let mut room = RoomState::open(&store, "sessions", &harnesses()[..1]).unwrap();
        assert!(room.bind_role_session("agent", "last".into()).is_err());
        room.attach_external_session("@Agent", "local-a".into(), None, "session-1".into())
            .unwrap();
        let (first, _) = room
            .post_human_message(&store, "first", None, false)
            .unwrap();
        room.mark_role_seen("agent", first.seq);
        let (second, wakeups) = room
            .post_human_message(&store, "second", None, false)
            .unwrap();
        assert_eq!(wakeups[0].session_id.as_deref(), Some("session-1"));
        assert_eq!(wakeups[0].incremental_from_seq, first.seq);
        let history = vec![first, second.clone()];
        assert_eq!(
            room.select_messages_for_role(&history, "agent", 0),
            [second]
        );
        assert_eq!(room.clear_role_session("agent", 1).unwrap(), 2);
        let (_, wakeups) = room
            .post_human_message(&store, "third", None, false)
            .unwrap();
        assert_eq!(wakeups[0].session_id, None);
        assert_eq!(wakeups[0].incremental_from_seq, 0);
        assert_eq!(wakeups[0].session_epoch, 2);
        assert_eq!(
            room.select_messages_for_role(&history, "agent", 1),
            history[1..]
        );
    }

    #[test]
    fn stored_session_binding_and_clear_are_visible_to_other_handles() {
        let dir = TestDir::new();
        let store = AdeStore::from_dir(dir.0.clone()).unwrap();
        let harnesses = harnesses();
        RoomState::update_sessions(&store, "shared", &harnesses, Some(0), None, |room| {
            room.bind_role_session("lead", "session-1".into())?;
            room.mark_role_seen("lead", 7);
            Ok(())
        })
        .unwrap();
        let mut room = RoomState::open(&store, "shared", &[]).unwrap();
        let (_, wakeups) = room
            .post_human_message(&store, "before", None, false)
            .unwrap();
        assert_eq!(wakeups[0].session_id.as_deref(), Some("session-1"));
        assert_eq!(wakeups[0].incremental_from_seq, 7);
        RoomState::update_sessions(&store, "shared", &[], Some(1), None, |room| {
            room.clear_all_sessions(50);
            Ok(())
        })
        .unwrap();
        let mut peer = RoomState::open(&store, "shared", &[]).unwrap();
        let (_, wakeups) = peer
            .post_human_message(&store, "after", None, false)
            .unwrap();
        assert_eq!(wakeups[0].session_id, None);
        assert_eq!(wakeups[0].incremental_from_seq, 0);
        assert_eq!(wakeups[0].session_epoch, 2);
    }

    #[test]
    fn blind_review_uses_only_the_requirement_patch_and_evidence() {
        let evidence = EvidenceCard {
            todo_id: "one".into(),
            plan_rev: 1,
            base_tree_oid: "base".into(),
            changed_files_stat: Vec::new(),
            executed_command: "check".into(),
            exit_code: 0,
            output_tail: "passed".into(),
            patch_sha256: "patch-hash".into(),
            open_risks_and_untested: Vec::new(),
            verified_at_ms: 123,
        };
        let prompt = build_blind_review_prompt("frozen", "-old\n+new", &evidence);
        assert_eq!(
            prompt,
            format!(
                "Frozen requirement\nfrozen\n\nPatch diff\n-old\n+new\n\nEvidence card\n{}",
                evidence.to_json()
            )
        );
        assert!(!prompt.contains("worker's defense"));
    }
}
