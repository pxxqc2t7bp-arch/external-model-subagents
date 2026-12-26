//! Generate a self-contained sample with synthetic events only.
use serde_json::json;
use subagent_monitor::{Batch, Registration, Scope, Source};
fn main() {
    let scope = Scope {
        owner: "demo".into(),
        dispatch_ref: "sample".into(),
        group_id: "c16579".into(),
    };
    let mut b = Batch::new(scope.clone()).unwrap();
    for (i, (label, ms, count, done, text)) in [
        (
            "命令清单",
            31825,
            2,
            true,
            "已返回命令清单，未确认实际读取仓库。",
        ),
        ("仓库检查", 600106, 34, false, ""),
        (
            "Vela / System One",
            101908,
            4,
            true,
            "已返回 Vela / System One 报告。",
        ),
        ("超级牛马卡片", 40607, 6, true, "已返回卡片报告。"),
        (
            "部分输出",
            300125,
            24,
            false,
            "只收到部分正文，未取得完整报告。",
        ),
        ("同会话续跑", 120137, 0, false, ""),
    ]
    .into_iter()
    .enumerate()
    {
        let call = format!("c16579_{}", i + 1);
        b.register(
            &scope,
            Registration {
                call_id: &call,
                source: Source::Local,
                harness: "freehand",
                label,
                parent: None,
                resumed_from: (i == 5).then_some("c16579_5"),
                persistent: true,
            },
        )
        .unwrap();
        let mut seq = 0;
        let mut push = |mut v: serde_json::Value| {
            seq += 1;
            v["seq"] = seq.into();
            b.ingest(&scope, &call, &v).unwrap();
        };
        push(json!({"type":"started"}));
        push(json!({"type":"session","session_id":format!("sample-{}",(i+1).min(5))}));
        for j in 1..=count {
            let id = j.to_string();
            push(json!({"type":"tool_call","id":id,"public_title":format!("示例步骤 {j}")}));
            push(json!({"type":"tool_result","id":id,"public_text":"模拟回放，未载入原始内容"}));
        }
        if !text.is_empty() {
            push(json!({"type":if done{"report_received"}else{"message"},"public_text":text}));
        }
        push(json!({"type":"status","state":if done{"completed"}else{"timeout"},"duration_ms":ms}));
    }
    let data = json!({"demo":true,"groups":[scope.group_id],"batch":b.snapshot(&scope).unwrap()});
    println!(
        "{}",
        include_str!("../web/index.html")
            .replace("/*DEMO*/null", &data.to_string().replace('<', "\\u003c"))
    );
}
