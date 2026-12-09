use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Semaphore};

use crate::auth::Ctx;
use crate::error::Result;
use crate::google::Endpoints;
use crate::tools;

const TOOLS_LIST_JSON: &str = include_str!("../golden/tools_list.json");
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";
const SERVER_NAME: &str = "Ultimate Google Docs & Sheets MCP Server";
const MAX_CONCURRENT_TOOL_CALLS: usize = 16;
const WRITER_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
const SIGNAL_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

fn tools_list_value() -> &'static Value {
    static TOOLS_LIST: OnceLock<Value> = OnceLock::new();
    TOOLS_LIST.get_or_init(|| {
        serde_json::from_str(TOOLS_LIST_JSON).unwrap_or_else(|err| {
            eprintln!("Invalid golden/tools_list.json: {err}");
            json!({ "tools": [] })
        })
    })
}

fn json_rpc_result(id: Value, result: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
    .to_string()
}

fn json_rpc_error(id: Value, code: i64, message: impl Into<String>) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
    .to_string()
}

async fn send_result(tx: &mpsc::Sender<String>, id: Value, result: Value) {
    let _ = tx.send(json_rpc_result(id, result)).await;
}

async fn send_error(tx: &mpsc::Sender<String>, id: Value, code: i64, msg: impl Into<String>) {
    let _ = tx.send(json_rpc_error(id, code, msg)).await;
}

async fn handle_line(line: &str, ctx: &Arc<Ctx>, tx: &mpsc::Sender<String>, sem: &Arc<Semaphore>) {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("Parse error: {err}");
            send_error(tx, Value::Null, -32700, msg).await;
            return;
        }
    };

    let Some(obj) = msg.as_object() else {
        send_error(tx, Value::Null, -32600, "Invalid Request").await;
        return;
    };

    let Some(id) = obj.get("id").cloned() else {
        // Notifications carry no `id` and require no response.
        return;
    };

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        send_error(tx, id, -32600, "Missing method").await;
        return;
    };

    let params = obj.get("params");

    match method {
        "initialize" => {
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str);
            let protocol_version = match requested {
                Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
                _ => LATEST_PROTOCOL_VERSION,
            };
            let result = json!({
                "protocolVersion": protocol_version,
                "capabilities": {
                    "tools": {
                        "listChanged": false,
                    },
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION"),
                },
            });
            send_result(tx, id, result).await;
        }
        "ping" => {
            send_result(tx, id, json!({})).await;
        }
        "tools/list" => {
            send_result(tx, id, tools_list_value().clone()).await;
        }
        "tools/call" => {
            let Some(name) = params.and_then(|p| p.get("name")).and_then(Value::as_str) else {
                send_error(tx, id, -32602, "Missing tool name").await;
                return;
            };
            if !tools::NAMES.contains(&name) {
                let msg = format!("Unknown tool: {name}");
                send_error(tx, id, -32602, msg).await;
                return;
            }
            let arguments = match params.and_then(|p| p.get("arguments")) {
                None | Some(Value::Null) => json!({}),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => {
                    send_error(tx, id, -32602, "Invalid arguments").await;
                    return;
                }
            };

            let ctx = Arc::clone(ctx);
            let tx = tx.clone();
            let sem = Arc::clone(sem);
            let tool_name = name.to_string();
            tokio::spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                let result = match tools::dispatch(&ctx, &tool_name, arguments).await {
                    Ok(text) => json!({
                        "content": [{ "type": "text", "text": text }],
                    }),
                    Err(err) => json!({
                        "content": [{ "type": "text", "text": err.to_string() }],
                        "isError": true,
                    }),
                };
                send_result(&tx, id, result).await;
            });
        }
        _ => {
            let msg = format!("Method not found: {method}");
            send_error(tx, id, -32601, msg).await;
        }
    }
}

#[cfg(unix)]
async fn run_loop(
    mut lines: tokio::io::Lines<BufReader<tokio::io::Stdin>>,
    ctx: Arc<Ctx>,
    tx: mpsc::Sender<String>,
    sem: Arc<Semaphore>,
) -> Result<bool> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sighup = signal(SignalKind::hangup())?;

    let initial_ppid = std::os::unix::process::parent_id();
    let mut watchdog = tokio::time::interval(Duration::from_secs(10));
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    watchdog.tick().await;

    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(raw)) => {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            handle_line(trimmed, &ctx, &tx, &sem).await;
                        }
                    }
                    Ok(None) => {
                        eprintln!("stdin closed; shutting down.");
                        return Ok(true);
                    }
                    Err(err) => {
                        eprintln!("stdin read error: {err}; shutting down.");
                        return Ok(true);
                    }
                }
            }
            _ = sigterm.recv() => {
                eprintln!("Received SIGTERM; shutting down.");
                return Ok(false);
            }
            _ = sigint.recv() => {
                eprintln!("Received SIGINT; shutting down.");
                return Ok(false);
            }
            _ = sighup.recv() => {
                eprintln!("Received SIGHUP; shutting down.");
                return Ok(false);
            }
            _ = watchdog.tick() => {
                let ppid = std::os::unix::process::parent_id();
                if ppid != initial_ppid && ppid == 1 {
                    eprintln!("Parent process (was PID {initial_ppid}) exited; shutting down.");
                    return Ok(false);
                }
            }
        }
    }
}

