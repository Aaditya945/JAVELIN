use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn kill_if_running(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_if_running();
    }
}

fn send_msg(stdin: &mut impl Write, val: &Value) {
    let body = serde_json::to_string(val).unwrap();
    let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
    stdin.write_all(frame.as_bytes()).unwrap();
    stdin.flush().unwrap();
}

fn spawn_reader(stdout: impl Read + Send + 'static) -> mpsc::Receiver<Value> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                            content_len = rest.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
            if content_len == 0 {
                continue;
            }
            let mut buf = vec![0u8; content_len];
            if reader.read_exact(&mut buf).is_err() {
                return;
            }
            if let Ok(val) = serde_json::from_slice::<Value>(&buf) {
                if tx.send(val).is_err() {
                    return;
                }
            }
        }
    });
    rx
}

fn read_msg_timeout(rx: &mpsc::Receiver<Value>) -> Value {
    rx.recv_timeout(Duration::from_secs(10))
        .expect("timed out waiting for LSP message")
}

fn read_until_id(rx: &mpsc::Receiver<Value>, target_id: i64) -> Value {
    loop {
        let msg = read_msg_timeout(rx);
        if msg.get("id").and_then(|v| v.as_i64()) == Some(target_id) {
            return msg;
        }
    }
}

fn wait_for_diagnostics(rx: &mpsc::Receiver<Value>, uri: &str, expected_version: i64) -> Value {
    for _ in 0..32 {
        let msg = read_msg_timeout(rx);
        if msg.get("method").and_then(|m| m.as_str()) == Some("textDocument/publishDiagnostics") {
            let params = &msg["params"];
            if params["uri"].as_str() == Some(uri)
                && params["version"].as_i64() == Some(expected_version)
            {
                return msg;
            }
        }
    }
    panic!("did not receive publishDiagnostics for {uri} version {expected_version}");
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return status.success();
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn lsp_stdio_full_lifecycle_and_reopen_e2e() {
    let bin = env!("CARGO_BIN_EXE_kynora-java-lsp");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn kynora-java-lsp");

    let mut stdin = child.stdin.take().unwrap();
    let rx = spawn_reader(child.stdout.take().unwrap());
    let mut guard = ChildGuard(Some(child));

    // 1. Initialize
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "capabilities": {} }
        }),
    );
    let init_resp = read_until_id(&rx, 1);
    assert_eq!(
        init_resp["result"]["capabilities"]["documentSymbolProvider"].as_bool(),
        Some(true)
    );

    // 2. Initialized
    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    // 3. Open document with syntax error
    let uri = "file:///E2ETest.java";
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "java",
                    "version": 1,
                    "text": "public class E2ETest { int x = ; }"
                }
            }
        }),
    );

    // 4. Receive syntax error diagnostics for v1
    let diag1 = wait_for_diagnostics(&rx, uri, 1);
    assert!(!diag1["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .is_empty());

    // 5. Apply non-commutative incremental edits:
    // v2: fix `int x = ;` -> `int x = 1;`
    // v3: insert `int y = 2; ` at col 34 -> `public class E2ETest { int x = 1; int y = 2; }`
    // v4: insert `void run() {} ` at col 45
    let edits = [
        (2, 31, "1"),
        (3, 33, " int y = 2;"),
        (4, 44, " void run() {}"),
    ];
    for (ver, col, text) in edits {
        send_msg(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": uri, "version": ver },
                    "contentChanges": [{
                        "range": {
                            "start": { "line": 0, "character": col },
                            "end": { "line": 0, "character": col }
                        },
                        "text": text
                    }]
                }
            }),
        );
    }

    // 6. Immediately issue documentSymbol and completion (must observe v4 edits via FIFO barrier!)
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": uri } }
        }),
    );
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": uri },
                "position": { "line": 0, "character": 0 }
            }
        }),
    );

    let sym_resp = read_until_id(&rx, 2);
    let children = sym_resp["result"][0]["children"].as_array().unwrap();
    let sym_names: Vec<&str> = children
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(sym_names, vec!["x", "y", "run"]);

    let comp_resp = read_until_id(&rx, 3);
    let comp_labels: Vec<&str> = comp_resp["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(comp_labels.contains(&"run"));
    assert!(comp_labels.contains(&"E2ETest"));

    // 8. Close document
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": { "textDocument": { "uri": uri } }
        }),
    );

    // 9. Reopen same URI with completely new class
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "java",
                    "version": 1,
                    "text": "public class ReopenedDoc { int freshField = 7; }"
                }
            }
        }),
    );

    // 10. Verify new document instance is used
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": uri } }
        }),
    );
    let sym_reopen = read_until_id(&rx, 4);
    assert_eq!(sym_reopen["result"][0]["name"], "ReopenedDoc");
    assert_eq!(sym_reopen["result"][0]["children"][0]["name"], "freshField");

    // 11. Shutdown + 12. Exit
    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": null }),
    );
    let shutdown_resp = read_until_id(&rx, 5);
    assert_eq!(shutdown_resp["id"].as_i64(), Some(5));
    assert!(shutdown_resp["result"].is_null());
    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    drop(stdin);

    let mut child = guard.0.take().unwrap();
    assert!(wait_for_exit(&mut child, Duration::from_secs(5)));
}

