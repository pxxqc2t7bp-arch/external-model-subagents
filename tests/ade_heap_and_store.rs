//! Layer 4: 4 MiB heap-capped MCP stdio responses, 4-language lexical symbol extraction
//! accuracy, Repo Map hard token budget, and 10k-file local completion latency.

use ade_core::{
    prompt::{complete_local, LocalCompletionIndex},
    repo_map::{
        langs::{LexSymbolExtractor, SymbolExtractor},
        FileEntry, RepoMapIndex,
    },
    RepoSymbol, SymbolTier,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ade-lane-t-heap-{label}-{}-{}-{}",
            std::process::id(),
            ade_core::now_ms(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=ADE Test", "-c", "user.email=ade@test.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn temp_git_repo(label: &str) -> TempDir {
    let dir = TempDir::new(label);
    git(dir.path(), &["init", "--quiet"]);
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "pub fn seed() {}\n").unwrap();
    fs::write(dir.path().join(".gitignore"), ".build/\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "seed"]);
    dir
}

#[test]
fn stdio_mcp_survives_four_megabyte_heap_cap_for_init_list_and_ade_views() {
    let repo = temp_git_repo("mcp");
    let cwd = repo.path().to_str().unwrap().to_owned();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"))
        .env("EXT_MODELS_MAX_HEAP_MB", "4")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let requests = [
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "ade-lane-t", "version": "1.0"}
            }
        }),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "status", "arguments": {"view": "ade_map", "cwd": cwd}}
        }),
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "status", "arguments": {"view": "ade_room", "cwd": cwd}}
        }),
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "status", "arguments": {"view": "ade_plan", "cwd": cwd}}
        }),
    ];
    for request in &requests {
        writeln!(stdin, "{request}").unwrap();
    }
    stdin.flush().unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut responses: BTreeMap<u64, Value> = BTreeMap::new();
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while responses.len() < 5 {
        line.clear();
        let read = reader.read_line(&mut line).unwrap();
        assert!(
            read > 0,
            "MCP server exited early after {} responses (remaining ids missing)",
            responses.len()
        );
        assert!(Instant::now() < deadline, "MCP server timed out");
        let value: Value = serde_json::from_str(line.trim())
            .unwrap_or_else(|err| panic!("invalid JSON-RPC line: {err}: {line}"));
        if let Some(id) = value["id"].as_u64() {
            responses.insert(id, value);
        }
    }
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "4 MiB heap-capped MCP server must exit cleanly, got {status}"
    );

    let init = &responses[&1];
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "ext-models-mcp");

    let tools = responses[&2]["result"]["tools"]
        .as_array()
        .expect("tools/list returns tools");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["dispatch", "status"]);

    let structured = |id: u64| -> Value {
        let response = &responses[&id];
        assert!(response.get("error").is_none(), "id {id} error: {response}");
        let result = &response["result"];
        assert_ne!(result["isError"], true, "id {id} tool error: {result}");
        let text = result["content"][0]["text"].as_str().expect("tool text content");
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(result["structuredContent"], parsed);
        parsed
    };

    let map = structured(3);
    assert!(!map["head_oid"].as_str().unwrap().is_empty());
    assert_eq!(map["token_budget"], 600);
    let rendered = map["rendered"].as_str().unwrap();
    assert!(rendered.contains("# Repo Map"));
    assert!(rendered.contains("src/lib.rs"));
    assert!(rendered.contains("seed"));
    assert!(map["estimated_tokens"].as_u64().unwrap() <= 600);
    assert!(map["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|file| file["path"] == "src/lib.rs"));
    assert!(map["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .any(|symbol| symbol["name"] == "seed"));

    let room = structured(4);
    assert_eq!(room["room_id"], "workspace");
    assert!(room["events"].is_array());
    assert!(room["participants"].is_array());
    assert!(room["seq"].is_number());

    let plan = structured(5);
    assert!(
        matches!(plan["workflow_mode"].as_str(), Some("chat" | "quick" | "plan")),
        "unexpected workflow_mode: {}",
        plan["workflow_mode"]
    );
    assert!(plan["workflow"].is_object());
    assert!(plan["quick_tasks"].is_array());
    assert!(plan.get("plan").is_some());
}

#[test]
fn lexical_symbol_extractor_matches_all_language_fixtures_without_comment_or_string_false_positives() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("ade-core/tests/fixtures");
    let expected: Value =
        serde_json::from_str(&fs::read_to_string(fixtures.join("expected_symbols.json")).unwrap())
            .unwrap();
    let expected = expected.as_object().expect("expected_symbols map");
    assert_eq!(expected.len(), 4, "all four language fixtures must be covered");
    let extractor = LexSymbolExtractor;
    let mut violations = Vec::new();
    for (file, spec) in expected {
        let source = fs::read_to_string(fixtures.join(file))
            .unwrap_or_else(|err| panic!("missing fixture {file}: {err}"));
        let symbols = extractor.extract_symbols(file, &source);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        for must in spec["must_include"].as_array().unwrap() {
            let must = must.as_str().unwrap();
            if !names.contains(&must) {
                violations.push(format!(
                    "{file}: missing required symbol {must:?}; extracted={names:?}"
                ));
            }
        }
        for forbidden in spec["must_exclude"].as_array().unwrap() {
            let forbidden = forbidden.as_str().unwrap();
            if names.contains(&forbidden) {
                violations.push(format!(
                    "{file}: false positive extracted {forbidden:?}; extracted={names:?}"
                ));
            }
            if symbols
                .iter()
                .any(|symbol| symbol.signature.contains(forbidden))
            {
                violations.push(format!(
                    "{file}: false positive leaked into signature: {forbidden:?}"
                ));
            }
        }
        if symbols.is_empty() {
            violations.push(format!("{file}: no symbols extracted"));
        }
        for symbol in &symbols {
            if symbol.path != *file {
                violations.push(format!("{file}: wrong symbol path {}", symbol.path));
            }
            if symbol.tier != SymbolTier::Lex {
                violations.push(format!("{file}: wrong tier for {}", symbol.name));
            }
            if symbol.line < 1 || symbol.end_line < symbol.line {
                violations.push(format!(
                    "{file}: invalid range {}-{} for {}",
                    symbol.line, symbol.end_line, symbol.name
                ));
            }
            if symbol.signature.is_empty() {
                violations.push(format!("{file}: empty signature for {}", symbol.name));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "symbol extraction fixture violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn repo_map_render_slice_never_exceeds_token_budget() {
    let mut files = BTreeMap::new();
    for index in 0..30 {
        let path = format!("src/module_{index:02}/very_long_file_name_{index}.rs");
        let symbols: Vec<RepoSymbol> = (0..25)
            .map(|symbol_index| RepoSymbol {
                name: format!("very_long_symbol_name_{index}_{symbol_index}"),
                kind: "function".into(),
                path: path.clone(),
                line: (symbol_index + 1) as u32,
                end_line: (symbol_index + 2) as u32,
                signature: format!(
                    "pub fn very_long_symbol_name_{index}_{symbol_index}(alpha: usize, beta: &str) -> Result<(), String>"
                ),
                tier: SymbolTier::Lex,
            })
            .collect();
        files.insert(
            path.clone(),
            FileEntry {
                path,
                content_sha256: "hash".into(),
                doc_version: 0,
                tier: SymbolTier::Lex,
                symbols,
                rank: 0.0,
            },
        );
    }
    let index = RepoMapIndex {
        head_oid: "head-oid".into(),
        files,
        edges: Vec::new(),
    };
    for requested in [0usize, 1, 50, 200, 600, 2_000, 9_999] {
        let slice = index.render_slice(requested, &["src/module_01/very_long_file_name_1.rs".into()], Some("module_0"));
        let clamped = if requested == 0 {
            600
        } else {
            requested.clamp(200, 2_000)
        };
        assert_eq!(slice.token_budget, clamped, "budget {requested} clamp");
        assert!(
            slice.estimated_tokens <= slice.token_budget,
            "budget {requested}: estimated {} > {}",
            slice.estimated_tokens,
            slice.token_budget
        );
        assert!(
            slice.rendered.chars().count() <= slice.token_budget * 4,
            "budget {requested}: rendered chars {} > {}",
            slice.rendered.chars().count(),
            slice.token_budget * 4
        );
        assert!(slice.rendered.starts_with("# Repo Map\n"));
        // No truncated symbol block may slip past the ceiling.
        assert_eq!(
            slice.estimated_tokens,
            slice.rendered.chars().count().div_ceil(4)
        );
    }
    // Round-trip cache JSON and search remain intact.
    let restored = RepoMapIndex::from_json(&index.to_json()).unwrap();
    assert_eq!(restored, index);
    assert_eq!(index.search("symbol_name_2_", 5).len(), 5);
}

#[test]
fn ten_thousand_file_local_completion_is_precise_and_fast() {
    let files: Vec<String> = (0..10_000)
        .map(|index| format!("src/module/file_{index:05}.rs"))
        .collect();
    let symbols = vec![RepoSymbol {
        name: "parse_config".into(),
        kind: "function".into(),
        path: "src/module/file_00042.rs".into(),
        line: 10,
        end_line: 20,
        signature: "fn parse_config()".into(),
        tier: SymbolTier::Lex,
    }];
    let index = LocalCompletionIndex::from_parts(
        files,
        symbols,
        vec!["reviewer".into(), "coder".into()],
    );

    // Warm-up query (not measured) so caches/allocator are primed in debug builds too.
    let warm = complete_local("@src/module/file_00001", 23, &index, 5);
    assert_eq!(warm[0].insert_text, "@src/module/file_00001.rs");

    let draft = "@src/module/file_09999";
    let started = Instant::now();
    let items = complete_local(draft, draft.len(), &index, 5);
    let precise = started.elapsed();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].insert_text, "@src/module/file_09999.rs");
    assert_eq!(items[0].kind.as_str(), "file");
    let precise_limit_ms = if cfg!(debug_assertions) { 50 } else { 5 };
    eprintln!("10k-file precise @ completion: {precise:?}");
    assert!(
        precise.as_millis() < precise_limit_ms,
        "precise completion took {precise:?} (limit {precise_limit_ms}ms)"
    );

    let broad_started = Instant::now();
    let broad = complete_local("@file_", 6, &index, 5);
    let broad_elapsed = broad_started.elapsed();
    assert_eq!(broad.len(), 5);
    assert!(broad.iter().all(|item| item.insert_text.contains("file_")));
    let broad_limit_ms = if cfg!(debug_assertions) { 50 } else { 5 };
    eprintln!("10k-file broad @ completion: {broad_elapsed:?}");
    assert!(
        broad_elapsed.as_millis() < broad_limit_ms,
        "broad completion took {broad_elapsed:?} (limit {broad_limit_ms}ms)"
    );

    // Symbols, roles, slash commands and templates are also resolved locally.
    assert_eq!(
        complete_local("@parse", 6, &index, 5)[0].insert_text,
        "@parse_config"
    );
    assert_eq!(complete_local("@rev", 4, &index, 5)[0].insert_text, "@reviewer");
    assert_eq!(complete_local("/en", 3, &index, 2)[0].label, "/enhance");
    let template = complete_local("fix ", 4, &index, 2);
    assert_eq!(template[0].kind.as_str(), "template");
    assert!(complete_local("@zzz_no_match", 14, &index, 5).is_empty());
    assert!(complete_local("@file_", 6, &index, 0).is_empty());
}
