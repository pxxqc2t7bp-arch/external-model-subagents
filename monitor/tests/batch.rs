use serde_json::{json, Value};
use subagent_monitor::{policy::*, *};

fn scope() -> Scope {
    Scope {
        owner: "tester".into(),
        dispatch_ref: "ref-1".into(),
        group_id: "group-1".into(),
    }
}
fn task(id: &str) -> Registration<'_> {
    Registration {
        call_id: id,
        source: Source::Local,
        harness: "freehand",
        label: "review",
        parent: None,
        resumed_from: None,
        persistent: true,
    }
}
fn batch() -> Batch {
    let mut b = Batch::new(scope()).unwrap();
    b.register(&scope(), task("c1_1")).unwrap();
    b
}
fn rows(b: &Batch) -> Value {
    b.snapshot(&scope()).unwrap()["nodes"].take()
}
fn add(b: &mut Batch, call: &str, ev: Value) -> Update {
    b.ingest(&scope(), call, &ev).unwrap()
}

#[test]
fn simultaneous_identical_prompts_and_refresh_cannot_claim_a_neighbour() {
    let mut b = batch();
    for other in [
        Scope {
            owner: "other".into(),
            ..scope()
        },
        Scope {
            group_id: "group-2".into(),
            ..scope()
        },
        Scope {
            dispatch_ref: "ref-2".into(),
            ..scope()
        },
    ] {
        assert_eq!(b.snapshot(&other), Err(Error::WrongScope));
        assert_eq!(b.register(&other, task("c1_2")), Err(Error::WrongScope));
    }
    assert_eq!(
        b.ingest(&scope(), "outside", &json!({"seq":1})),
        Err(Error::UnknownCall)
    );
    for v in [
        json!({"seq":1,"call_id":"wrong"}),
        json!({"seq":1,"group_id":"other"}),
        json!({"seq":1,"type":"tool_call","id":"../../file"}),
    ] {
        assert_eq!(b.ingest(&scope(), "c1_1", &v), Err(Error::Invalid));
    }
    assert_eq!(b.cursor(&scope(), "c1_1"), Ok(0));
    b.register(&scope(), task("c1_1")).unwrap();
    assert_eq!(
        b.register(
            &scope(),
            Registration {
                label: "changed",
                ..task("c1_1")
            }
        ),
        Err(Error::Conflict)
    );
    assert_eq!(rows(&b).as_array().unwrap().len(), 1);
}

#[test]
fn three_levels_late_parent_duplicate_tools_and_replay() {
    let mut b = batch();
    let ev = json!({"type":"tool_call","id":"same","seq":1,"node_id":"grand","parent_node_id":"child","public_title":"read"});
    add(&mut b, "c1_1", ev.clone());
    assert_eq!(add(&mut b, "c1_1", ev), Update::Duplicate);
    assert_eq!(b.snapshot(&scope()).unwrap()["unresolved"], 1);
    assert!(!rows(&b).to_string().contains("grand"));
    let cycle = json!({"type":"node","seq":2,"node_id":"child","parent_node_id":"grand"});
    assert_eq!(b.ingest(&scope(), "c1_1", &cycle), Err(Error::Conflict));
    add(
        &mut b,
        "c1_1",
        json!({"type":"node","seq":2,"node_id":"child","parent_node_id":"root","public_label":"reviewer"}),
    );
    add(
        &mut b,
        "c1_1",
        json!({"type":"tool_call","id":"same","seq":3,"node_id":"child"}),
    );
    add(
        &mut b,
        "c1_1",
        json!({"type":"tool_result","id":"same","seq":4,"node_id":"grand","ok":true}),
    );
    add(
        &mut b,
        "c1_1",
        json!({"type":"tool_call","id":"same","seq":5,"node_id":"child","attempt":2,"parent_node_id":"root"}),
    );
    let tree = rows(&b);
    assert_eq!(tree[2]["depth"], 2);
    assert_eq!(tree[2]["tools"][0]["ok"], true);
    assert!(tree[1]["tools"][0]["ok"].is_null());
    assert_eq!(tree[3]["tools"][0]["attempt"], 2);
    assert_eq!(b.snapshot(&scope()).unwrap()["tools"], 3);
    assert_eq!(b.snapshot(&scope()).unwrap()["unresolved"], 0);
    b.register(
        &scope(),
        Registration {
            parent: Some("c1_1/0/1/grand"),
            ..task("c2_1")
        },
    )
    .unwrap();
    assert_eq!(rows(&b)[3]["depth"], 3);
}

