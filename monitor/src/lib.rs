//! Passive, bounded projection of *already authorized* execution events.
//! No filesystem, controller, socket, clock or window access. The host owns
//! authorization, event delivery and the lifetime of each batch.
mod node;
pub mod policy;

use node::{delivery, state, Node};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

const MAX_NODES: usize = 4096;
const MAX_STREAMS: usize = 4096;
const ROOT: &str = "root";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    WrongScope,
    UnknownCall,
    Invalid,
    Conflict,
    Capacity,
}

type Result<T> = std::result::Result<T, Error>;

/// Supplied by the trusted host on registration, reads and updates. These
/// identifiers are not access tokens. Drop the batch on ownership changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub owner: String,
    pub dispatch_ref: String,
    pub group_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Local,
    Broker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registration<'a> {
    pub call_id: &'a str,
    pub source: Source,
    pub harness: &'a str,
    /// Approved display label, never a prompt or raw command.
    pub label: &'a str,
    /// Parent key from this batch, if a plugin was invoked recursively.
    pub parent: Option<&'a str>,
    /// Explicit continuation evidence. A matching session ID is insufficient.
    pub resumed_from: Option<&'a str>,
    pub persistent: bool,
}

struct Stream {
    source: Source,
    logical: String,
    seq: u64,
    // A broker can replace the physical worker after a question is answered.
    generation: u32,
}

pub struct Batch {
    scope: Scope,
    streams: BTreeMap<String, Stream>,
    nodes: BTreeMap<String, Node>,
    order: Vec<String>,
    incomplete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Update {
    Applied,
    Duplicate,
    DeliveryChanged,
    /// Applied but the feed skipped one or more sequence numbers.
    Gap,
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
}

fn check(condition: bool) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}

fn key(call: &str, generation: u32, attempt: u32, node: &str) -> String {
    if node == ROOT {
        call.into()
    } else {
        format!("{call}/{generation}/{attempt}/{node}")
    }
}

impl Batch {
    pub fn new(scope: Scope) -> Result<Self> {
        check(
            [&scope.owner, &scope.dispatch_ref, &scope.group_id]
                .iter()
                .all(|v| identifier(v)),
        )?;
        Ok(Self {
            scope,
            streams: BTreeMap::new(),
            nodes: BTreeMap::new(),
            order: Vec::new(),
            incomplete: false,
        })
    }

    fn authorize(&self, scope: &Scope) -> Result<()> {
        if scope != &self.scope {
            Err(Error::WrongScope)
        } else {
            Ok(())
        }
    }

    /// Register from a trusted dispatch receipt only. Never discover tasks
    /// from the global process list, a session file, a title or the cwd.
    pub fn register(&mut self, scope: &Scope, task: Registration<'_>) -> Result<()> {
        self.authorize(scope)?;
        let call = task.call_id;
        check(identifier(call) && identifier(task.harness) && task.label.len() <= 320)?;
        if let Some(prev) = task.resumed_from {
            check(identifier(prev) && call != prev)?;
        }
        if let Some(parent) = task.parent {
            if !self.nodes.contains_key(parent) || parent == call {
                return Err(Error::UnknownCall);
            }
        }
        if let Some(stream) = self.streams.get(call) {
            if stream.source == task.source
                && stream.logical == call
                && self.nodes[call].matches(&task)
            {
                return Ok(());
            }
            return Err(Error::Conflict);
        }
        if self.nodes.len() >= MAX_NODES || self.streams.len() >= MAX_STREAMS {
            return Err(Error::Capacity);
        }
        self.order.push(call.into());
        self.nodes.insert(call.into(), Node::new(&task));
        self.streams.insert(
            call.into(),
            Stream {
                source: task.source,
                logical: call.into(),
                seq: 0,
                generation: 0,
            },
        );
        Ok(())
    }

    /// Only an authorized broker mapping can create a physical worker alias.
    /// Native status is not broker status. Old aliases never become current
    /// again after a retry or reply.
    pub fn bind_native(&mut self, scope: &Scope, broker: &str, native: &str) -> Result<()> {
        self.authorize(scope)?;
        check(identifier(native) && native != broker)?;
        let upstream = self.streams.get(broker).ok_or(Error::UnknownCall)?;
        check(upstream.source == Source::Broker)?;
        if let Some(existing) = self.streams.get(native) {
            return if existing.logical == broker {
                Ok(())
            } else {
                Err(Error::Conflict)
            };
        }
        if self.streams.len() >= MAX_STREAMS {
            return Err(Error::Capacity);
        }
        let node = self.nodes.get_mut(broker).unwrap();
        node.generation += 1;
        node.session = None;
        self.streams.insert(
            native.into(),
            Stream {
                source: Source::Local,
                logical: broker.into(),
                seq: 0,
                generation: node.generation,
            },
        );
        Ok(())
    }