#[cfg(not(unix))]
async fn run_loop(
    mut lines: tokio::io::Lines<BufReader<tokio::io::Stdin>>,
    ctx: Arc<Ctx>,
    tx: mpsc::Sender<String>,
    sem: Arc<Semaphore>,
) -> Result<bool> {
    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(raw)) => {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            handle_line(trimmed, &ctx, &tx, &sem).await;
                        }
                    }
                    Ok(None) => {
                        eprintln!("stdin closed; shutting down.");
                        return Ok(true);
                    }
                    Err(err) => {
                        eprintln!("stdin read error: {err}; shutting down.");
                        return Ok(true);
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                eprintln!("Received Ctrl+C; shutting down.");
                return Ok(false);
            }
        }
    }
}

async fn write_stdout_line(stdout: &mut tokio::io::Stdout, line: &str) -> std::io::Result<()> {
    stdout.write_all(line.as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await
}

pub async fn run_stdio() -> Result<()> {
    let ctx = Arc::new(Ctx::new(Endpoints::from_env()));
    let (tx, mut rx) = mpsc::channel::<String>(64);
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS));
    let (drain_tx, mut drain_rx) = tokio::sync::oneshot::channel::<()>();

    let mut writer_handle = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        loop {
            tokio::select! {
                biased;
                _ = &mut drain_rx => {
                    while let Ok(line) = rx.try_recv() {
                        if write_stdout_line(&mut stdout, &line).await.is_err() {
                            break;
                        }
                    }
                    let _ = stdout.flush().await;
                    break;
                }
                maybe_line = rx.recv() => {
                    match maybe_line {
                        Some(line) => {
                            if write_stdout_line(&mut stdout, &line).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }
    });

    let stdin = BufReader::new(tokio::io::stdin());
    let lines = stdin.lines();

    let wait_for_flush = run_loop(lines, ctx, tx, sem).await?;
    if wait_for_flush {
        if tokio::time::timeout(WRITER_FLUSH_TIMEOUT, &mut writer_handle)
            .await
            .is_err()
        {
            writer_handle.abort();
            eprintln!("Timed out waiting for stdout flush; shutting down.");
        }
        drop(drain_tx);
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let _ = std::io::Write::flush(&mut std::io::stderr());
        Ok(())
    } else {
        let _ = drain_tx.send(());
        if tokio::time::timeout(SIGNAL_FLUSH_TIMEOUT, &mut writer_handle)
            .await
            .is_err()
        {
            writer_handle.abort();
        }
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let _ = std::io::Write::flush(&mut std::io::stderr());
        std::process::exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> Arc<Ctx> {
        Arc::new(Ctx::with_token(
            Endpoints::mock("http://127.0.0.1:1"),
            "test-token",
        ))
    }

    async fn call_line(ctx: &Arc<Ctx>, line: &str) -> Option<Value> {
        let (tx, mut rx) = mpsc::channel(8);
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS));
        handle_line(line, ctx, &tx, &sem).await;
        drop(tx);
        rx.recv()
            .await
            .map(|raw| serde_json::from_str(&raw).expect("valid json-rpc output"))
    }

    #[tokio::test]
    async fn initialize_negotiates_supported_versions_and_falls_back_to_latest() {
        let ctx = test_ctx();
        for ver in ["2024-11-05", "2025-03-26", "2025-06-18"] {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": ver }
            })
            .to_string();
            let resp = call_line(&ctx, &req).await.expect("response");
            assert_eq!(resp["result"]["protocolVersion"], ver);
            assert_eq!(
                resp["result"]["serverInfo"]["name"],
                "Ultimate Google Docs & Sheets MCP Server"
            );
            assert_eq!(
                resp["result"]["serverInfo"]["version"],
                env!("CARGO_PKG_VERSION")
            );
            assert_eq!(
                resp["result"]["capabilities"]["tools"]["listChanged"],
                false
            );
        }

        let fallback_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": { "protocolVersion": "1999-01-01" }
        })
        .to_string();
        let fallback = call_line(&ctx, &fallback_req).await.expect("response");
        assert_eq!(fallback["result"]["protocolVersion"], "2025-06-18");
    }

    #[tokio::test]
    async fn ping_tools_list_and_notifications() {
        let ctx = test_ctx();

        let ping = call_line(&ctx, r#"{"jsonrpc":"2.0","id":10,"method":"ping"}"#)
            .await
            .expect("ping response");
        assert_eq!(ping["result"], json!({}));

        let list = call_line(&ctx, r#"{"jsonrpc":"2.0","id":11,"method":"tools/list"}"#)
            .await
            .expect("tools/list response");
        let tools_arr = list["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools_arr.len(), tools::NAMES.len());

        let notif = call_line(
            &ctx,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .await;
        assert!(notif.is_none(), "notifications must not send a response");
    }

    #[tokio::test]
    async fn json_rpc_error_codes_match_spec() {
        let ctx = test_ctx();

        let parse_err = call_line(&ctx, "{not json")
            .await
            .expect("parse error response");
        assert_eq!(parse_err["id"], Value::Null);
        assert_eq!(parse_err["error"]["code"], -32700);

        let unknown_method = call_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":20,"method":"resources/list"}"#,
        )
        .await
        .expect("method not found");
        assert_eq!(unknown_method["id"], 20);
        assert_eq!(unknown_method["error"]["code"], -32601);

        let unknown_tool = call_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
        )
        .await
        .expect("unknown tool");
        assert_eq!(unknown_tool["id"], 21);
        assert_eq!(unknown_tool["error"]["code"], -32602);

        let bad_args = call_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"listMessages","arguments":[]}}"#,
        )
        .await
        .expect("invalid arguments");
        assert_eq!(bad_args["id"], 22);
        assert_eq!(bad_args["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn tools_call_returns_is_error_on_tool_failure() {
        let ctx = test_ctx();
        let resp = call_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":30,"method":"tools/call","params":{"name":"getMessage","arguments":{}}}"#,
        )
        .await
        .expect("tool call response");
        assert_eq!(resp["id"], 30);
        assert_eq!(resp["result"]["isError"], Value::Bool(true));
        assert!(resp["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
    }

    #[tokio::test]
    async fn handle_line_enforces_semaphore_without_blocking_ping() {
        let ctx = test_ctx();
        let (tx, mut rx) = mpsc::channel(8);
        let sem = Arc::new(Semaphore::new(1));
        let held_permit = Arc::clone(&sem).acquire_owned().await.unwrap();

        // Dispatch a tool call while the semaphore is exhausted; handle_line must return immediately.
        handle_line(
            r#"{"jsonrpc":"2.0","id":40,"method":"tools/call","params":{"name":"getMessage","arguments":{}}}"#,
            &ctx,
            &tx,
            &sem,
        )
        .await;
        // Ping must still be answered immediately while the tool task waits on the semaphore.
        handle_line(
            r#"{"jsonrpc":"2.0","id":41,"method":"ping"}"#,
            &ctx,
            &tx,
            &sem,
        )
        .await;

        let first: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        assert_eq!(first["id"], 41);
        assert_eq!(first["result"], json!({}));

        drop(held_permit);
        let second: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        assert_eq!(second["id"], 40);
        assert_eq!(second["result"]["isError"], Value::Bool(true));
    }

    #[test]
    fn tools_list_matches_all_131_registered_tools() {
        use std::collections::HashSet;

        let list = tools_list_value();
        let arr = list["tools"].as_array().expect("tools array");
        assert_eq!(arr.len(), 131);
        assert_eq!(arr.len(), tools::NAMES.len());

        let mut golden_names = HashSet::new();
        for tool in arr {
            let name = tool["name"].as_str().expect("tool name");
            assert!(tools::NAMES.contains(&name), "unexpected tool {name}");
            assert!(
                golden_names.insert(name),
                "duplicate tool {name} in golden/tools_list.json"
            );
            let desc = tool["description"].as_str().expect("tool description");
            assert!(
                !desc.is_empty(),
                "tool {name} must have a non-empty description"
            );
            assert!(
                tool["inputSchema"].is_object(),
                "tool {name} must have an inputSchema object"
            );
        }
        let expected_names: HashSet<&str> = tools::NAMES.iter().copied().collect();
        assert_eq!(golden_names, expected_names);
    }

    #[tokio::test]
    async fn tools_call_dispatches_ported_append_list_folder_and_search_docs() {
        let ctx = test_ctx();
        for name in ["appendMarkdown", "listFolderContents", "searchDocuments"] {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 50,
                "method": "tools/call",
                "params": { "name": name, "arguments": {} }
            })
            .to_string();
            let resp = call_line(&ctx, &req).await.expect("tool call response");
            assert_eq!(resp["id"], 50);
            assert!(
                resp.get("error").is_none(),
                "expected {name} to dispatch rather than return JSON-RPC error: {resp}"
            );
            assert_eq!(resp["result"]["isError"], Value::Bool(true));
        }
    }
}
