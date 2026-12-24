use super::*;
use crate::events::{AgentEvent, EventSink, Journal};
use std::io::Write;

fn recorder() -> Recorder {
    let mut r = Recorder::default();
    r.begin(Some("XHigh"), Some("fast"), false);
    r
}

fn usage(tokens: u64) -> Value {
    json!({"tokenUsage":{"last":{"totalTokens":302, "outputTokens":4},
        "total":{"totalTokens":999999, "outputTokens":tokens},"modelContextWindow":4096}})
}

#[test]
fn settings_keep_null_omission_mismatch_and_fallback_distinct() {
    let mut r = recorder();
    assert_eq!(
        r.view["requested"],
        json!({"effort":"xhigh","service_tier":"priority"})
    );
    r.thread(&json!({"reasoningEffort":"max","serviceTier":null}));
    assert_eq!(
        r.view["confirmed"],
        json!({"effort":"max","service_tier":null})
    );
    r.thread(&json!({"serviceTier":"priority"}));
    assert!(r.view["confirmed"].get("effort").is_none());
    r.notification("thread/tokenUsage/updated", &usage(6), 120);
    r.fallback();
    assert_eq!(r.view["confirmed"], json!({}));
    assert_eq!(r.view["context"], json!({}));
    assert_eq!(r.view["requested"]["effort"], "xhigh");
    r.cli(&json!({"type":"thread.started","service_tier":null}), 220);
    assert_eq!(r.view["confirmed"], json!({"service_tier":null}));
}

#[test]
fn only_public_deltas_and_real_counts_drive_task_estimates() {
    let mut r = recorder();
    r.start_turn(0);
    r.notification("item/reasoning/textDelta", &json!({"delta":"private"}), 1);
    r.notification("item/agentMessage/delta", &json!({"delta":""}), 5);
    assert_eq!(r.view["task"], json!({}));
    r.notification(
        "item/reasoning/summaryTextDelta",
        &json!({"delta":"summary"}),
        50,
    );
    r.notification(
        "item/agentMessage/delta",
        &json!({"delta":"a very long chunk"}),
        250,
    );
    assert!(r.view["task"].get("tps").is_none());
    r.notification("thread/tokenUsage/updated", &usage(11), 710);
    r.notification("thread/tokenUsage/updated", &usage(11), 740);
    assert_eq!(r.view["context"], json!({"used":302,"limit":4096}));
    assert_eq!(
        r.view["task"],
        json!({"estimated":true,"ttft_ms":50,"t":250,"tpot_ms":20.,"tps":50.})
    );
    assert_eq!(r.view["current"], json!({}));
    assert_eq!(r.view["previous"], json!({}));
    r.begin(None, None, true);
    r.thread(&json!({"tokenUsage":{"total":{"outputTokens":111}}}));
    r.start_turn(0);
    r.notification("item/agentMessage/delta", &json!({"delta":"next"}), 450);
    r.notification("thread/tokenUsage/updated", &usage(121), 1000);
    assert_eq!(r.view["task"]["tps"], 50.);
}

#[test]
fn no_rates_from_history_without_baseline_or_cli_completed_items() {
    let mut r = recorder();
    r.begin(None, None, true);
    for t in [12, 42] {
        r.notification("item/agentMessage/delta", &json!({"delta":"abcd"}), t);
    }
    r.notification("thread/tokenUsage/updated", &usage(999), 99);
    assert!(r.view["task"].get("tpot_ms").is_none());
    assert_eq!(r.view["task"]["ttft_ms"], 12);
    let mut r = recorder();
    for (i, line) in include_str!("../fixtures/codex-exec.jsonl")
        .lines()
        .enumerate()
    {
        r.cli(&serde_json::from_str(line).unwrap(), i as u64);
    }
    for field in ["task", "current", "previous", "context"] {
        assert_eq!(r.view[field], json!({}));
    }
}

