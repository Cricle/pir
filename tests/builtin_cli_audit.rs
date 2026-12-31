//! Builtin CLI/registry audit: every builtin loads explicitly and exposes its
//! expected tool/command surface, including phone's default-off/replaceable
//! behavior and unknown-builtin diagnostics.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pir::extensions::{ExtensionConfig, ExtensionHandle};
use pir::plugins::PluginHost;

fn plan_only_handle(plan: &[PathBuf]) -> ExtensionHandle {
    let handle = ExtensionHandle::start_plan_only(ExtensionConfig {
        cwd: std::env::current_dir().unwrap(),
        mode: "print".to_owned(),
        has_ui: false,
        ..Default::default()
    });
    handle.set_path_plan(plan.to_vec());
    handle
}

fn host_for(plan: &[PathBuf]) -> PluginHost {
    PluginHost::build(Some(plan_only_handle(plan)), Vec::new())
}

fn names(host: &PluginHost) -> (Vec<String>, Vec<String>, Vec<String>) {
    (
        host.plugins()
            .iter()
            .map(|p| p.info().path.clone())
            .collect(),
        host.registry()
            .resolved_tools()
            .iter()
            .map(|(def, _)| def.name.clone())
            .collect(),
        host.registry()
            .resolved_commands()
            .iter()
            .map(|c| c.invocation_name.clone())
            .collect(),
    )
}

#[test]
fn every_builtin_loads_explicitly_and_exposes_its_surface() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("subagent", &["subagent"], &[]),
        ("mcp", &["list_mcp_resources"], &["mcp"]),
        ("codemode", &["codemode"], &[]),
        ("context-mode", &["ctx_execute", "ctx_search"], &[]),
        ("tool-search", &["tool_search"], &[]),
        ("tool-repair", &[], &[]),
        ("todo", &["todo"], &["todos"]),
        ("memory", &["memory"], &["memory"]),
        (
            "phone",
            &[],
            &["phone-start", "phone-stop", "phone-status", "phone-token"],
        ),
    ];
    for (name, tools, commands) in cases {
        let host = host_for(&[PathBuf::from(format!("builtin:{name}"))]);
        let (plugins, actual_tools, actual_commands) = names(&host);
        assert_eq!(plugins, vec![format!("builtin:{name}")], "{name}");
        for tool in *tools {
            assert!(
                actual_tools.iter().any(|t| t == tool),
                "{name}: missing tool {tool}: {actual_tools:?}"
            );
        }
        for command in *commands {
            assert!(
                actual_commands.iter().any(|c| c == command),
                "{name}: missing command {command}: {actual_commands:?}"
            );
        }
        let registry = host.registry();
        assert!(
            !registry
                .diagnostics()
                .iter()
                .any(|d| d.kind == pir::plugins::DiagnosticKind::Error),
            "{name}: {:?}",
            registry.diagnostics()
        );
    }
}

#[test]
fn default_plan_is_empty() {
    let plan = pir::plugins::order_extension_paths(&[], &[], false);
    let host = host_for(&plan);
    let (plugins, tools, _) = names(&host);
    // Upstream pi ships no default extensions; the default plan carries no
    // builtin. Each one still loads on demand — `-e builtin:<name>`,
    // `settings.extensions`, or a `--tools` entry naming one of its tools.
    assert!(
        plugins.is_empty(),
        "the default plan must carry no builtins: {plugins:?}"
    );
    // No builtin tool may quietly reappear through the default plan.
    for tool in [
        "subagent",
        "submit_plan",
        "todo",
        "ctx_execute",
        "codemode",
        "tool_search",
        "memory",
    ] {
        assert!(
            !tools.iter().any(|t| t == tool),
            "{tool} must not be on the default plan: {tools:?}"
        );
    }
}