#[test]
fn lsp_stdio_m2_full_lifecycle_rename_delete_and_folders_e2e() {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tower_lsp::lsp_types::Url;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let ws1 = std::env::temp_dir().join(format!("kynora_e2e_ws1_{nanos}"));
    let ws2 = std::env::temp_dir().join(format!("kynora_e2e_ws2_{nanos}"));
    fs::create_dir_all(&ws1).unwrap();
    fs::create_dir_all(&ws2).unwrap();

    let target_path = ws1.join("TargetSvc.java");
    fs::write(
        &target_path,
        "package demo;\n/** Target service doc. */\npublic class TargetSvc {}\n",
    )
    .unwrap();
    let caller_path = ws1.join("CallerSvc.java");
    let caller_src = "package demo;\npublic class CallerSvc { private TargetSvc svc; }\n";
    fs::write(&caller_path, caller_src).unwrap();

    let extra_path = ws2.join("ExtraModule.java");
    fs::write(&extra_path, "package extra;\npublic class ExtraModule {}\n").unwrap();

    let ws1_uri = Url::from_directory_path(&ws1).unwrap().to_string();
    let ws2_uri = Url::from_directory_path(&ws2).unwrap().to_string();
    let target_uri =
        kynora_java_engine::vfs::normalize_uri(&Url::from_file_path(&target_path).unwrap())
            .to_string();
    let caller_uri = Url::from_file_path(&caller_path).unwrap().to_string();

    let bin = env!("CARGO_BIN_EXE_kynora-java-lsp");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn kynora-java-lsp");

    let mut stdin = child.stdin.take().unwrap();
    let rx = spawn_reader(child.stdout.take().unwrap());
    let mut guard = ChildGuard(Some(child));

    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "workspaceFolders": [{ "uri": ws1_uri, "name": "ws1" }],
                "capabilities": {}
            }
        }),
    );
    let _ = read_until_id(&rx, 1);
    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    // 1. Unopened file request (CallerSvc.java is NOT opened yet) -> definition + hover work
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/definition",
            "params": {
                "textDocument": { "uri": caller_uri },
                "position": { "line": 1, "character": 35 }
            }
        }),
    );
    let def_unopened = read_until_id(&rx, 2);
    assert_eq!(
        def_unopened["result"]["uri"].as_str(),
        Some(target_uri.as_str())
    );

    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": caller_uri },
                "position": { "line": 1, "character": 35 }
            }
        }),
    );
    let hover_unopened = read_until_id(&rx, 3);
    assert!(hover_unopened["result"]["contents"]["value"]
        .as_str()
        .unwrap()
        .contains("Target service doc."));

    // 2. Open CallerSvc.java, then rename it via workspace/didRenameFiles
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": caller_uri, "languageId": "java", "version": 1, "text": caller_src }
            }
        }),
    );
    let renamed_path = ws1.join("RenamedCallerSvc.java");
    let renamed_uri = Url::from_file_path(&renamed_path).unwrap().to_string();
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "workspace/didRenameFiles",
            "params": { "files": [{ "oldUri": caller_uri, "newUri": renamed_uri }] }
        }),
    );
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": renamed_uri } }
        }),
    );
    let sym_renamed = read_until_id(&rx, 4);
    assert_eq!(sym_renamed["result"][1]["name"], "CallerSvc");

    // 3. Add ws2 via workspace/didChangeWorkspaceFolders -> ExtraModule appears in workspace/symbol
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "workspace/didChangeWorkspaceFolders",
            "params": { "event": { "added": [{ "uri": ws2_uri, "name": "ws2" }], "removed": [] } }
        }),
    );
    // Wait briefly by issuing a workspace/symbol query after indexing
    let mut found_extra = false;
    for req_id in 5..15 {
        send_msg(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "workspace/symbol",
                "params": { "query": "ExtraModule" }
            }),
        );
        let resp = read_until_id(&rx, req_id);
        if !resp["result"].as_array().unwrap().is_empty() {
            found_extra = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(found_extra, "ExtraModule not indexed after adding ws2");

    // 4. Remove ws2 + delete unopened TargetSvc.java via didChangeWatchedFiles
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "workspace/didChangeWorkspaceFolders",
            "params": { "event": { "added": [], "removed": [{ "uri": ws2_uri, "name": "ws2" }] } }
        }),
    );
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "workspace/didChangeWatchedFiles",
            "params": { "changes": [{ "uri": target_uri, "type": 3 }] }
        }),
    );
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "workspace/symbol",
            "params": { "query": "TargetSvc" }
        }),
    );
    let deleted_ws = read_until_id(&rx, 20);
    assert!(deleted_ws["result"].as_array().unwrap().is_empty());

    // 5. Shutdown + exit
    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 21, "method": "shutdown", "params": null }),
    );
    let _ = read_until_id(&rx, 21);
    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    drop(stdin);

    let mut child = guard.0.take().unwrap();
    assert!(wait_for_exit(&mut child, Duration::from_secs(5)));
    let _ = fs::remove_dir_all(&ws1);
    let _ = fs::remove_dir_all(&ws2);
}