#[test]
fn requests_rotate_by_explicit_id_and_provider_metrics_win() {
    let mut r = recorder();
    r.notification("modelRequest/started", &json!({"requestId":"a"}), 90);
    for t in [100, 300] {
        r.notification(
            "item/agentMessage/delta",
            &json!({"delta":"ok","requestId":"a"}),
            t,
        );
    }
    r.notification(
        "modelRequest/completed",
        &json!({"requestId":"wrong","ttftMs":1}),
        350,
    );
    assert_eq!(r.view["current"]["state"], "running");
    r.notification(
        "modelRequest/completed",
        &json!({"requestId":"a","usage":{"outputTokens":5}}),
        390,
    );
    let a =
        json!({"ttft_ms":10,"tpot_ms":50.,"tps":20.,"estimated":true,"state":"completed","t":390});
    assert_eq!(r.view["current"], a);
    let direct = json!({"type":"model_request.completed","request_id":"b","metrics":{"ttft_ms":22,"tpot_ms":10,"tps":100,"secret":"bad"}});
    r.cli(&direct, 470);
    r.cli(&direct, 480);
    assert_eq!(r.view["previous"], a);
    assert_eq!(
        r.view["current"],
        json!({"ttft_ms":22,"tpot_ms":10,"tps":100,"state":"completed","t":470})
    );
    assert!(!r.view.to_string().contains("secret"));
    let mut u = usage(100);
    u["requestId"] = "c".into();
    u["metrics"] = json!({"ttftMs":12});
    r.notification("thread/tokenUsage/updated", &u, 500);
    assert_eq!(r.view["current"]["ttft_ms"], 12);
    assert_eq!(r.view["previous"]["ttft_ms"], 22);
    let expected = r.view.clone();
    r.notification(
        "modelRequest/completed",
        &json!({"requestId":"a","ttftMs":999}),
        550,
    );
    assert_eq!(r.view, expected);
}

#[test]
fn cumulative_usage_is_never_shown_as_the_current_context() {
    let mut r = recorder();
    r.notification(
        "thread/tokenUsage/updated",
        &json!({"tokenUsage":{"total":{"totalTokens":123456}}}),
        50,
    );
    assert_eq!(project(&r.view)["context"], json!({"cumulative":123456}));
    r.notification("thread/tokenUsage/updated", &usage(5), 500);
    assert_eq!(r.view["context"], json!({"used":302,"limit":4096}));
}

fn read(id: &str) -> Value {
    let mut run = json!({"harness":"codex"});
    enrich(id, &mut run);
    run["monitor"].take()
}

#[test]
fn legacy_incremental_read_waits_for_complete_lines_and_clears_on_fallback() {
    let id = crate::stream::next_call_id();
    let path = crate::events::journal_path(&id).unwrap();
    let mut file = File::create_new(&path).unwrap();
    let log = json!({"type":"log","text":"Codex thread effort=unreported (requested max) service_tier=unset"});
    write!(file, "{log}").unwrap();
    assert_eq!(read(&id), empty());
    writeln!(file).unwrap();
    let view = read(&id);
    assert_eq!(view["requested"], json!({"effort":"max"}));
    assert_eq!(view["confirmed"], json!({"service_tier":null}));
    assert_eq!(read(&id), view);
    writeln!(
        file,
        "{}",
        json!({"type":"transport","transport":"codex exec"})
    )
    .unwrap();
    writeln!(file,"{}",json!({"type":"session","continuation":{"effort":"ultra","service_tier":"Fast","cwd":"secret"}})).unwrap();
    let view = read(&id);
    assert_eq!(view["confirmed"], json!({}));
    assert_eq!(
        view["requested"],
        json!({"effort":"ultra","service_tier":"priority"})
    );
    assert!(!view.to_string().contains("secret"));
    std::fs::remove_file(path).unwrap();
    assert_eq!(read(&id), empty());
}