#[test]
fn disabled_builtins_and_only_builtin_and_unknown_diagnostic() {
    for name in pir::plugins::builtin_names() {
        let plan = pir::plugins::order_extension_paths(
            &[PathBuf::from(format!("builtin:{name}"))],
            &[],
            false,
        );
        let disabled: BTreeSet<String> = [name.to_owned()].into_iter().collect();
        let filtered = pir::plugins::filter_disabled_builtins(&plan, &disabled);
        assert!(
            !filtered
                .iter()
                .any(|p| p.to_string_lossy() == format!("builtin:{name}")),
            "{name} survived disabled filter"
        );
    }

    let only = pir::plugins::order_extension_paths(&[PathBuf::from("builtin:todo")], &[], true);
    assert_eq!(only, vec![PathBuf::from("builtin:todo")]);
    let (plugins, _, _) = names(&host_for(&only));
    assert_eq!(plugins, vec!["builtin:todo".to_owned()]);

    let host = host_for(&[PathBuf::from("builtin:nope")]);
    let registry = host.registry();
    assert!(
        registry.diagnostics().iter().any(|d| d
            .message
            .contains("Unknown built-in extension: builtin:nope")),
        "{:?}",
        registry.diagnostics()
    );
}

// --- Real print-mode exposure against a loopback mock provider -------------

fn spawn_mock() -> (u16, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let bodies2 = Arc::clone(&bodies);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(i + 4);
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let len = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < header_end + len {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let body = String::from_utf8_lossy(&request[header_end..]).to_string();
            bodies2.lock().unwrap().push(body);
            let delta = serde_json::json!({"role":"assistant","content":"OK"});
            let chunk = serde_json::json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"mock-model","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
            let done = serde_json::json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"mock-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            let events = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", events.len(), events);
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (port, bodies)
}

fn write_agent(dir: &std::path::Path, port: u16, settings: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("models.json"),
        format!(r#"{{"providers":{{"mock":{{"name":"Mock","baseUrl":"http://127.0.0.1:{port}/v1","api":"openai-completions","apiKey":"k","models":[{{"id":"mock-model","name":"M","api":"openai-completions","baseUrl":"http://127.0.0.1:{port}/v1","reasoning":false,"input":["text"],"contextWindow":100000,"maxTokens":1024}}]}}}}}}"#),
    ).unwrap();
    std::fs::write(dir.join("settings.json"), settings).unwrap();
}

