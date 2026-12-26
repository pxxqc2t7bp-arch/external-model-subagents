use ext_models_mcp::{
    harness::catalog::Cooldowns,
    swarm::types::SwarmSpec,
    usage::{Budget, CallMetrics, RawUsage},
};
use serde_json::{json, Value};
use std::{sync::Barrier, thread, time::Duration};

#[test]
fn monotonic_expiry_refresh_eviction_and_disable() {
    let secs = Duration::from_secs;
    let mut table = Cooldowns::default();
    table.record_at("cli", "provider", secs(0), secs(300));
    table.record_at("cli", "provider", secs(50), secs(300));
    assert_eq!(
        table
            .active_at(Duration::from_millis(349_999))
            .collect::<Vec<_>>(),
        [("cli", "provider", 1)]
    );
    assert_eq!(table.active_at(secs(350)).count(), 0);
    for index in 0..32 {
        table.record_at(
            "cli",
            &index.to_string(),
            secs(400),
            secs(if index == 3 { 1 } else { 10 }),
        );
    }
    for name in ["other", "another"] {
        table.record_at("cli", name, secs(400), secs(20));
    }
    assert_eq!(table.active_at(secs(400)).count(), 32);
    assert!(!table
        .active_at(secs(400))
        .any(|(_, provider, _)| matches!(provider, "3" | "0")));
    table.record_at("cli", "another", secs(400), Duration::ZERO);
    assert_eq!(table.active_at(secs(400)).count(), 31);
}

#[test]
fn race_for_last_reservation() {
    let budget = Budget::parse(&json!({"max_starts": 2})).unwrap();
    budget.reserve().unwrap();
    let gate = Barrier::new(16);
    thread::scope(|scope| {
        let workers: Vec<_> = (0..16)
            .map(|_| {
                thread::Builder::new()
                    .stack_size(256 * 1024)
                    .spawn_scoped(scope, || {
                        gate.wait();
                        budget.reserve().is_ok()
                    })
                    .unwrap()
            })
            .collect();
        assert_eq!(
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap() as u32)
                .sum::<u32>(),
            1
        );
    });
}

#[test]
fn completed_usage_only_blocks_future_starts() {
    let budget = Budget::parse(&json!({"soft_total_tokens": 30})).unwrap();
    budget.reserve().unwrap();
    budget.reserve().unwrap();
    let mut completed = CallMetrics {
        usage: RawUsage {
            total_tokens: 30,
            ..RawUsage::default()
        },
        ..CallMetrics::default()
    };
    budget.complete(&completed);
    assert!(budget
        .reserve()
        .unwrap_err()
        .to_string()
        .contains("used=30"));
    completed.estimated = true;
    completed.usage.total_tokens = 10;
    budget.complete(&completed);
    assert_eq!(
        budget.report(),
        "[budget: starts_reserved=2 | used_tokens=40 | estimated=10 (25.0%)]"
    );
    for invalid in [
        json!(null),
        json!({"max_starts":4294967296u64}),
        json!({"soft_total_tokens":-1}),
        json!({"typo":1}),
    ] {
        assert!(Budget::parse(&invalid).is_err());
    }
}

#[test]
fn offline_recipes_and_tools_contract() {
    let recipe = |raw| {
        SwarmSpec::from_args(&serde_json::from_str::<Value>(raw).unwrap())
            .unwrap()
            .unwrap()
    };
    assert!(
        matches!(recipe(include_str!("../examples/swarm/review.json")), SwarmSpec::Panel {parallel:true, agents, ..} if agents.len()==2)
    );
    assert!(
        matches!(recipe(include_str!("../examples/swarm/fan-in.json")), SwarmSpec::Dag {nodes} if nodes.len()==3)
    );
    let fixture = include_str!("fixtures/tools-list-no-ui.json");
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let mut server = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"))
        .env("EXT_MODELS_MCP_UI", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        server.stdin.take().unwrap(),
        "{}",
        json!({"id":2,"jsonrpc":"2.0","method":"tools/list"})
    )
    .unwrap();
    let output = server.wait_with_output().unwrap();
    assert!(output.status.success());
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed, serde_json::from_str::<Value>(fixture).unwrap());
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["dispatch", "status"]
    );
    assert!(listed.to_string().len() <= 4366 + 256);
}