#[test]
fn late_reader_gets_checkpoint_even_after_large_tool_output_and_terminal_status() {
    let id = crate::stream::next_call_id();
    let sink = EventSink::new(Journal::create(&id).unwrap());
    sink.observe(|r, _| r.begin(Some("max"), None, false));
    sink.observe(|r, _| r.thread(&json!({"reasoningEffort":"max","serviceTier":null})));
    for _ in 0..40 {
        sink.emit(AgentEvent::Log {
            text: "x".repeat(4000),
        });
    }
    sink.emit(AgentEvent::Status {
        state: "completed".into(),
        execution_state: "completed".into(),
        delivery_state: Default::default(),
        has_patch: false,
        duration_ms: 14,
    });
    let path = crate::events::journal_path(&id).unwrap();
    assert!(path.metadata().unwrap().len() > 2 * WINDOW);
    let view = read(&id);
    assert_eq!(
        view["confirmed"],
        json!({"effort":"max","service_tier":null})
    );
    let last = std::fs::read_to_string(&path).unwrap();
    assert!(last.lines().last().unwrap().contains("status"));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn marks_summary_truncation_for_utf8_and_json_escaping() {
    let id = crate::stream::next_call_id();
    let mut journal = Journal::create(&id).unwrap();
    for text in ["界".repeat(2000), "\u{1}".repeat(4096), "short".into()] {
        journal.append(&AgentEvent::Thinking { text });
    }
    let (events, _) = crate::events::read_events(&id, 0, 10, 65536).unwrap();
    assert_eq!(events[0]["truncated"], true);
    assert_eq!(events[1]["truncated"], true);
    assert!(events[2].get("truncated").is_none());
    std::fs::remove_file(journal.path()).unwrap();
}

#[test]
fn legacy_long_journal_reads_only_the_matching_report_header() {
    let id = crate::stream::next_call_id();
    let path = crate::events::journal_path(&id).unwrap();
    let report = path.with_file_name(format!("{id}.report"));
    let mut file = File::create_new(&path).unwrap();
    let event = json!({"type":"message","text":"a".repeat(3000)}).to_string();
    for _ in 0..30 {
        writeln!(file, "{event}").unwrap();
    }
    let mut header = File::create_new(&report).unwrap();
    writeln!(header,"[id={id} | harness=codex | model=fixture | Codex thread effort=max service_tier=unset | 30ms | transcript={}]\nCodex thread effort=ultra service_tier=priority",path.display()).unwrap();
    let view = read(&id);
    assert_eq!(
        view["confirmed"],
        json!({"effort":"max","service_tier":null})
    );
    assert_eq!(view["requested"], json!({}));
    std::fs::remove_file(report).unwrap();
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_explicit_deltas_with_real_usage_do_not_create_request_boundaries() {
    let mut r = recorder();
    r.cli(&json!({"type":"turn.started"}), 1);
    for t in [80, 180] {
        r.cli(
            &json!({"type":"response.output_text.delta","delta":"chunk"}),
            t,
        );
    }
    r.cli(
        &json!({"type":"turn.completed","usage":{"input_tokens":999,"output_tokens":11}}),
        220,
    );
    assert_eq!(
        r.view["task"],
        json!({"ttft_ms":80,"t":180,"estimated":true,"tpot_ms":10.,"tps":100.})
    );
    assert_eq!(r.view["current"], json!({}));
    assert_eq!(r.view["context"], json!({}));
}

#[test]
fn unmeasured_resume_does_not_display_old_throughput() {
    let mut r = recorder();
    r.start_turn(0);
    for t in [10, 20] {
        r.notification("item/agentMessage/delta", &json!({"delta":"x"}), t);
    }
    r.notification("thread/tokenUsage/updated", &usage(5), 23);
    assert!(r.view["task"]["tps"].is_number());
    r.begin(None, None, true);
    r.start_turn(0);
    r.notification("item/agentMessage/delta", &json!({"delta":"y"}), 28);
    r.notification("thread/tokenUsage/updated", &usage(1000), 36);
    assert_eq!(r.view["task"]["ttft_ms"], 10);
    assert!(r.view["task"].get("tps").is_none());
    assert!(r.view["task"].get("tpot_ms").is_none());
}

#[test]
fn local_turn_estimates_use_public_deltas_and_keep_request_rows_separate() {
    let mut r = recorder();
    r.start_turn(100);
    r.notification("item/reasoning/textDelta", &json!({"delta":"hidden"}), 120);
    r.notification(
        "item/agentMessage/delta",
        &json!({"delta":"first chunk"}),
        150,
    );
    assert_eq!(r.view["local_current"]["ttft_ms"], 50);
    assert!(r.view["local_current"]["tps"].is_null());
    for t in [175, 200, 225, 250] {
        r.notification("item/agentMessage/delta", &json!({"delta":"a"}), t);
    }
    r.notification("turn/completed", &json!({}), 300);
    r.start_turn(400);
    let view = project(&r.view);
    assert_eq!(view["local_previous"]["tps"], 10.);
    assert_eq!(view["local_previous"]["tpot_ms"], 100.);
    assert_eq!(view["local_previous"]["estimated"], true);
    assert!(view["local_current"]["ttft_ms"].is_null());
    assert_eq!(view["current"], json!({}));
    assert!(!view.to_string().contains("chunk"));
}

#[test]
fn matching_deltas_estimate_rates_until_provider_metrics_arrive() {
    let mut r = recorder();
    r.notification("modelRequest/started", &json!({"requestId":"r"}), 0);
    for (id, t) in [("r", 10), ("other", 20), ("r", 110)] {
        r.notification(
            "item/agentMessage/delta",
            &json!({"requestId":id,"delta":"abcd"}),
            t,
        );
    }
    assert_eq!(r.view["current"]["tps"], 10.);
    r.notification(
        "modelRequest/completed",
        &json!({"requestId":"r","ttftMs":5,"tps":77}),
        120,
    );
    assert_eq!(r.view["current"]["tps"], 77);
    assert!(r.view["current"]["tpot_ms"].is_null());
    assert!(r.view["current"]["estimated"].is_null());
}

#[test]
fn visible_estimate_survives_checkpoints_and_counts_delivered_guidance_once() {
    let mut r = recorder();
    r.seed_prompt("abcd");
    r.record_content(&json!({"type":"steer","delivery":"queued","text":"1234"}));
    r.record_content(&json!({"type":"steer","delivery":"live","text":"1234"}));
    r.record_content(&json!({"type":"steer","delivery":"undelivered","text":"abc"}));
    assert_eq!(project(r.snapshot())["visible_input"], 2);
    let id = crate::stream::next_call_id();
    let path = crate::events::journal_path(&id).unwrap();
    let mut file = File::create_new(&path).unwrap();
    writeln!(file, "{}", json!({"type":"monitor","monitor":r.snapshot()})).unwrap();
    writeln!(file, "{}", json!({"type":"message","text":"一二"})).unwrap();
    assert_eq!(read(&id)["context"], json!({"estimated_tokens":5}));
    r.notification("thread/tokenUsage/updated", &usage(5), 500);
    writeln!(file, "{}", json!({"type":"monitor","monitor":r.snapshot()})).unwrap();
    assert_eq!(read(&id)["context"], json!({"used":302,"limit":4096}));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn token_counters_are_task_scoped_and_repeated_usage_is_idempotent() {
    let mut r = recorder();
    r.start_turn(0);
    let usage = json!({"tokenUsage":{"total":{"inputTokens":100,"outputTokens":25,"cachedInputTokens":50}}});
    for t in [10, 20] {
        r.notification("thread/tokenUsage/updated", &usage, t);
    }
    assert_eq!(
        project(&r.view)["usage"],
        json!({"input_tokens":100,"output_tokens":25})
    );
    r.begin(None, None, true);
    r.thread(&json!({"tokenUsage":{"total":{"inputTokens":1100,"outputTokens":500}}}));
    r.start_turn(100);
    r.notification(
        "thread/tokenUsage/updated",
        &json!({"tokenUsage":{"total":{"inputTokens":1120,"outputTokens":503}}}),
        200,
    );
    assert_eq!(
        project(&r.view)["usage"],
        json!({"input_tokens":120,"output_tokens":28})
    );
    let mut resumed = recorder();
    resumed.begin(None, None, true);
    resumed.start_turn(0);
    resumed.notification("thread/tokenUsage/updated", &usage, 10);
    assert!(resumed.view["usage"].is_null());
}

#[test]
fn terminal_usage_keeps_native_and_estimated_fields_distinct() {
    let id = crate::stream::next_call_id();
    let path = crate::events::journal_path(&id).unwrap();
    let mut file = File::create_new(&path).unwrap();
    writeln!(file, "{}", json!({"type":"started","task":"abcd"})).unwrap();
    writeln!(file, "{}", json!({"type":"message","text":"回答"})).unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"status","metrics":{"usage":{"input_tokens":250,"estimated":false}}})
    )
    .unwrap();
    assert_eq!(
        read(&id)["usage"],
        json!({"input_tokens":250,"output_tokens":3,"output_estimated":true})
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_turns_accumulate_without_treating_zero_output_as_missing() {
    let mut r = recorder();
    for t in [10, 20] {
        r.cli(&json!({"type":"turn.started"}), t);
        r.cli(
            &json!({"type":"turn.completed","usage":{"input_tokens":103,"output_tokens":0}}),
            t + 2,
        );
    }
    assert_eq!(
        project(r.snapshot())["usage"],
        json!({"input_tokens":206,"output_tokens":0})
    );
}

#[test]
fn cross_harness_config_survives_cold_read_and_resets_on_resume() {
    use crate::harness::ParseState;
    for harness in [
        "claude", "zcode", "trae", "doubao", "custom", "freehand", "codex",
    ] {
        let id = crate::stream::next_call_id();
        let sink = EventSink::new(Journal::create(&id).unwrap());
        let mut state = ParseState::new();
        state.events = Some(sink.clone());
        let load_run = || {
            let mut run = json!({"harness":harness,"model":"alias"});
            enrich(&id, &mut run);
            run["monitor"].take()
        };
        sink.observe(|r, _| r.begin_config(Some("alias"), Some("Max"), None, false));
        let first = load_run();
        assert_eq!(first["config_version"], 1);
        assert_eq!(first["requested"], json!({"model":"alias","effort":"max"}));
        assert_eq!(first["confirmed"], json!({}));
        state.report_config(Some("provider/actual-1"), None);
        state.report_config(None, Some("high"));
        state.report_config(Some("bad\nmodel"), Some("bad effort"));
        assert_eq!(state.used_model.as_deref(), Some("provider/actual-1"));
        for _ in 0..40 {
            sink.emit(AgentEvent::Log {
                text: "x".repeat(4000),
            });
        }
        sink.emit(AgentEvent::Status {
            state: "completed".into(),
            duration_ms: 40, execution_state: "completed".into(), delivery_state: Default::default(), has_patch:false,
        });
        CACHE.lock().unwrap().retain(|entry| entry.id != id);
        let cold = load_run();
        assert_eq!(cold["requested"], first["requested"]);
        assert_eq!(
            cold["confirmed"],
            json!({"model":"provider/actual-1","effort":"high"})
        );
        sink.observe(|r, _| r.begin_config(Some("alias"), None, None, true));
        let resumed = load_run();
        assert_eq!(resumed["confirmed"], json!({}));
        assert_eq!(resumed["requested"], json!({"model":"alias"}));
        std::fs::remove_file(crate::events::journal_path(&id).unwrap()).unwrap();
    }
}

#[test]
fn old_non_codex_logs_never_become_configuration() {
    let id = crate::stream::next_call_id();
    let sink = EventSink::new(Journal::create(&id).unwrap());
    sink.emit(AgentEvent::Log {
        text: "Codex thread effort=max service_tier=priority".into(),
    });
    let mut run = json!({"harness":"claude","model":"alias"});
    enrich(&id, &mut run);
    let mut expected = empty();
    expected["requested"]["model"] = "alias".into();
    assert_eq!(run["monitor"]["confirmed"], expected["confirmed"]);
    assert_eq!(run["monitor"]["requested"], expected["requested"]);
    std::fs::remove_file(crate::events::journal_path(&id).unwrap()).unwrap();
}

#[test]
fn exec_reports_model_without_reusing_stale_app_server_confirmation() {
    let mut r = Recorder::default();
    r.begin_config(Some("alias"), Some("xhigh"), Some("fast"), false);
    r.thread(&json!({"model":"old","reasoningEffort":"max","serviceTier":"priority"}));
    r.fallback();
    assert!(r.cli(&json!({"type":"thread.started","model":"actual"}), 1));
    let snapshot = project(r.snapshot());
    assert_eq!(snapshot["confirmed"], json!({"model":"actual"}));
    assert_eq!(
        snapshot["requested"],
        json!({"model":"alias","effort":"xhigh","service_tier":"priority"})
    );
}
