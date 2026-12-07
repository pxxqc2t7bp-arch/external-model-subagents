use super::context::SwarmContext;
use super::types::{DagNode, DAG_LIMIT};
use crate::error::record_worker_panic;
use crate::harness::{DispatchEnv, TargetRunResult};
use crate::sandbox::is_cancelled;
use std::fmt::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;

enum State {
    Pending,
    Running,
    Done(String),
    Failed(String),
    Pruned(String),
}

impl State {
    fn pruned(env: &DispatchEnv, index: usize, node: &DagNode, mut reason: String) -> Self {
        if let Err(err) = env.prune_slot(index, &node.id, &reason) {
            write!(reason, "; {err}").unwrap();
        }
        Self::Pruned(reason)
    }
}

fn prompt(nodes: &[DagNode], states: &[State], node: &DagNode, task: &str) -> String {
    let context = SwarmContext::new();
    let mut upstream = String::new();
    for (index, parent) in nodes.iter().enumerate() {
        if node.parents & (1 << index) != 0 {
            let State::Done(summary) = &states[index] else {
                unreachable!("ready parents")
            };
            context.set_note(parent.id.clone(), format!("[upstream {}]", parent.id));
            write!(upstream, "\n[upstream {}]\n{summary}", parent.id).unwrap();
        }
    }
    let prev = if upstream.is_empty() {
        ""
    } else {
        "[see upstream summaries]"
    };
    let text = context.render_template(node.template.as_deref().unwrap_or("{task}"), task, prev);
    let mut prompt = format!("You are {}.\n\n{text}", node.role);
    if !upstream.is_empty() {
        prompt.push_str(
            "\n\nUpstream patches have not been automatically merged into the current workspace.",
        );
        prompt.push_str(&upstream);
    }
    prompt
}

fn finish(result: TargetRunResult) -> State {
    let mut body = result.raw_body;
    body.truncate(body.floor_char_boundary(1024));
    let Some(receipt) = result.receipt else {
        return State::Failed(format!("call_id={} {body}", result.call_id));
    };
    let header = format!(
        "call_id={} execution={} delivery_state={}",
        result.call_id,
        receipt.execution,
        receipt.delivery.label()
    );
    if result.failed {
        let reason = if receipt.validation_failed {
            "output_validation failed"
        } else {
            "worker failed"
        };
        State::Failed(format!("{header} {reason}: {body}"))
    } else {
        State::Done(format!("{header} diff_stat={}\n{body}", receipt.diff_stat))
    }
}

struct Completion<'a> {
    bits: &'a AtomicU8,
    bit: u8,
    scheduler: thread::Thread,
}

impl Drop for Completion<'_> {
    fn drop(&mut self) {
        self.bits.fetch_or(self.bit, Ordering::Release);
        self.scheduler.unpark();
    }
}

pub(super) fn execute(
    nodes: Vec<DagNode>,
    task: &str,
    handoff: Option<&str>,
    env: &DispatchEnv,
    budget: usize,
) -> (bool, String, String) {
    let limit = std::env::var("EXT_MODELS_MAX_JOBS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(3)
        .clamp(1, DAG_LIMIT);
    let budget = (budget / nodes.len()).max(800);
    let mut states = std::array::from_fn::<_, DAG_LIMIT, _>(|_| State::Pending);
    let completions = AtomicU8::new(0);
    let mut done = 0u8;
    let mut running = 0usize;
    thread::scope(|scope| {
        let mut jobs =
            std::array::from_fn::<_, DAG_LIMIT, _>(|_| None::<thread::ScopedJoinHandle<'_, State>>);
        loop {
            let finished = completions.swap(0, Ordering::Acquire);
            for (index, job) in jobs.iter_mut().enumerate() {
                if finished & (1 << index) != 0 {
                    states[index] =
                        job.take()
                            .expect("running DAG node")
                            .join()
                            .unwrap_or_else(|panic| {
                                State::Failed(
                                    record_worker_panic(&nodes[index].id, panic.as_ref())
                                        .to_string(),
                                )
                            });
                    if matches!(states[index], State::Done(_)) {
                        done |= 1 << index;
                    }
                    running -= 1;
                }
            }
            let mut propagate = false;
            for (index, node) in nodes.iter().enumerate() {
                if !matches!(states[index], State::Pending) {
                    continue;
                }
                let cause = if is_cancelled(&env.cancel) {
                    Some("dispatch cancelled".into())
                } else {
                    states
                        .iter()
                        .enumerate()
                        .find_map(|(parent, state)| match state {
                            State::Failed(reason) | State::Pruned(reason)
                                if node.parents & (1 << parent) != 0 =>
                            {
                                Some(format!("upstream {}: {reason}", nodes[parent].id))
                            }
                            _ => None,
                        })
                };
                if let Some(reason) = cause {
                    states[index] = State::pruned(env, index, node, reason);
                    propagate = true;
                } else if running < limit && node.parents & !done == 0 {
                    if let Err(err) = env.reserve(index, &node.id) {
                        states[index] = State::Pruned(err.to_string());
                        propagate = true;
                        continue;
                    }
                    let prompt = prompt(&nodes, &states, node, task);
                    let bits = &completions;
                    let scheduler = thread::current();
                    let worker = thread::Builder::new().stack_size(256 * 1024).spawn_scoped(
                        scope,
                        move || {
                            let _completion = Completion {
                                bits,
                                bit: 1 << index,
                                scheduler,
                            };
                            if is_cancelled(&env.cancel) {
                                return State::pruned(
                                    env,
                                    index,
                                    node,
                                    "dispatch cancelled".into(),
                                );
                            }
                            finish(env.run_reserved_target(
                                (index, &node.id, &node.target),
                                &prompt,
                                if node.parents == 0 { handoff } else { None },
                                None,
                                false,
                                budget,
                            ))
                        },
                    );
                    match worker {
                        Ok(job) => {
                            jobs[index] = Some(job);
                            states[index] = State::Running;
                            running += 1;
                        }
                        Err(err) => {
                            states[index] = State::Failed(err.to_string());
                            propagate = true;
                        }
                    }
                }
            }
            if propagate {
                continue;
            }
            if running == 0 {
                break;
            }
            if completions.load(Ordering::Acquire) == 0 {
                thread::park();
            }
        }
    });
    let mut report = String::from("[swarm=dag]");
    for (node, state) in nodes.iter().zip(states) {
        let (label, text) = match state {
            State::Done(text) => ("done", text),
            State::Failed(text) => ("failed", text),
            State::Pruned(text) => ("pruned", text),
            _ => unreachable!("DAG drained"),
        };
        write!(report, "\n\n### {}: {label}\n{text}", node.id).unwrap();
    }
    let passed = done.count_ones() as usize;
    (
        passed != nodes.len() || is_cancelled(&env.cancel),
        report,
        format!("{passed}/{} nodes passed", nodes.len()),
    )
}
