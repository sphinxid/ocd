//! End-to-end tests of the built binary with isolated XDG directories: `debug paths`, the
//! background service (`service set/start/status/stop`), `debug config`, `models` with a custom
//! provider, and `run` against a mock OpenAI-compatible SSE provider.

mod common;

use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use axum::{Router, body::Body, response::Response, routing::post};
use serde_json::{Value, json};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

/// A mock OpenAI-compatible provider: a `read` tool call when the prompt says USE_TOOL, else text. Records the
/// kind of each request (`title` or `step`) in arrival order.
fn start_mock() -> (u16, Arc<Mutex<Vec<&'static str>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| async move {
            let text = body.0.to_string();
            let title = text.contains("You name conversations");
            log.lock().unwrap().push(if title { "title" } else { "step" });
            if title {
                return sse(&[
                    json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":"Mock title"}}]}),
                    json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                ]);
            }
            if text.contains("HANG_NOW") {
                // Headers, then nothing: the request stays pending until the client gives up on it.
                let body = Body::from_stream(futures::stream::pending::<Result<Vec<u8>, std::io::Error>>());
                return Response::builder().header("content-type", "text/event-stream").body(body).unwrap();
            }
            if text.contains("REFUSE") {
                return Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"error": {"message": "mock refuses", "type": "invalid_request_error"}}).to_string()))
                    .unwrap();
            }
            let has_tool_result = body.0["messages"].as_array().is_some_and(|m| m.iter().any(|m| m["role"] == "tool"));
            if text.contains("BG_SHELL") {
                if has_tool_result {
                    return sse(&[
                        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","content":"Waiting for the command."}}]}),
                        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    ]);
                }
                return sse(&[
                    json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"sleep 30\",\"background\":true}"}}]}}]}),
                    json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
                ]);
            }
            if text.contains("PERSISTENT_SHELL") {
                if has_tool_result {
                    return sse(&[
                        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","content":"Server started."}}]}),
                        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    ]);
                }
                return sse(&[
                    json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"sleep 60\",\"persistent\":true}"}}]}}]}),
                    json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
                ]);
            }
            if text.contains("ENV_TOKEN") && !has_tool_result {
                return sse(&[
                    json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"echo token=${OSC7577_TOKEN-unset}\"}"}}]}}]}),
                    json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
                ]);
            }
            if text.contains("USE_TOOL") && !has_tool_result {
                return sse(&[
                    json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read","arguments":"{\"path\":\"hello.txt\"}"}}]}}]}),
                    json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}),
                ]);
            }
            sse(&[
                json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello "}}]}),
                json!({"id":"c","choices":[{"index":0,"delta":{"content":"from mock."}}]}),
                json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}),
            ])
        }),
    );
    // Keep the listener the port came from: probing a free port and binding it again races other tests.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    (port, requests)
}

