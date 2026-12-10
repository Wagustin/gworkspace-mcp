use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

#[test]
fn stdio_smoke_test() {
    let tmp_home = TempDir::new().expect("create temp HOME");

    let mut child = Command::new(env!("CARGO_BIN_EXE_gworkspace-mcp"))
        .env("HOME", tmp_home.path())
        .env("USERPROFILE", tmp_home.path())
        .env("APPDATA", tmp_home.path())
        .env_remove("GOOGLE_CLIENT_ID")
        .env_remove("GOOGLE_CLIENT_SECRET")
        .env_remove("GOOGLE_MCP_PROFILE")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("GOOGLE_APPLICATION_CREDENTIALS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server binary");

    {
        let stdin = child.stdin.as_mut().expect("open child stdin");
        let requests = [
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "smoke-test", "version": "0.1.0" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "ping"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/list"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "listMessages",
                    "arguments": {}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "nonExistentTool",
                    "arguments": {}
                }
            }),
        ];
        for req in requests {
            writeln!(stdin, "{req}").expect("write request");
        }
        stdin.flush().expect("flush stdin");
    }

    let output = child.wait_with_output().expect("wait for server exit");
    assert!(
        output.status.success(),
        "server exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("valid utf8 stdout");
    let responses: Vec<Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("valid JSON-RPC response"))
        .collect();

    assert_eq!(responses.len(), 5, "unexpected responses: {responses:?}");

    let by_id = |id: i64| -> &Value {
        responses
            .iter()
            .find(|v| v.get("id").and_then(Value::as_i64) == Some(id))
            .expect("response for id")
    };

    let init = by_id(1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    let server_name = init["result"]["serverInfo"]["name"].as_str();
    assert_eq!(
        server_name,
        Some("Ultimate Google Docs & Sheets MCP Server")
    );
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );

    let ping = by_id(2);
    assert_eq!(ping["result"], json!({}));

    let tools_list = by_id(3);
    let tools = tools_list["result"]["tools"].as_array().expect("tools");
    if !tools.is_empty() {
        let returned_names: HashSet<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().expect("tool name"))
            .collect();
        use gworkspace_mcp::tools::NAMES;
        let expected_names: HashSet<&str> = NAMES.iter().copied().collect();
        assert_eq!(returned_names, expected_names);
    }

    let stub_call = by_id(4);
    assert_eq!(stub_call["result"]["isError"], Value::Bool(true));
    let has_text = stub_call["result"]["content"][0]["text"]
        .as_str()
        .is_some_and(|s| !s.is_empty());
    assert!(has_text, "expected non-empty error text: {stub_call:?}");

    let unknown_call = by_id(5);
    assert_eq!(unknown_call["error"]["code"], -32602);
}

#[cfg(unix)]
#[test]
fn sigterm_exits_promptly_even_with_open_stdin() {
    let tmp_home = TempDir::new().expect("create temp HOME");
    let mut child = Command::new(env!("CARGO_BIN_EXE_gworkspace-mcp"))
        .env("HOME", tmp_home.path())
        .env_remove("GOOGLE_CLIENT_ID")
        .env_remove("GOOGLE_CLIENT_SECRET")
        .env_remove("GOOGLE_MCP_PROFILE")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("GOOGLE_APPLICATION_CREDENTIALS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server binary");

    let mut stdin = child.stdin.take().expect("open child stdin");
    let stdout = child.stdout.take().expect("open child stdout");
    let mut reader = BufReader::new(stdout);

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "capabilities": {} }
        })
    )
    .expect("write initialize");
    stdin.flush().expect("flush initialize");

    let mut init_line = String::new();
    reader
        .read_line(&mut init_line)
        .expect("read initialize response");
    let init_resp: Value = serde_json::from_str(&init_line).expect("valid initialize json");
    assert_eq!(init_resp["id"], 1);

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "ping"
        })
    )
    .expect("write ping");
    stdin.flush().expect("flush ping");

    let mut ping_line = String::new();
    reader
        .read_line(&mut ping_line)
        .expect("read ping response");
    let ping_resp: Value = serde_json::from_str(&ping_line).expect("valid ping json");
    assert_eq!(ping_resp["id"], 2);
    assert_eq!(ping_resp["result"], json!({}));

    let pid = child.id().to_string();
    let kill_status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("run kill -TERM");
    assert!(kill_status.success(), "kill -TERM failed: {kill_status}");

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "server did not exit promptly after SIGTERM while stdin remained open"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "expected clean exit, got {status}");
    drop(stdin);
}

#[test]
fn workflow_script_and_docs_regression_checks() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    let release_yml = std::fs::read_to_string(root.join(".github/workflows/release.yml"))
        .expect("read release.yml");
    assert!(
        release_yml.contains("!cancelled() && needs.create-release.result == 'success'"),
        "finalize must check !cancelled() instead of always()"
    );
    assert!(
        release_yml.contains("BUILD_RESULT: ${{ needs.build.result }}")
            && release_yml.contains("MACOS_RESULT: ${{ needs.build-macos.result }}"),
        "publish step must inspect build and build-macos job results"
    );

    let golden_yml = std::fs::read_to_string(root.join(".github/workflows/golden.yml"))
        .expect("read golden.yml");
    assert!(golden_yml.contains("tools: $res.tools"));
    assert!(golden_yml.contains("test \"$COUNT\" -eq 131"));
    assert!(!golden_yml.contains("test \"$COUNT\" -eq 24"));

    let clients_md =
        std::fs::read_to_string(root.join("docs/CLIENTS.md")).expect("read docs/CLIENTS.md");
    assert!(!clients_md.contains(r"C:\\Users\\<user>\\bin\\gworkspace-mcp.exe"));
    assert!(!clients_md.contains("/usr/local/bin/gworkspace-mcp"));
    assert!(clients_md.contains(r"AppData\\Local\\Programs\\gworkspace-mcp\\gworkspace-mcp.exe"));
    assert!(clients_md
        .contains(r"-- C:\Users\<user>\AppData\Local\Programs\gworkspace-mcp\gworkspace-mcp.exe"));

    let install_md = std::fs::read_to_string(root.join("docs/INSTALL.md"))
        .expect("read docs/INSTALL.md")
        .replace("\r\n", "\n");
    assert!(
        install_md.contains("powershell -ExecutionPolicy Bypass -File .\\install.ps1 -AddToPath")
    );
    assert!(install_md.contains(
        "mkdir -p ~/.local/bin\ninstall -m 755 gworkspace-mcp ~/.local/bin/gworkspace-mcp"
    ));

    let install_ps1 =
        std::fs::read_to_string(root.join("scripts/install.ps1")).expect("read install.ps1");
    assert!(install_ps1.contains("cargo install --git https://github.com/$Repo"));
    assert!(install_ps1.contains("https://github.com/$Repo/blob/main/docs/SETUP-GOOGLE.md"));
    assert!(!install_ps1.contains("see docs/SETUP-GOOGLE.md"));

    let readme = std::fs::read_to_string(root.join("README.md")).expect("read README.md");
    assert!(!readme.contains("byte for byte"));
    assert!(readme.contains("insertDateChip"));
}