#[cfg(unix)]
#[test]
fn offline_dispatch() {
    use ext_models_mcp::harness::{build_status_report, execute_dispatch};
    use std::{
        env, fs, os::unix::fs::PermissionsExt, path::Path, process::Command, time::SystemTime,
    };
    if env::var_os("ADMISSION_FIXTURE").is_none() {
        let dir = env::temp_dir().join(format!(
            "admission-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let curl = dir.join("curl");
        fs::write(&curl, "#!/bin/sh\ncat >/dev/null\necho started >> calls\necho 'stderr 429 quota secret-marker' >&2\ncat response\n").unwrap();
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
        let http = ["alpha", "beta"].map(|id| json!({"id":id,"api_key_env":"OFFLINE_TOKEN","endpoint":"http://unused.invalid","default_model":"test-2"}));
        fs::write(dir.join("http.json"), json!(http).to_string()).unwrap();
        let cli = json!([{"id":"fixture","binary":"echo","args":["start","{?model:--model}","{?effort:--effort}","{prompt}"],"resume_args":["resume","{session_id}","{?model:--model={model}}","{effort}","{prompt}"]}]);
        fs::write(dir.join("cli.json"), cli.to_string()).unwrap();
        let result = Command::new(env::current_exe().unwrap())
            .args(["--exact", "offline_dispatch", "--nocapture"])
            .env_clear()
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin")
            .env("ADMISSION_FIXTURE", "1")
            .env("CURL_BIN", curl)
            .env("OFFLINE_TOKEN", "fixture-key")
            .env("EXT_MODELS_HARNESSES_FILE", dir.join("cli.json"))
            .env("EXT_MODELS_HTTP_HARNESSES_FILE", dir.join("http.json"))
            .env("EXT_MODELS_USAGE_FILE", "off")
            .env("EXT_MODELS_MAX_HEAP_MB", "16")
            .current_dir(&dir)
            .output()
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let dispatch = |mut args: Value| {
        args["prompt"] = "inspect".into();
        args["project_rules"] = "off".into();
        execute_dispatch(&args, Default::default())
    };
    for model in [json!(""), json!("  "), json!("bad\nname"), json!(42), json!({})] {
        for args in [
            json!({"harness":"fixture","model":model}),
            json!({"targets":[{"harness":"fixture","model":model}]}),
        ] {
            let (failed, output) = dispatch(args);
            assert!(failed && output.contains("Invalid model"), "{output}");
        }
    }
    let status =
        || serde_json::from_str::<Value>(&build_status_report(Path::new("."), false)).unwrap();
    let calls = || fs::read_to_string("calls").unwrap().lines().count();
    let ok = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}],\"usage\":{\"total_tokens\":30}}\n__HTTP_STATUS__:200\n";
    fs::write("response", "__HTTP_STATUS__:500\n").unwrap();
    assert!(dispatch(json!({"harness":"alpha"})).0);
    assert!(status()["cooldowns"].is_null());
    fs::write("response", "__HTTP_STATUS__:429\n").unwrap();
    assert!(dispatch(json!({"harness":"alpha"})).0);
    let active = status();
    let entry = &active["cooldowns"][0];
    assert_eq!(entry["harness"], "alpha");
    assert_eq!(entry["provider"], "alpha");
    assert!((1..=300).contains(&entry["remaining_secs"].as_u64().unwrap()));
    assert!(!active["cooldowns"].to_string().contains("secret-marker"));
    let only_alpha = dispatch(json!({"harness":"auto","provider":"alpha"}));
    assert!(only_alpha.0 && only_alpha.1.contains("alpha/alpha ("));
    fs::write("response", ok).unwrap();
    let auto = json!({"harness":"auto","model":"test-2"});
    assert!(dispatch(auto.clone()).1.contains("harness=beta"));
    let explicit = dispatch(json!({"harness":"alpha","provider":"alpha","model":"TEST-2"}));
    assert!(
        !explicit.0
            && ["harness=alpha", "provider=alpha", "model=TEST-2"]
                .iter()
                .all(|s| explicit.1.contains(s)),
        "{explicit:?}"
    );
    fs::write("response", "data: {\"error\":{\"type\":\"rate_limit_error\",\"message\":\"unavailable\"}}\n__HTTP_STATUS__:200\n").unwrap();
    assert!(dispatch(auto.clone()).0);
    let before = calls();
    let blocked = dispatch(auto);
    assert!(
        blocked.0
            && ["cooling down", "alpha/alpha (", "beta/beta (", "s)"]
                .iter()
                .all(|s| blocked.1.contains(s)),
        "{blocked:?}"
    );
    assert_eq!(calls(), before);
    assert!(!dispatch(json!({"harness":"auto","model":"test-1"}))
        .1
        .contains("cooling down"));

    fs::write("response", ok).unwrap();
    let dag = json!({"type":"dag","nodes":[{"id":"first","harness":"alpha"},{"id":"second","depends_on":["first"],"harness":"beta"},{"id":"third","depends_on":["second"],"harness":"alpha"}]});
    let (failed, report) = dispatch(json!({"swarm":dag,"budget":{"soft_total_tokens":30}}));
    assert!(
        failed
            && [
                "first: done",
                "second: pruned",
                "third: pruned",
                "budget.soft_total_tokens=30",
                "used_tokens=30",
                "estimated=0"
            ]
            .iter()
            .all(|s| report.contains(s)),
        "{report}"
    );
    assert_eq!(calls(), before + 1);
    let agent = json!({"harness":"beta"});
    for mut args in [
        agent.clone(),
        json!({"targets":[agent,agent]}),
        json!({"swarm":{"type":"panel","agents":[agent,agent]}}),
        json!({"swarm":{"type":"panel","parallel":false,"agents":[agent,agent]}}),
        json!({"swarm":{"type":"pipeline","stages":[agent]}}),
        json!({"swarm":{"type":"debate","proposer":agent,"challenger":agent,"judge":agent}}),
    ] {
        args["budget"] = json!({"max_starts":0});
        let (failed, report) = dispatch(args);
        assert!(
            failed && report.contains("max_starts=0") && report.contains("starts_reserved=0"),
            "{report}"
        );
    }
    assert_eq!(calls(), before + 1);

    for (args, expected) in [
        (json!({}), "start inspect"),
        (json!({"effort":""}), "start inspect"),
        (
            json!({"model":"m","effort":"high"}),
            "start --model m --effort high inspect",
        ),
        (
            json!({"session_id":"session","model":"m","effort":"high"}),
            "resume session --model=m high inspect",
        ),
    ] {
        let mut args = args;
        args["harness"] = "fixture".into();
        args["budget"] = json!({"soft_total_tokens": 1});
        let (failed, report) = dispatch(args);
        assert!(
            !failed && report.contains(expected) && report.contains("(100.0%)"),
            "{report}"
        );
    }
}