fn run_print(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_pir"))
        .current_dir(dir)
        .env("PIR_AGENT_DIR", dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("PI_OFFLINE", "1")
        .env("PI_SKIP_VERSION_CHECK", "1")
        .args(args)
        .output()
        .expect("run pir")
}

fn wire_tools(
    dir: &std::path::Path,
    bodies: &Arc<Mutex<Vec<String>>>,
    extra: &[&str],
) -> Vec<String> {
    let mut args = vec![
        "print",
        "hi",
        "--no-session",
        "--no-context-files",
        "--provider",
        "mock",
        "--model",
        "mock-model",
    ];
    args.extend_from_slice(extra);
    let output = run_print(dir, &args);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = bodies
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("captured request");
    let json: serde_json::Value = serde_json::from_str(&body).expect("request body");
    // `--no-tools` omits the wire field entirely rather than sending `[]`.
    json.get("tools")
        .and_then(serde_json::Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn print_default_wire_surface_is_the_core_four() {
    let (port, bodies) = spawn_mock();
    let dir = std::env::temp_dir().join(format!("pir-zz-builtin-a-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_agent(&dir, port, "{}");
    let tools = wire_tools(&dir, &bodies, &[]);
    // Upstream pi's default surface was read, bash, edit, write; pir's
    // DEFAULT_TOOL_NAMES adds the native `grep` (it honors .gitignore instead
    // of walking target/ like a bash `grep -r`). No builtin is loaded by
    // default, so no builtin tool can be declared.
    let mut expected = vec![
        "read".to_owned(),
        "bash".to_owned(),
        "edit".to_owned(),
        "write".to_owned(),
    ];
    #[cfg(feature = "grep-find")]
    expected.push("grep".to_owned());
    assert_eq!(
        tools, expected,
        "the default print wire surface must be the default tool set: {tools:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn print_tools_flag_activates_codemode_and_tool_search() {
    let (port, bodies) = spawn_mock();
    let dir = std::env::temp_dir().join(format!("pir-zz-builtin-b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_agent(
        &dir,
        port,
        r#"{"disabledBuiltinExtensions":["mode","plan"]}"#,
    );
    let tools = wire_tools(&dir, &bodies, &["--tools", "codemode,tool_search"]);
    for expected in ["codemode", "tool_search"] {
        assert!(
            tools.iter().any(|t| t == expected),
            "missing {expected}: {tools:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn print_settings_disable_and_no_mcp_and_unknown_builtin() {
    let (port, bodies) = spawn_mock();
    let dir = std::env::temp_dir().join(format!("pir-zz-builtin-c-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_agent(
        &dir,
        port,
        r#"{"disabledBuiltinExtensions":["context-mode","todo","subagent"]}"#,
    );
    let tools = wire_tools(&dir, &bodies, &["--no-mcp"]);
    for gone in ["ctx_execute", "ctx_search", "todo", "subagent"] {
        assert!(
            !tools.iter().any(|t| t == gone),
            "{gone} survived: {tools:?}"
        );
    }
    // todo's /todos command is gone with the builtin; core tools remain.
    assert!(tools.iter().any(|t| t == "bash"), "{tools:?}");

    let output = run_print(
        &dir,
        &[
            "print",
            "hi",
            "--no-session",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "-e",
            "builtin:nope",
            "--only-builtin",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Unknown built-in extension: builtin:nope"),
        "status={:?} stderr={stderr}",
        output.status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn print_explicit_e_builtin_each_loads_without_error() {
    let (port, _bodies) = spawn_mock();
    let dir = std::env::temp_dir().join(format!("pir-zz-builtin-e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_agent(&dir, port, "{}");
    for name in pir::plugins::builtin_names() {
        let output = run_print(
            &dir,
            &[
                "print",
                "hi",
                "--no-session",
                "--no-context-files",
                "--provider",
                "mock",
                "--model",
                "mock-model",
                "--only-builtin",
                "-e",
                &format!("builtin:{name}"),
            ],
        );
        assert!(
            output.status.success(),
            "{name}: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tools_flag_alone_loads_the_builtin_that_registers_the_tool() {
    let (port, bodies) = spawn_mock();
    let dir = std::env::temp_dir().join(format!("pir-zz-builtin-g-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_agent(&dir, port, "{}");
    // No `-e`: `--tools todo` must resolve the default-off builtin on its own.
    let tools = wire_tools(&dir, &bodies, &["--tools", "todo"]);
    assert_eq!(
        tools,
        vec!["todo".to_owned()],
        "--tools todo must enable the builtin that registers it: {tools:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn print_no_tools_flags_keep_extension_tool_semantics() {
    let (port, bodies) = spawn_mock();
    let dir = std::env::temp_dir().join(format!("pir-zz-builtin-f-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // `todo` is default-off, so it must be named on the path plan — the
    // `--no-builtin-tools` / `--tools todo` cases below are about the
    // SELECTION, not about a default-on builtin.
    write_agent(&dir, port, "{}");
    let tools = wire_tools(&dir, &bodies, &["-e", "builtin:todo", "--no-builtin-tools"]);
    assert!(
        tools.iter().any(|t| t == "todo"),
        "--no-builtin-tools dropped extension tool: {tools:?}"
    );
    assert!(!tools.iter().any(|t| t == "bash"), "{tools:?}");
    bodies.lock().unwrap().clear();
    let tools = wire_tools(&dir, &bodies, &["-e", "builtin:todo", "--no-tools"]);
    assert!(tools.is_empty(), "--no-tools declared tools: {tools:?}");
    bodies.lock().unwrap().clear();
    let tools = wire_tools(&dir, &bodies, &["-e", "builtin:todo", "--tools", "todo"]);
    assert_eq!(tools, vec!["todo".to_owned()], "{tools:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