#[test]
fn broker_has_one_root_and_a_worker_change_is_not_a_new_logical_task() {
    let mut b = Batch::new(scope()).unwrap();
    b.register(
        &scope(),
        Registration {
            source: Source::Broker,
            ..task("a2a-1")
        },
    )
    .unwrap();
    b.bind_native(&scope(), "a2a-1", "c1").unwrap();
    add(
        &mut b,
        "a2a-1",
        json!({"seq":1,"status":"working","delivery":"sent"}),
    );
    add(
        &mut b,
        "c1",
        json!({"seq":1,"type":"session","session_id":"abc"}),
    );
    add(&mut b, "c1", json!({"seq":2,"type":"tool_call","id":"one"}));
    add(
        &mut b,
        "c1",
        json!({"seq":3,"type":"status","state":"completed"}),
    );
    assert_eq!(rows(&b)[0]["status"], "running");
    add(
        &mut b,
        "a2a-1",
        json!({"seq":2,"status":"input-required","delivery":"sent"}),
    );
    assert_eq!(
        add(&mut b, "a2a-1", json!({"seq":2,"delivery":"received"})),
        Update::DeliveryChanged
    );
    assert_eq!(
        add(&mut b, "a2a-1", json!({"seq":2,"delivery":"sent"})),
        Update::Duplicate
    );
    let r = rows(&b);
    assert_eq!(r[0]["delivery"], "received");
    assert_eq!(r[0]["status"], "input-required");
    assert_eq!(r[0]["report_received"], false);
    b.bind_native(&scope(), "a2a-1", "c2").unwrap();
    b.bind_native(&scope(), "a2a-1", "c1").unwrap();
    add(
        &mut b,
        "c1",
        json!({"seq":4,"type":"session","session_id":"stale"}),
    );
    add(
        &mut b,
        "c2",
        json!({"seq":1,"type":"session","session_id":"new"}),
    );
    add(&mut b, "c2", json!({"seq":2,"type":"tool_call","id":"one"}));
    assert_eq!(
        add(&mut b, "a2a-1", json!({"seq":3000,"status":"canceled"})),
        Update::Gap
    );
    let r = rows(&b);
    assert_eq!(r.as_array().unwrap().len(), 1);
    assert_eq!(r[0]["status"], "cancelled");
    assert_eq!(r[0]["session_id"], "new");
    assert_eq!(r[0]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(b.snapshot(&scope()).unwrap()["incomplete"], true);
}

#[test]
fn private_data_and_ephemeral_sessions_do_not_cross_the_boundary() {
    let mut b = Batch::new(scope()).unwrap();
    b.register(
        &scope(),
        Registration {
            persistent: false,
            ..task("c1")
        },
    )
    .unwrap();
    for (i, ty) in [
        "thinking",
        "session",
        "message",
        "tool_call",
        "tool_result",
        "log",
    ]
    .iter()
    .enumerate()
    {
        add(
            &mut b,
            "c1",
            json!({"type":ty,"seq":i+1,"text":"SECRET","task":"SECRET","session_id":"SECRET",
            "detail":"SECRET","title":"SECRET","summary":"SECRET","resume":"SECRET","id":"one","ok":true}),
        );
    }
    assert!(!rows(&b).to_string().contains("SECRET"));
    add(
        &mut b,
        "c1",
        json!({"type":"message","seq":7,"public_text":"文".repeat(4800)}),
    );
    assert_eq!(rows(&b)[0]["truncated"], true);
    assert!(rows(&b)[0]["text"].as_str().unwrap().len() <= 8192);
}

#[test]
fn six_calls_five_sessions_seventy_tools() {
    let mut b = Batch::new(scope()).unwrap();
    for (i, (ms, total, status)) in [
        (31825, 2, "completed"),
        (600106, 34, "timeout"),
        (101908, 4, "completed"),
        (40607, 6, "completed"),
        (300125, 24, "timeout"),
        (120137, 0, "timeout"),
    ]
    .iter()
    .enumerate()
    {
        let id = format!("c16579_{}", i + 1);
        b.register(
            &scope(),
            Registration {
                resumed_from: (i == 5).then_some("c16579_5"),
                ..task(&id)
            },
        )
        .unwrap();
        add(
            &mut b,
            &id,
            json!({"seq":1,"type":"session","session_id":format!("s{}",i.min(4))}),
        );
        for t in 0..*total {
            add(
                &mut b,
                &id,
                json!({"seq":2*t+2,"type":"tool_call","id":t.to_string()}),
            );
            add(
                &mut b,
                &id,
                json!({"seq":2*t+3,"type":"tool_result","id":t.to_string(),"ok":true}),
            );
        }
        let ty = if *status == "completed" {
            "report_received"
        } else if i == 4 {
            "message"
        } else {
            "monitor"
        };
        add(
            &mut b,
            &id,
            json!({"seq":2*total+2,"type":ty,"public_text":"部分输出"}),
        );
        add(
            &mut b,
            &id,
            json!({"seq":2*total+3,"type":"status","state":status,"duration_ms":ms}),
        );
    }
    let snap = b.snapshot(&scope()).unwrap();
    let a = snap["nodes"].as_array().unwrap();
    assert_eq!(snap["running"], 0);
    assert_eq!(snap["tools"], 70);
    assert_eq!(a.len(), 6);
    assert_eq!(a.iter().filter(|r| r["status"] == "timeout").count(), 3);
    assert_eq!(a.iter().filter(|r| r["report_received"] == true).count(), 3);
    assert_eq!(a[1]["tools"].as_array().unwrap().len(), 34);
    assert_eq!(a[4]["session_id"], a[5]["session_id"]);
    assert_eq!(a[4]["text"], "部分输出");
    assert_eq!(a[5]["text"], "");
    assert_eq!(a[5]["resumed_from"], a[4]["call_id"]);
}

#[test]
fn wait_and_display_are_independent() {
    for tracks in [false, true] {
        for collects in [false, true] {
            for inline in [false, true] {
                let host = Host {
                    tracks_to_completion: tracks,
                    collects_results: collects,
                    inline,
                    desktop: true,
                };
                assert_eq!(
                    host.wait_mode(None) == WaitMode::Background,
                    tracks && collects
                );
                assert_eq!(host.wait_mode(Some(false)), WaitMode::Synchronous);
                let mut gate = PanelGate::new(host, "a", 10, 100);
                gate.presented("a", 1);
                assert_eq!(
                    gate.tick(200, true),
                    (!inline).then_some(Presentation::OpenOrReuse)
                );
                assert_eq!(gate.tick(300, true), None);
            }
        }
    }
}

#[test]
fn late_or_wrong_card_and_short_tasks_do_not_spawn_extra_windows() {
    let h = Host {
        inline: true,
        desktop: true,
        ..Host::default()
    };
    let mut gate = PanelGate::new(h, "a", 10, 50);
    gate.presented("b", 1);
    gate.presented("a", 0);
    assert_eq!(gate.tick(59, true), None);
    assert_eq!(gate.tick(60, true), Some(Presentation::OpenOrReuse));
    gate.presented("a", 5);
    assert_eq!(gate.tick(80, true), None);
    let mut finished = PanelGate::new(h, "a", 0, 10);
    assert_eq!(finished.tick(2, false), None);
    assert_eq!(finished.tick(20, true), None);
    let mut cli = PanelGate::new(Host::default(), "a", 0, 0);
    assert_eq!(cli.tick(0, true), Some(Presentation::Watch));
}

#[test]
fn interrupted_descendants_are_unconfirmed_and_cursors_do_not_cross_owners() {
    let mut b = batch();
    add(
        &mut b,
        "c1_1",
        json!({"type":"node","seq":1,"node_id":"nested","parent_node_id":"root"}),
    );
    add(
        &mut b,
        "c1_1",
        json!({"type":"monitor","seq":2,"context_used":189,"ttft_ms":38}),
    );
    add(
        &mut b,
        "c1_1",
        json!({"type":"status","seq":3,"state":"timeout"}),
    );
    let snap = b.snapshot(&scope()).unwrap();
    assert_eq!(snap["running"], 0);
    assert_eq!(snap["nodes"][0]["context_used"], 189);
    assert_eq!(snap["nodes"][1]["status"], "unknown");
    assert_eq!(b.cursors(&scope()).unwrap(), json!({"c1_1":3}));
    assert_eq!(
        b.cursors(&Scope {
            owner: "another".into(),
            ..scope()
        }),
        Err(Error::WrongScope)
    );
}

#[test]
fn returned_without_success_evidence_differs_from_pending() {
    let mut b = batch();
    add(
        &mut b,
        "c1_1",
        json!({"type":"tool_call","id":"one","seq":1}),
    );
    add(
        &mut b,
        "c1_1",
        json!({"type":"tool_call","id":"two","seq":2}),
    );
    add(
        &mut b,
        "c1_1",
        json!({"type":"tool_result","id":"two","seq":3,"public_text":"output"}),
    );
    let tools = rows(&b)[0]["tools"].take();
    assert_eq!(tools[0]["returned"], false);
    assert_eq!(tools[1]["returned"], true);
    assert_eq!(tools[1]["ok"], Value::Null);
    assert_eq!(tools[1]["summary"], "output");
}