fn write_config(env: &common::Env, provider_port: u16) {
    std::fs::write(
        env.path("work/opencode.json"),
        json!({
            "model": "mock/m1",
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{provider_port}/v1"), "apiKey": "secret-key"},
                "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
            }}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(env.path("work/hello.txt"), "hello from file\n").unwrap();
}

#[test]
fn debug_paths_lists_global_paths_without_a_server() {
    let env = common::Env::new();
    let out = env.run(&["debug", "paths"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = common::text(&out.stdout);
    let data = env.path("data").join("opencode");
    let tmp = oc_util::fs::canonicalize(std::env::temp_dir().join("opencode")).unwrap();
    let expected = [
        ("home", env.path("home")),
        ("data", data.clone()),
        ("cache", env.path("cache").join("opencode")),
        ("config", env.path("config").join("opencode")),
        ("state", env.path("state").join("opencode")),
        ("tmp", tmp),
        ("bin", env.path("cache").join("opencode").join("bin")),
        ("log", data.join("log")),
        ("repos", data.join("repos")),
        ("db", data.join("opencode.db")),
    ]
    .iter()
    .map(|(k, v)| format!("{k:<10} {}\n", v.display()))
    .collect::<String>();
    assert_eq!(stdout, expected);
    // directories are created as a side effect; no service was started
    assert!(env.path("state/opencode").is_dir());
    assert!(!env.path("state/opencode/service.json").exists());

    let out = env.run(&["debug", "paths", "db"]);
    assert_eq!(common::text(&out.stdout), format!("{}\n", data.join("opencode.db").display()));
}

/// `--wizard` with keys arriving in chunks on a piped stdin (each chunk one read, like keystrokes): no colors,
/// no terminal width, then the built command runs.
fn wizard(env: &common::Env, args: &[&str], chunks: &[&str]) -> std::process::Output {
    use std::io::Write;
    let mut child = env
        .command(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for chunk in chunks {
        std::thread::sleep(std::time::Duration::from_millis(400));
        stdin.write_all(chunk.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(400));
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// The prompt's figures as the platform's theme draws them (`windowsTheme` on Windows).
fn figures(text: &str) -> String {
    if !cfg!(windows) {
        return text.to_string();
    }
    text.replace('❯', ">").replace('›', "»").replace('…', "...").replace('✔', "√")
}

#[test]
fn wizard_builds_runs_cancels_and_validates() {
    let env = common::Env::new();
    let out = wizard(&env, &["debug", "paths", "--wizard"], &["y", "\x1b[B", "\r", "\r"]);
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    let stdout = common::text(&out.stdout);
    assert!(stdout.contains(" · Command wizard\nocd command line interface\nBuild a command interactively. Press Ctrl+C to cancel.\n\n"));
    assert!(stdout.contains(&figures("Current command\n  $ ocd debug paths\n\nPATHS · ARGUMENTS\n\x1b[?25l? Set Name? › (y/N)\x1b[2K\x1b[1G")), "{stdout}");
    assert!(stdout.contains(&figures("✔ Name …  home\n\x1b[?25h\nCommand ready\n  $ ocd debug paths home\n\n")), "{stdout}");
    assert!(stdout.ends_with(&figures(&format!("✔ Run this command? … yes / no\n\x1b[?25h\n{}\n", env.path("home").display()))), "{stdout}");

    // escape quits: exit 0
    let out = wizard(&env, &["session", "--wizard"], &["\x1b"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(common::text(&out.stdout).ends_with("\x1b[?25h\nWizard cancelled.\n"));

    // a value the flag's own parser rejects
    let out = wizard(&env, &["stats", "--wizard"], &["y", "-1", "\r"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        common::text(&out.stderr),
        "~effect/cli/CliError/InvalidValue: Invalid value for flag --days: \"-1\". Expected: Schema validation failed: Expected a value greater than or equal to 0\n"
    );

    // the end of input ends the wizard like a quit key
    let out = wizard(&env, &["--wizard"], &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(common::text(&out.stdout).ends_with("↓ stats \x1b[?25h\nWizard cancelled.\n"));
}

#[test]
fn version_and_parse_errors() {
    let env = common::Env::new();
    let out = env.run(&["--version"]);
    assert_eq!(common::text(&out.stdout), common::version_line());
    let out = env.run(&["run", "--format", "xml"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(common::text(&out.stdout).starts_with("DESCRIPTION\n  Run OpenCode with a message\n"));
    assert_eq!(common::text(&out.stderr), "\nERROR\n  Invalid value for flag --format: \"xml\". Expected: \"default\" | \"json\"\n");
}

#[test]
fn service_lifecycle_debug_config_and_models() {
    let env = common::Env::new();
    write_config(&env, 9);
    let port = free_port();
    let set = env.run(&["service", "set", "port", &port.to_string()]);
    assert_eq!(set.status.code(), Some(0), "{}", common::text(&set.stderr));
    assert_eq!(common::text(&env.run(&["service", "get", "port"]).stdout), format!("{port}\n"));
    assert_eq!(common::text(&env.run(&["service", "status"]).stdout), "stopped\n");

    let start = env.run(&["service", "start"]);
    assert_eq!(common::text(&start.stdout), format!("http://127.0.0.1:{port}\n"), "{}", common::text(&start.stderr));
    let registration: Value = serde_json::from_str(&std::fs::read_to_string(env.path("state/opencode/service.json")).unwrap()).unwrap();
    assert_eq!(registration["url"], format!("http://127.0.0.1:{port}"));
    assert_eq!(registration["version"], "2.5.1");
    // the generated password was persisted in the service config
    let config: Value = serde_json::from_str(&std::fs::read_to_string(env.path("config/opencode/service.json")).unwrap()).unwrap();
    assert_eq!(config["password"], registration["password"]);
    assert_eq!(common::text(&env.run(&["service", "status"]).stdout), format!("http://127.0.0.1:{port}\n"));

    let debug = env.run(&["debug", "config"]);
    assert_eq!(debug.status.code(), Some(0), "{}", common::text(&debug.stderr));
    let entries: Value = serde_json::from_str(&common::text(&debug.stdout)).unwrap();
    let doc = entries.as_array().unwrap().iter().find(|e| e["type"] == "document").unwrap();
    assert_eq!(doc["info"]["providers"]["mock"]["settings"]["apiKey"], "***");

    let models = env.run(&["models"]);
    assert_eq!(models.status.code(), Some(0), "{}", common::text(&models.stderr));
    assert_models(&common::text(&models.stdout));

    let stop = env.run(&["service", "stop"]);
    assert_eq!(stop.status.code(), Some(0));
    assert_eq!(common::text(&env.run(&["service", "status"]).stdout), "stopped\n");
    assert!(!env.path("state/opencode/service.json").exists());
}

/// service-config.test.ts (2.4.3, #66687): an invalid service config is an error the command exits 1 with, and
/// nothing writes over it, not `serve --service` nor `service set`/`unset`; `service status` and `service stop` read
/// only the registration file, so they still find and stop a running service.
#[test]
fn an_invalid_service_config_is_refused_and_kept_while_status_and_stop_work() {
    let env = common::Env::new();
    let file = env.path("config").join("opencode").join("service.json");
    let registration = env.path("state").join("opencode").join("service.json");
    let raw = "{\"hostname\":\"127.0.0.1\",\"port\":\"4096\",\"password\":\"keep-me\",\"env\":{\"KEEP\":\"1\"}}\n";
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::create_dir_all(registration.parent().unwrap()).unwrap();
    std::fs::write(&file, raw).unwrap();
    let message = format!("ServiceConfig.InvalidError: Invalid service config at {}: Expected number | undefined\n  at [\"port\"]\n", file.display());

    // A free port on the command line: should the config ever be read past, nothing reaches a real service.
    let port = free_port().to_string();
    let serve = env.run(&["serve", "--service", "--port", &port]);
    assert_eq!(serve.status.code(), Some(1));
    assert_eq!(common::text(&serve.stderr), message);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);
    assert!(!registration.exists());

    for args in [&["service", "get"][..], &["service", "set", "port", "4097"], &["service", "unset", "port"], &["service", "set", "remote", "true"], &["models"]] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(common::text(&out.stderr), message, "{args:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), raw, "{args:?}");
    }

    // A running service, as far as discovery can tell: its registration and an `/api/info` that answers for it.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = json!({"version": "2.5.1", "pid": 2_147_483_647u32, "urls": []}).to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    std::fs::write(&registration, json!({"id": "running", "version": "2.5.1", "url": url, "pid": 2_147_483_647u32}).to_string()).unwrap();

    let status = env.run(&["service", "status"]);
    assert_eq!((status.status.code(), common::text(&status.stdout), common::text(&status.stderr)), (Some(0), format!("{url}\n"), String::new()));
    let stop = env.run(&["service", "stop"]);
    assert_eq!((stop.status.code(), common::text(&stop.stdout), common::text(&stop.stderr)), (Some(0), String::new(), String::new()));
    assert!(!registration.exists());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);
}

/// `ocd models` lists the configured provider first, then OpenCode Zen's free models (enabled with the public key,
/// like upstream).
fn assert_models(stdout: &str) {
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.first(), Some(&"mock/m1"), "{stdout}");
    assert!(lines[1..].iter().all(|l| l.starts_with("opencode/")), "{stdout}");
}

#[test]
fn models_with_standalone_server() {
    let env = common::Env::new();
    write_config(&env, 9);
    let out = env.run(&["models", "--standalone"]);
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    assert_models(&common::text(&out.stdout));
}

#[test]
fn run_streams_text_and_tools_from_a_mock_provider() {
    let env = common::Env::new();
    let (provider, _) = start_mock();
    write_config(&env, provider);

    // default format, stdout not a TTY: assistant text on stdout, the step header on stderr. Since 2.2.7 the run
    // renders live events until it settles (after `session.wait`, the projected messages and the job check), then
    // prints what they missed from the projected messages.
    let out = env.run(&["run", "--standalone", "say", "hi"]);
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    assert_eq!(common::text(&out.stdout), "Hello from mock.\n");
    assert_eq!(common::text(&out.stderr), "\x1b[0m\n> build · m1\n");

    // JSON format with a tool call: both steps live.
    let out = env.run(&["run", "--standalone", "--format", "json", "USE_TOOL", "now"]);
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    let lines: Vec<Value> = common::text(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(types, vec!["step_start", "tool_use", "step_finish", "step_start", "text", "step_finish"]);
    let tool = &lines[1]["part"];
    assert_eq!(tool["tool"], "read");
    assert_eq!(tool["state"]["status"], "completed");
    assert!(tool["state"]["output"].as_str().unwrap().contains("hello from file"));
    let text = &lines[4]["part"];
    assert_eq!(text["text"], "Hello from mock.");
    let message = text["messageID"].as_str().unwrap();
    assert!(text["id"].as_str().unwrap().starts_with("prt_"), "{text}");
    let keys: Vec<&String> = lines[4].as_object().unwrap().keys().collect();
    assert_eq!(keys, vec!["type", "timestamp", "sessionID", "part"]);
    let start = lines[3]["part"].as_object().unwrap();
    assert_eq!(start.keys().collect::<Vec<_>>(), ["id", "sessionID", "messageID", "type"]);
    assert_eq!((start["messageID"].as_str(), start["type"].as_str()), (Some(message), Some("step-start")));
    let finish = &lines[5]["part"];
    assert_eq!(finish["messageID"], message);
    assert_eq!(finish["reason"], "stop");
    assert_eq!(finish["cost"], 0);
    assert!(finish["tokens"]["output"].is_number(), "{finish}");

    // A non-retryable 400 at once: the step header, then the final error, rendered once after the run settled
    // (no `step_finish`: the failed step has no finish reason or usage).
    let out = env.run(&["run", "--standalone", "REFUSE", "now"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(common::text(&out.stdout), "");
    assert_eq!(common::text(&out.stderr), "\x1b[0m\n> build · m1\n\x1b[91m\x1b[1mError: \x1b[0mmock refuses\n");
    let out = env.run(&["run", "--standalone", "--format", "json", "REFUSE", "now"]);
    assert_eq!(out.status.code(), Some(1));
    let lines: Vec<Value> = common::text(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 2, "{}", common::text(&out.stdout));
    assert_eq!(lines[0]["type"], "step_start");
    assert_eq!(lines[1]["type"], "error");
    assert_eq!(lines[1]["error"]["message"], "mock refuses");
    assert_eq!(lines[1]["error"]["status"], 400);

    // missing message
    let out = env.run(&["run", "--standalone"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(common::text(&out.stderr), "\x1b[91m\x1b[1mError: \x1b[0mYou must provide a message\n");
    let out = env.run(&["run", "--standalone", "--format", "json"]);
    assert_eq!(out.status.code(), Some(1));
    let line: Value = serde_json::from_str(common::text(&out.stdout).trim()).unwrap();
    assert_eq!(line["error"], json!({"type": "unknown", "message": "You must provide a message"}));
    assert_eq!(line["sessionID"], "");

    // --server and --standalone together fail before running (top-level error)
    let out = env.run(&["run", "--standalone", "--server", "http://127.0.0.1:1", "x"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(common::text(&out.stderr).contains("--server and --standalone cannot be combined"));
}

/// 2.4.6 (#68676): the pane's OSC 7577 resume token is removed from the CLI's environment at startup, so no child sees
/// it: here a shell the standalone server runs for the model.
#[cfg(unix)]
#[test]
fn osc7577_token_reaches_no_child() {
    let env = common::Env::new();
    let (provider, _) = start_mock();
    write_config(&env, provider);
    let out = env.command(&["run", "--standalone", "--format", "json", "ENV_TOKEN", "now"]).env("OSC7577_TOKEN", "pane-secret").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    let stdout = common::text(&out.stdout);
    let tool = stdout.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|l| l["type"] == "tool_use").expect("tool_use");
    let output = tool["part"]["state"]["output"].as_str().unwrap();
    assert!(output.contains("token=unset"), "{output}");
    assert!(!stdout.contains("pane-secret"), "{stdout}");
}

/// 2.4.3 (#67047): `run` works in the process's directory, not `$PWD`, and resolves a relative `--file` there too: a
/// parent that starts it elsewhere without updating `PWD` gets the directory it chose.
#[test]
fn run_uses_the_process_directory_not_pwd() {
    let env = common::Env::new();
    let (provider, _) = start_mock();
    write_config(&env, provider);
    std::fs::write(env.path("work/note.txt"), "in the work directory\n").unwrap();
    std::fs::write(env.path("home/elsewhere.txt"), "only beside the stale PWD\n").unwrap();

    let out = env.command(&["run", "--standalone", "--file", "note.txt", "say", "hi"]).env("PWD", env.path("home")).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    assert_eq!(common::text(&out.stdout), "Hello from mock.\n");

    let out = env.command(&["run", "--standalone", "--file", "elsewhere.txt", "say", "hi"]).env("PWD", env.path("home")).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(common::text(&out.stderr).contains("File not found: elsewhere.txt"), "{}", common::text(&out.stderr));

    // The project config sits in the process's directory, so the mock model answered from there, not from `PWD`.
}

/// In a git repository the steps carry snapshots; the run prints them live like anywhere else.
#[test]
fn run_in_a_git_repository_prints_its_steps_with_snapshots() {
    let env = common::Env::new();
    let (provider, _) = start_mock();
    write_config(&env, provider);
    for args in [&["init", "-q"][..], &["add", "-A"], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]] {
        let status = std::process::Command::new("git").args(args).current_dir(env.path("work")).env("HOME", env.path("home")).status().unwrap();
        assert!(status.success());
    }

    let out = env.run(&["run", "--standalone", "say", "hi"]);
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    assert_eq!(common::text(&out.stdout), "Hello from mock.\n");
    assert_eq!(common::text(&out.stderr), "\x1b[0m\n> build · m1\n");
    let out = env.run(&["run", "--standalone", "--format", "json", "say", "hi"]);
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    let lines: Vec<Value> = common::text(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(types, vec!["step_start", "text", "step_finish"]);
    assert!(lines[0]["part"]["snapshot"].is_string());
    assert_eq!(lines[2]["part"]["snapshot"], lines[0]["part"]["snapshot"]);

    let out = env.run(&["run", "--standalone", "REFUSE", "now"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(common::text(&out.stderr), "\x1b[0m\n> build · m1\n\x1b[91m\x1b[1mError: \x1b[0mmock refuses\n");
    let out = env.run(&["run", "--standalone", "--format", "json", "REFUSE", "now"]);
    assert_eq!(out.status.code(), Some(1));
    let lines: Vec<Value> = common::text(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(types, vec!["step_start", "error"]);
}

/// Like upstream, a new session's title request goes out before its first step's (the title starts before the
/// step loads its model context), and `run` does not wait for it at exit: with a fast provider, a one-step `run`
/// still ends up titled.
#[test]
fn run_sends_the_title_request_before_the_first_step() {
    let env = common::Env::new();
    let (provider, requests) = start_mock();
    write_config(&env, provider);
    for _ in 0..3 {
        requests.lock().unwrap().clear();
        let out = env.run(&["run", "--standalone", "say", "hi"]);
        assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
        assert_eq!(*requests.lock().unwrap(), vec!["title", "step"]);
    }
    let out = env.run(&["session", "list", "--standalone"]);
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    assert_eq!(common::text(&out.stdout).matches("Mock title").count(), 3, "{}", common::text(&out.stdout));
}

/// noninteractive.test.ts (2.6.4, #71445, #71528): with `subagent_join` on, a persistent shell the prompt started
/// doesn't hold the run, which exits once the turn settles and cancels the shell quietly: no notice starts another
/// turn.
#[cfg(unix)]
#[test]
fn run_does_not_wait_on_a_persistent_shell() {
    use std::time::{Duration, Instant};
    let env = common::Env::new();
    let (provider, requests) = start_mock();
    write_config(&env, provider);
    let path = env.path("work/opencode.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["experimental"] = json!({"subagent_join": true});
    std::fs::write(&path, config.to_string()).unwrap();
    let started = Instant::now();
    let out = env.run(&["run", "--standalone", "PERSISTENT_SHELL"]);
    assert_eq!(out.status.code(), Some(0), "{}", common::text(&out.stderr));
    assert!(
        started.elapsed() < Duration::from_secs(45),
        "the run waited on the persistent shell:\n{}\n{}",
        common::text(&out.stdout),
        common::text(&out.stderr)
    );
    assert!(common::text(&out.stdout).contains("Server started."));
    assert!(!common::text(&out.stderr).contains("background job"), "{}", common::text(&out.stderr));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(requests.lock().unwrap().iter().filter(|kind| **kind == "step").count(), 2);
}

/// A stop signal while the model request is pending, or while the run waits for the background shell its prompt
/// started: the run cancels its Session (removing the shell), and exits 130 or 143 at once. Its event stream is
/// closed when the run is over, so the private server does not wait out its grace for open connections, and the
/// notice the removed shell queues is delivered before its execution is interrupted, so the cancel does not wait for
/// the shutdown deadline.
#[cfg(unix)]
#[test]
fn run_stopped_by_a_signal_cancels_and_exits_at_once() {
    use std::time::{Duration, Instant};
    let env = common::Env::new();
    let (provider, requests) = start_mock();
    write_config(&env, provider);
    let steps = || requests.lock().unwrap().iter().filter(|kind| **kind == "step").count();
    let cases: [(&[&str], i32, i32, usize); 3] = [
        (&["run", "--standalone", "HANG_NOW"], libc::SIGINT, 130, 1),
        (&["run", "--standalone", "--format", "json", "HANG_NOW"], libc::SIGTERM, 143, 1),
        (&["run", "--standalone", "BG_SHELL", "now"], libc::SIGTERM, 143, 2),
    ];
    for (args, signal, code, ready) in cases {
        requests.lock().unwrap().clear();
        // The private server's wait for open connections goes from 2 s to 8 s (under the 10 s shutdown deadline), so a
        // run that leaves its event stream open takes 8 s or more, well apart from a slow exit on a loaded machine.
        let child = env
            .command(args)
            .env("OCD_TEST_SHUTDOWN_GRACE_MS", "8000")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while steps() < ready {
            assert!(Instant::now() < deadline, "no model request for {args:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        // Let the run reach its wait (the pending request, or the background job).
        std::thread::sleep(Duration::from_secs(1));
        let sent = Instant::now();
        // SAFETY: signals the child this test spawned and still owns.
        unsafe { libc::kill(child.id() as i32, signal) };
        let out = child.wait_with_output().unwrap();
        let elapsed = sent.elapsed();
        let stderr = common::text(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {stderr}");
        assert!(!stderr.contains("shutdown did not finish"), "{stderr}");
        assert!(elapsed < Duration::from_secs(6), "{args:?} took {elapsed:?}");
        if ready == 2 {
            assert_eq!(common::text(&out.stdout), "Waiting for the command.\n");
            assert!(stderr.ends_with("\x1b[90mwaiting for 1 background job\x1b[0m\n"), "{stderr}");
        }
    }
}

/// A fake API server for `run --server`: `/api/info` answers with another version (so the client warns and goes on),
/// GETs answer an empty list and anything else 404. Records each request's path.
#[cfg(unix)]
fn start_fake_api() -> (u16, Arc<Mutex<Vec<String>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let app = Router::new().fallback(move |request: axum::extract::Request| async move {
        let path = request.uri().path().to_string();
        log.lock().unwrap().push(path.clone());
        let json = |v: Value| Response::builder().header("content-type", "application/json").body(Body::from(v.to_string())).unwrap();
        if path == "/api/info" {
            return json(json!({"version": "test", "pid": 0, "urls": [], "paths": {"tmp": "/tmp"}}));
        }
        if request.method() == axum::http::Method::GET {
            return json(json!({"data": []}));
        }
        Response::builder().status(404).body(Body::empty()).unwrap()
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    (port, requests)
}

// process.test.ts (2.4.5, #65910): a stop signal while `run` still waits on stdin ends it at once, without the
// shutdown deadline and without sending anything. Windows has no SIGTERM/SIGINT delivery or FIFOs.
#[cfg(unix)]
#[test]
fn run_cancels_an_open_stdin_read_on_sigterm_and_sigint() {
    use std::io::Read;
    use std::time::{Duration, Instant};
    let env = common::Env::new();
    let (port, requests) = start_fake_api();
    let url = format!("http://127.0.0.1:{port}");
    let fifo = env.path("work/stdin.fifo");
    let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    // Held open for writing (and never written to) so the run's read blocks rather than ending.
    let writer = std::fs::OpenOptions::new().read(true).write(true).open(&fifo).unwrap();
    let reader = std::fs::File::open(&fifo).unwrap();
    let mut pipe = env.command(&["run", "--server", &url]);
    pipe.stdin(std::process::Stdio::piped());
    let mut fed = env.command(&["run", "--server", &url, "hello"]);
    fed.stdin(reader);
    let cases = [(pipe, libc::SIGTERM, 143), (fed, libc::SIGINT, 130)];
    for (mut command, signal, code) in cases {
        let mut child = command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let _stdin = child.stdin.take();
        // The warning about the server's version comes before stdin is read.
        let mut stderr = child.stderr.take().unwrap();
        let mut seen = Vec::new();
        let mut chunk = [0u8; 1024];
        while !String::from_utf8_lossy(&seen).contains("Continuing anyway.") {
            let n = stderr.read(&mut chunk).unwrap();
            assert!(n > 0, "no warning: {}", String::from_utf8_lossy(&seen));
            seen.extend_from_slice(&chunk[..n]);
        }
        // Let the run reach its stdin wait.
        std::thread::sleep(Duration::from_millis(500));
        let sent = Instant::now();
        // SAFETY: signals the child this test spawned and still owns.
        unsafe { libc::kill(child.id() as i32, signal) };
        stderr.read_to_end(&mut seen).unwrap();
        let out = child.wait_with_output().unwrap();
        let elapsed = sent.elapsed();
        let text = String::from_utf8_lossy(&seen).to_string();
        assert_eq!(out.status.code(), Some(code), "{text}");
        assert!(!text.contains("shutdown did not finish"), "{text}");
        assert_eq!(common::text(&out.stdout), "");
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    }
    assert!(!requests.lock().unwrap().iter().any(|p| p == "/api/session"), "{:?}", requests.lock().unwrap());
    drop(writer);
}
