use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

struct McpServer {
    child: Child,
    // Holds the daemon sockets and caches, so tests never touch the real home directory.
    home: TempDir,
    stdin: ChildStdin,
    responses: Receiver<String>,
    reader: Option<JoinHandle<()>>,
}

impl McpServer {
    fn start() -> Self {
        let home = TempDir::new().expect("failed to create test home");
        let mut child = Command::new(env!("CARGO_BIN_EXE_lspyx"))
            .arg("mcp")
            .arg("serve")
            .env("HOME", home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to start lspyx mcp server");
        let stdin = child.stdin.take().expect("missing mcp stdin");
        let stdout = child.stdout.take().expect("missing mcp stdout");
        let (sender, responses) = mpsc::channel();

        let reader = thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            while let Some(Ok(line)) = lines.next() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });

        Self {
            child,
            home,
            stdin,
            responses,
            reader: Some(reader),
        }
    }

    fn initialize(&mut self) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "lspyx-test",
                    "version": "0.0.0",
                },
            },
        }));
        let response = self.read_response();
        assert!(response.get("result").is_some(), "{response}");

        self.send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {},
        }));
    }

    fn send(&mut self, message: Value) {
        serde_json::to_writer(&mut self.stdin, &message).expect("failed to write mcp message");
        self.stdin
            .write_all(b"\n")
            .expect("failed to terminate mcp message");
        self.stdin.flush().expect("failed to flush mcp message");
    }

    fn call_tool(&mut self, tool: &str, arguments: Value) -> Value {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        }));
        self.read_response()
    }

    fn stop_daemon(&self, workspace: &std::path::Path) {
        let _ = Command::new(env!("CARGO_BIN_EXE_lspyx"))
            .args(["daemon", "stop"])
            .current_dir(workspace)
            .env("HOME", self.home.path())
            .output();
    }

    fn read_response(&self) -> Value {
        let line = self
            .responses
            .recv_timeout(Duration::from_secs(30))
            .expect("mcp server did not respond");
        serde_json::from_str(&line).expect("mcp server returned invalid JSON")
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[test]
fn mcp_rejects_unknown_pre_init_request_and_stays_running() {
    let mut server = McpServer::start();
    server.send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": {},
    }));

    let response = server.read_response();
    assert_eq!(response["id"], 1);
    assert!(response["error"]["code"].is_i64(), "{response}");

    server.initialize();
}

#[test]
fn mcp_lists_tools_with_expected_schemas() {
    let mut server = McpServer::start();
    server.initialize();

    server.send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {},
    }));

    let response = server.read_response();
    let tools = response["result"]["tools"]
        .as_array()
        .expect("tools/list did not return tools");
    let mut tool_names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool missing name"))
        .collect();
    tool_names.sort_unstable();
    assert_eq!(tool_names, vec!["diagnostics", "explore", "rename"]);

    for (name, required_fields) in [
        ("explore", &["limit", "kind", "depth", "full"][..]),
        ("diagnostics", &["workspace", "path", "limit"][..]),
        (
            "rename",
            &["workspace", "file", "line", "column", "new_name"][..],
        ),
    ] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("missing {name} tool"));
        let properties = tool["inputSchema"]["properties"]
            .as_object()
            .expect("input schema missing properties");
        for field in required_fields {
            assert!(
                properties.contains_key(*field),
                "{name} input schema missing {field}"
            );
        }
    }
}

#[test]
fn mcp_routes_explore_invalid_params() {
    let mut server = McpServer::start();
    server.initialize();

    server.send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "explore",
            "arguments": {
                "workspace": "/tmp",
            },
        },
    }));

    let response = server.read_response();
    let error = response.get("error").expect("tools/call should fail");
    let message = error["message"]
        .as_str()
        .expect("tools/call error missing message");

    assert!(
        message.contains("query is required when file is omitted"),
        "unexpected tools/call error: {response}"
    );
    assert_ne!(message, "tools/call");
}

#[test]
fn mcp_diagnostics_report_findings_without_applying_configured_fixes() {
    let workspace = TempDir::new().expect("failed to create workspace");
    fs::write(
        workspace.path().join("pyproject.toml"),
        "[tool.ruff]\nfix = true\n",
    )
    .unwrap();
    let source = "import os\n\nx: int = 1  # ty: ignore[invalid-assignment]\n";
    fs::write(workspace.path().join("app.py"), source).unwrap();
    let mut server = McpServer::start();
    server.initialize();

    let response = server.call_tool(
        "diagnostics",
        json!({ "workspace": workspace.path(), "path": "app.py" }),
    );

    let diagnostics = response["result"]["structuredContent"]["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("diagnostics missing: {response}"));
    let codes: Vec<&str> = diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic["code"].as_str())
        .collect();
    assert!(codes.contains(&"F401"), "{response}");
    let ty_unused_ignore = diagnostics
        .iter()
        .find(|diagnostic| {
            diagnostic["source"] == "ty" && diagnostic["code"] == "unused-ignore-comment"
        })
        .unwrap_or_else(|| panic!("missing ty unused-ignore-comment diagnostic: {response}"));
    assert_eq!(ty_unused_ignore["severity"], "warning");
    assert!(ty_unused_ignore["fix"]["message"].is_string(), "{response}");
    assert_eq!(
        fs::read_to_string(workspace.path().join("app.py")).unwrap(),
        source
    );
}

#[test]
fn mcp_explore_shows_implementations_and_rename_rejects_builtins() {
    let workspace = TempDir::new().expect("failed to create workspace");
    fs::write(workspace.path().join("ty.toml"), "").unwrap();
    fs::write(
        workspace.path().join("app.py"),
        "class Base:\n    def run(self) -> int:\n        return 0\n\n\nclass Sub(Base):\n    def run(self) -> int:\n        return 1\n\n\ndef main(b: Base) -> int:\n    return b.run() + len('ok')\n",
    )
    .unwrap();
    let mut server = McpServer::start();
    server.initialize();

    let explore = server.call_tool(
        "explore",
        json!({ "workspace": workspace.path(), "file": "app.py", "line": 12, "column": 14 }),
    );
    let explore_text = explore["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing explore text: {explore}"));
    assert!(
        explore_text.contains("## Implementations"),
        "{explore_text}"
    );
    assert!(explore_text.contains("app.py:2:9"), "{explore_text}");
    assert!(explore_text.contains("app.py:7:9"), "{explore_text}");

    let rename_builtin = server.call_tool(
        "rename",
        json!({
            "workspace": workspace.path(),
            "file": "app.py",
            "line": 12,
            "column": 22,
            "new_name": "length"
        }),
    );
    assert_eq!(
        rename_builtin["result"]["isError"], true,
        "{rename_builtin}"
    );
    let rename_text = rename_builtin["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing rename error text: {rename_builtin}"));
    assert!(rename_text.contains("cannot be renamed"), "{rename_text}");

    server.stop_daemon(workspace.path());
}
