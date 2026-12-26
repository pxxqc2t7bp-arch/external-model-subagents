//! MCP Apps controls for attaching to and following a dispatch.
use crate::events::{read_events, AgentEvent, Steering};
use crate::runs::{registry, RunHandle, RunStatus, SteerMsg};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const PAGE_EVENTS: usize = 64;
const PAGE_BYTES: usize = 64 * 1024;
const QUEUE_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

fn target(args: &Value) -> Result<Arc<RunHandle>, String> {
    let id = args["call_id"].as_str().ok_or("call_id must be a string")?;
    registry()
        .get(id)
        .ok_or_else(|| format!("Unknown run: {id}"))
}

fn summaries(runs: Vec<Arc<RunHandle>>) -> Vec<Value> {
    let mut output = Vec::new();
    for run in runs {
        let pos =
            output.partition_point(|row: &Value| row["slot"].as_u64() < Some(run.slot as u64));
        let status = run.status.lock().unwrap_or_else(|e| e.into_inner());
        output.insert(pos,object!("call_id": run.call_id.as_str(),"turn_id":run.turn_id.as_str(),"slot":run.slot, "status": status.status_str(), "label": run.label.as_str()));
    }
    output
}

pub(super) fn attach(args: &Value) -> Result<Value, String> {
    let registry = registry();
    let turn = args
        .get("turn_id")
        .map(|v| v.as_str().ok_or("turn_id must be a string"))
        .transpose()?;
    let runs = if args.get("call_id").is_some() {
        let run = target(args)?;
        if turn.is_some_and(|id| id != run.turn_id) {
            return Err("conflicting turn_id and call_id".into());
        }
        registry.group(&run.turn_id)
    } else if let Some(id) = turn {
        registry.group(id)
    } else {
        if !args["arguments"].is_object() {
            return Err("arguments must be a dispatch arguments object".into());
        }
        registry.matching_group(&args["arguments"])?
    };
    Ok(match runs.first() {
        Some(run) => {
            object!("turn_id":run.turn_id.as_str(),"group_id":run.turn_id.as_str(),"runs":summaries(runs))
        }
        None => object!("runs":Vec::<Value>::new()),
    })
}

fn poll_wait_ms(value: Option<&Value>) -> Result<u64, String> {
    match value {
        None => Ok(2000),
        Some(n) if n.is_u64() => Ok(n.as_u64().unwrap().min(25_000)),
        Some(n) if n.is_i64() => Ok(0), // Nonnegative integers also satisfy is_u64.
        Some(_) => Err("wait_ms must be an integer".into()),
    }
}

pub(super) fn events(args: &Value, cancelled: &AtomicBool) -> Result<Value, String> {
    let run = target(args)?;
    let after = match args.get("after") {
        None => 0,
        Some(n) => n.as_u64().ok_or("after must be a nonnegative integer")?,
    };
    let tree =
        run.fingerprint.get("delegate_to").is_some() || run.fingerprint["native_reader"] == true;
    let wait = poll_wait_ms(args.get("wait_ms"))?;
    let deadline = Instant::now() + Duration::from_millis(if tree { wait.min(750) } else { wait });
    let sink = run.events.as_ref().ok_or("Run has no transcript")?;
    if after > 0 && args["presented"] == true {
        crate::observation::presented(&run.turn_id, &run.call_id, after);
    }
    let finished = || *run.status.lock().unwrap_or_else(|e| e.into_inner()) != RunStatus::Running;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("Event poll cancelled".into());
        }
        // Observe completion before the cursor, so a final page always includes
        // the terminal event. Check the cheap cursor before scanning the file.
        let was_finished = finished();
        let latest = sink.journal().seq();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if latest > after || was_finished || remaining.is_zero() {
            let (events, seq) = if latest > after {
                read_events(&run.call_id, after, PAGE_EVENTS, PAGE_BYTES)
                    .map_err(|e| format!("Failed to read transcript: {e}"))?
            } else {
                (Vec::new(), after)
            };
            // A final event can land while the page is being read.
            let done = finished() && seq >= sink.journal().seq();
            let mut page = object!(
                "events": events, "seq": seq, "done": done,
                "runs": summaries(registry().group(&run.turn_id)),
            );
            if tree {
                if let Some(rows) = crate::observation::descendants(&run.turn_id, &run.call_id) {
                    page["descendants"] = Value::Array(rows);
                }
            }
            return Ok(page);
        }
        thread::sleep(remaining.min(POLL_INTERVAL));
    }
}

pub(crate) fn steer(args: &Value) -> Result<Value, String> {
    let run = target(args)?;
    let text = args["text"].as_str().ok_or("text must be a string")?;
    if text.trim().is_empty() {
        return Err("text must contain an instruction".into());
    }
    let interrupt = match args.get("interrupt") {
        None => false,
        Some(b) => b.as_bool().ok_or("interrupt must be a boolean")?,
    };
    let status = run.status.lock().unwrap_or_else(|e| e.into_inner());
    if *status != RunStatus::Running {
        return Ok(
            object!("ok": false, "reason": "run finished; check the result before continuing"),
        );
    }
    if run.cancel.load(Ordering::Acquire) {
        return Ok(object!("ok": false, "reason": "run is cancelling"));
    }
    let mut queue = run.steer.lock().unwrap_or_else(|e| e.into_inner());
    if queue.closed {
        return Ok(object!("ok": false, "reason": "run is finishing"));
    }
    if queue.mode.unwrap_or(run.steering) == Steering::None || (interrupt && !run.live_interrupt) {
        return Ok(object!("ok": false, "reason": "requested steering mode is unavailable"));
    }

    let cost = |len| size_of::<SteerMsg>() + len;
    let queued: usize = queue.pending.iter().map(|msg| cost(msg.text.len())).sum();
    if queued + cost(text.len()) > QUEUE_BYTES {
        return Ok(object!("ok": false, "reason": "steering queue byte limit exceeded"));
    }
    let sink = run.events.as_ref().ok_or("Run has no transcript")?;
    let mut journal = sink.journal();
    let seq = journal.append(&AgentEvent::Steer {
        queued_seq: None,
        text: text.into(),
        delivery: "queued".into(),
    });
    if let Some(err) = journal.error() {
        return Err(format!("Failed to record steer: {err}"));
    }
    queue.pending.push_back(SteerMsg {
        queued_seq: Some(seq),
        text: text.into(),
        interrupt,
    });
    run.steer_cv.notify_one();
    let mut ack = object!("ok":true,"delivery":"queued");
    if args["receipt"] == true {
        ack["seq"] = seq.into();
        ack["steering"] = queue.mode.unwrap_or(run.steering).as_str().into();
    }
    Ok(ack)
}

pub(crate) fn cancel(args: &Value) -> Result<Value, String> {
    let run = target(args)?;
    let status = run.status.lock().unwrap_or_else(|e| e.into_inner());
    if *status != RunStatus::Running {
        return Ok(object!("ok": false, "reason": "run already finished"));
    }
    run.cancel.store(true, Ordering::Release);
    Ok(object!("ok": true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn poll_wait_clamps_both_ends_and_defaults_to_two_seconds() {
        assert_eq!(poll_wait_ms(None).unwrap(), 2000);
        for (input, expected) in [
            (json!(-500), 0),
            (json!(0), 0),
            (json!(20_001), 20_001),
            (json!(u64::MAX), 25_000),
        ] {
            assert_eq!(poll_wait_ms(Some(&input)).unwrap(), expected);
        }
        assert!(poll_wait_ms(Some(&json!("500"))).is_err());
    }
}
