use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[derive(Clone)]
struct MockMcpState {
    expected_token: String,
    saw_initialized_notif: Arc<AtomicBool>,
}

async fn mock_mcp_handler(
    State(st): State<MockMcpState>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let expected_hdr = format!("Bearer {}", st.expected_token);
    if auth != expected_hdr {
        return (StatusCode::UNAUTHORIZED, "bad token").into_response();
    }

    let id = req.get("id").cloned().filter(|v| !v.is_null());
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");

    if id.is_none() || method.starts_with("notifications/") {
        if method == "notifications/initialized" {
            st.saw_initialized_notif.store(true, Ordering::SeqCst);
        }
        return StatusCode::NO_CONTENT.into_response();
    }

    let resp = match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mock-args0-mcp", "version": "0.1.0" }
            }
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    { "name": "kernel_status", "description": "Kernel status" },
                    { "name": "ledger_search", "description": "Ledger search" }
                ]
            }
        }),
        "tools/call" => {
            let tool = req["params"]["name"].as_str().unwrap_or("");
            if id.as_ref().and_then(Value::as_i64) == Some(10) {
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": format!("called:{tool}") }],
                    "isError": false
                }
            })
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "Method not found" }
        }),
    };

    (StatusCode::OK, Json(resp)).into_response()
}

#[tokio::test]
async fn mcp_bridge_stdio_binary_relays_initialize_notifications_and_concurrent_calls() {
    let token = "stdio-test-secret-token";
    let saw_init = Arc::new(AtomicBool::new(false));
    let mock_state = MockMcpState {
        expected_token: token.to_string(),
        saw_initialized_notif: Arc::clone(&saw_init),
    };

    let app = Router::new()
        .route("/mcp", post(mock_mcp_handler))
        .with_state(mock_state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let bin = env!("CARGO_BIN_EXE_args0");
    let mut child = Command::new(bin)
        .args(["mcp-bridge", "--endpoint", &format!("http://{addr}/mcp")])
        .env("ARGS0_MCP_TOKEN", token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn args0 mcp-bridge");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut out_lines = BufReader::new(stdout).lines();

    // 1. Send initialize request (id: 1)
    let init_line = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#;
    stdin.write_all(init_line.as_bytes()).await.unwrap();
    stdin.write_all(b"\n").await.unwrap();
    stdin.flush().await.unwrap();

    let first_line = tokio::time::timeout(Duration::from_secs(5), out_lines.next_line())
        .await
        .expect("timeout waiting for initialize reply")
        .unwrap()
        .expect("eof on initialize");
    let first_json: Value = serde_json::from_str(&first_line).unwrap();
    assert_eq!(first_json["id"], 1);
    assert_eq!(first_json["result"]["serverInfo"]["name"], "mock-args0-mcp");

    // 2. Send notifications/initialized (no id) -> 204 No Content -> ZERO stdout lines
    stdin
        .write_all(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await
        .unwrap();
    stdin.write_all(b"\n").await.unwrap();
    stdin.flush().await.unwrap();

    // Wait deterministically for the HTTP POST to reach the mock server
    for _ in 0..50 {
        if saw_init.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(saw_init.load(Ordering::SeqCst), "notification never reached HTTP endpoint");

    // 3. Send tools/list (id: 2) and verify the very next stdout line is id: 2 (no notification output leaked)
    stdin
        .write_all(br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
        .await
        .unwrap();
    stdin.write_all(b"\n").await.unwrap();
    stdin.flush().await.unwrap();

    let tools_line = tokio::time::timeout(Duration::from_secs(5), out_lines.next_line())
        .await
        .expect("timeout waiting for tools/list reply")
        .unwrap()
        .expect("eof on tools/list");
    let tools_json: Value = serde_json::from_str(&tools_line).unwrap();
    assert_eq!(tools_json["id"], 2);
    assert_eq!(tools_json["result"]["tools"][0]["name"], "kernel_status");

    // 4. Send two concurrent tools/call lines (id: 10 slow 120ms, id: 11 fast)
    stdin
        .write_all(
            br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"slow_tool","arguments":{}}}"#,
        )
        .await
        .unwrap();
    stdin.write_all(b"\n").await.unwrap();
    stdin
        .write_all(
            br#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"fast_tool","arguments":{}}}"#,
        )
        .await
        .unwrap();
    stdin.write_all(b"\n").await.unwrap();
    stdin.flush().await.unwrap();

    let reply_a = tokio::time::timeout(Duration::from_secs(5), out_lines.next_line())
        .await
        .expect("timeout waiting for first concurrent reply")
        .unwrap()
        .unwrap();
    let reply_b = tokio::time::timeout(Duration::from_secs(5), out_lines.next_line())
        .await
        .expect("timeout waiting for second concurrent reply")
        .unwrap()
        .unwrap();

    let json_a: Value = serde_json::from_str(&reply_a).unwrap();
    let json_b: Value = serde_json::from_str(&reply_b).unwrap();
    // Fast id 11 should arrive ahead of delayed id 10 without corrupting JSON lines
    assert_eq!(json_a["id"], 11);
    assert_eq!(json_a["result"]["content"][0]["text"], "called:fast_tool");
    assert_eq!(json_b["id"], 10);
    assert_eq!(json_b["result"]["content"][0]["text"], "called:slow_tool");

    // 5. Drop stdin -> child exits cleanly with status 0
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("timeout waiting for mcp-bridge exit")
        .unwrap();
    assert!(status.success(), "mcp-bridge exited with {status}");

    srv_task.abort();
}