#[test]
fn lsp_stdio_m3_1_dot_completion_and_jdk_hover_e2e() {
    let bin = env!("CARGO_BIN_EXE_kynora-java-lsp");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn kynora-java-lsp");

    let mut stdin = child.stdin.take().unwrap();
    let rx = spawn_reader(child.stdout.take().unwrap());
    let mut guard = ChildGuard(Some(child));

    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }),
    );
    let _ = read_until_id(&rx, 1);
    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    let uri = "file:///M3DotTest.java";
    let code = "public class M3DotTest {\n    public void run() {\n        String name = \"Jai\";\n        name.\n    }\n}\n";
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": uri, "languageId": "java", "version": 1, "text": code }
            }
        }),
    );

    // 1. Dot completion on `name.` (line 3, col 13) -> String methods
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": uri },
                "position": { "line": 3, "character": 13 }
            }
        }),
    );
    let comp_resp = read_until_id(&rx, 2);
    let labels: Vec<&str> = comp_resp["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(labels.contains(&"substring"));
    assert!(labels.contains(&"length"));

    // 2. Hover on `String` (line 2, col 10) -> JDK fallback hover metadata
    send_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": uri },
                "position": { "line": 2, "character": 10 }
            }
        }),
    );
    let hover_resp = read_until_id(&rx, 3);
    let hover_val = hover_resp["result"]["contents"]["value"].as_str().unwrap();
    assert!(hover_val.contains("java.lang.String"));

    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 4, "method": "shutdown", "params": null }),
    );
    let _ = read_until_id(&rx, 4);
    send_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    drop(stdin);

    let mut child = guard.0.take().unwrap();
    assert!(wait_for_exit(&mut child, Duration::from_secs(5)));
}