    /// The feed supplies the call separately, since journal lines after
    /// "started" need not contain it. Each stream must arrive in cursor order.
    /// Public content is opt-in via public_text, never inferred from raw text.
    pub fn ingest(&mut self, scope: &Scope, call: &str, event: &Value) -> Result<Update> {
        self.authorize(scope)?;
        let stream = self.streams.get(call).ok_or(Error::UnknownCall)?;
        let broker = stream.source == Source::Broker;
        let alias = stream.logical != call;
        let generation = stream.generation;
        let seq = event["seq"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or(Error::Invalid)?;
        if let Some(id) = event.get("call_id") {
            check(id == call)?;
        }
        if !alias {
            if let Some(group) = event.get("group_id") {
                check(group == &scope.group_id)?;
            }
        }
        let logical = stream.logical.clone();
        if seq <= stream.seq {
            if broker && seq == stream.seq {
                if let Some(receipt) = delivery(event) {
                    let node = self.nodes.get_mut(&logical).unwrap();
                    if node.update_delivery(receipt) {
                        return Ok(Update::DeliveryChanged);
                    }
                }
            }
            return Ok(Update::Duplicate);
        }
        let gap = seq != stream.seq + 1;
        let attempt = match event.get("attempt") {
            None => 1,
            Some(n) => n
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0)
                .ok_or(Error::Invalid)?,
        };
        let node_id = match event.get("node_id") {
            None => ROOT,
            Some(v) => v.as_str().filter(|v| identifier(v)).ok_or(Error::Invalid)?,
        };
        let id = key(&logical, generation, attempt, node_id);
        let parent = match event.get("parent_node_id") {
            None | Some(Value::Null) => None,
            Some(p) => {
                let p = p.as_str().filter(|p| identifier(p)).ok_or(Error::Invalid)?;
                check(node_id != ROOT && p != node_id)?;
                Some(key(&logical, generation, attempt, p))
            }
        };
        if let Some(parent) = parent.as_ref() {
            if let Some(old) = self.nodes.get(&id).and_then(|n| n.parent.as_ref()) {
                if old != parent {
                    return Err(Error::Conflict);
                }
            }
            let mut ancestor = Some(parent.as_str());
            while let Some(a) = ancestor {
                if a == id {
                    return Err(Error::Conflict);
                }
                ancestor = self.nodes.get(a).and_then(|n| n.parent.as_deref());
            }
        }
        let kind = event["type"].as_str().unwrap_or("");
        let status = if broker && event.get("status").is_some() {
            Some(state(&event["status"])?)
        } else if kind == "status" {
            Some(state(&event["state"])?)
        } else {
            None
        };
        if matches!(kind, "tool_call" | "tool_result") {
            check(event["id"].as_str().is_some_and(identifier))?;
        }
        let root = &self.nodes[&logical];
        let active = !alias || generation == root.generation;
        if !self.nodes.contains_key(&id) {
            if self.nodes.len() >= MAX_NODES {
                return Err(Error::Capacity);
            }
            let child = root.child(&logical);
            self.order.push(id.clone());
            self.nodes.insert(id.clone(), child);
        }
        let node = self.nodes.get_mut(&id).unwrap();
        if parent.is_some() {
            node.parent = parent;
        }
        if gap {
            self.incomplete = true;
        }
        if broker {
            node.delivery = delivery(event);
        }
        // A native worker ending is not a terminal broker transition.
        if let Some(value) = status.filter(|_| !alias || node_id != ROOT) {
            node.set_status(value, event["duration_ms"].as_u64());
        }
        node.apply(event, generation, attempt, active);
        self.streams.get_mut(call).unwrap().seq = seq;
        Ok(if gap { Update::Gap } else { Update::Applied })
    }

    pub fn cursors(&self, scope: &Scope) -> Result<Value> {
        self.authorize(scope)?;
        Ok(Value::Object(
            self.streams
                .iter()
                .map(|(id, s)| (id.clone(), s.seq.into()))
                .collect(),
        ))
    }

    pub fn cursor(&self, scope: &Scope, call: &str) -> Result<u64> {
        self.authorize(scope)?;
        self.streams
            .get(call)
            .map(|s| s.seq)
            .ok_or(Error::UnknownCall)
    }

    /// Flat pre-order rows avoid nested JSON depth limits. Unresolved
    /// descendants are withheld until a full chain to a registered root exists.
    pub fn snapshot(&self, scope: &Scope) -> Result<Value> {
        self.authorize(scope)?;
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for id in &self.order {
            let node = &self.nodes[id];
            let parent = match node.parent.as_deref() {
                Some(parent) => parent,
                None if node.call_id == *id => "",
                None => continue,
            };
            children.entry(parent).or_default().push(id);
        }
        let mut stack = vec![("", 0usize)];
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        let mut tools = 0;
        let mut running = 0;
        while let Some((id, depth)) = stack.pop() {
            if !id.is_empty() {
                if !seen.insert(id) {
                    continue;
                }
                let node = &self.nodes[id];
                tools += node.tool_count();
                let mut row = node.view(id, depth - 1);
                if !node.finished() {
                    if self.nodes[&node.call_id].finished() {
                        row["status"] = "unknown".into();
                    } else {
                        running += 1;
                    }
                }
                rows.push(row);
            }
            if let Some(ids) = children.get(id) {
                stack.extend(ids.iter().rev().map(|id| (*id, depth + 1)));
            }
        }
        Ok(json!({
            "version": 1, "group_id":scope.group_id,
            "nodes": rows, "running":running, "tools": tools,
            "unresolved": self.nodes.len() - seen.len(),
            "incomplete": self.incomplete || seen.len() != self.nodes.len()
        }))
    }
}
