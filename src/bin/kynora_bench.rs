use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tower_lsp::lsp_types::{Position, Range, TextDocumentContentChangeEvent, Url};

use kynora_java_engine::diagnostics::collect_syntax_diagnostics;
use kynora_java_engine::documents::DocumentManager;
use kynora_java_engine::line_index::LineIndex;
use kynora_java_engine::parser::parse_java;
use kynora_java_engine::symbols::extract_document_symbols;

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn generate_sample_java(methods: usize) -> String {
    let mut s = String::from("package com.kynora.bench;\n\npublic class LargeService {\n    private int count, total, limit;\n\n");
    for i in 0..methods {
        s.push_str(&format!(
            "    public int compute{i}(int x) {{\n        int y = x + {i};\n        return y * 2;\n    }}\n\n"
        ));
    }
    s.push_str("}\n");
    s
}

fn send_lsp_message(stdin: &mut impl Write, val: &Value) {
    let payload = serde_json::to_string(val).unwrap();
    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    stdin.write_all(header.as_bytes()).unwrap();
    stdin.write_all(payload.as_bytes()).unwrap();
    stdin.flush().unwrap();
}

fn read_lsp_frame(reader: &mut BufReader<impl Read>) -> Option<Value> {
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_len = rest.trim().parse().ok()?;
        }
    }
    if content_len == 0 {
        return None;
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn recv_id_timeout(rx: &mpsc::Receiver<Value>, target_id: i64, timeout: Duration) -> Option<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let msg = rx.recv_timeout(remaining).ok()?;
        if msg.get("id").and_then(|v| v.as_i64()) == Some(target_id) {
            return Some(msg);
        }
    }
}

fn wait_for_exit_timeout(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return status.success();
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn measure_lsp_startup_and_ram() -> Option<(Duration, Duration, Option<f64>)> {
    let exe = std::env::current_exe()
        .ok()?
        .with_file_name(if cfg!(windows) {
            "kynora-java-lsp.exe"
        } else {
            "kynora-java-lsp"
        });
    if !exe.exists() {
        return None;
    }

    let t_spawn = Instant::now();
    let mut child = Command::new(&exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let cold_spawn = t_spawn.elapsed();

    let pid = child.id();
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let mut guard = ChildGuard(Some(child));

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        while let Some(msg) = read_lsp_frame(&mut reader) {
            if tx.send(msg).is_err() {
                break;
            }
        }
    });

    let t_init = Instant::now();
    send_lsp_message(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }),
    );
    let init_resp = recv_id_timeout(&rx, 1, Duration::from_secs(5))?;
    assert!(init_resp["result"]["capabilities"].is_object());
    let init_time = t_init.elapsed();

    send_lsp_message(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    // Wait for an actual post-initialization request/response round-trip before sampling RAM.
    send_lsp_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": "file:///NonExistentBench.java" } }
        }),
    );
    let _ = recv_id_timeout(&rx, 2, Duration::from_secs(5))?;

    let ram_mb = query_process_ram_mb(pid);

    send_lsp_message(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null }),
    );
    let shutdown_resp = recv_id_timeout(&rx, 3, Duration::from_secs(5))?;
    assert_eq!(shutdown_resp["id"].as_i64(), Some(3));

    send_lsp_message(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    drop(stdin);

    if let Some(mut c) = guard.0.take() {
        if !wait_for_exit_timeout(&mut c, Duration::from_secs(5)) {
            let _ = c.kill();
            let _ = c.wait();
            panic!("kynora-java-lsp did not exit cleanly within 5s timeout");
        }
    }
    Some((cold_spawn, init_time, ram_mb))
}

#[cfg(windows)]
fn query_process_ram_mb(pid: u32) -> Option<f64> {
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!("[math]::Round((Get-Process -Id {pid}).WorkingSet64 / 1MB, 2)"),
        ])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .ok()
}

#[cfg(not(windows))]
fn query_process_ram_mb(pid: u32) -> Option<f64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some((kb / 1024.0 * 100.0).round() / 100.0);
        }
    }
    None
}

fn main() {
    let sample = generate_sample_java(250);
    let uri = Url::parse("file:///LargeService.java").unwrap();

    let t_cold = Instant::now();
    let tree = parse_java(&sample, None).expect("parse failed");
    let line_index = LineIndex::new(&sample);
    let cold_elapsed = t_cold.elapsed();

    let t_syms = Instant::now();
    let syms = extract_document_symbols(&tree, &sample, &line_index);
    let syms_elapsed = t_syms.elapsed();

    let mgr = DocumentManager::new();
    mgr.open(uri.clone(), 1, sample.clone());

    let t_inc = Instant::now();
    for step in 2..=51 {
        let _ = mgr.change(
            &uri,
            step,
            vec![TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(5, 16), Position::new(5, 17))),
                range_length: None,
                text: format!("{}", step % 10),
            }],
        );
    }
    let inc_avg = t_inc.elapsed() / 50;

    let snap = mgr.get_snapshot(&uri).unwrap();
    let diags =
        collect_syntax_diagnostics(snap.tree.as_ref().unwrap(), &snap.text, &snap.line_index);

    println!("=== Kynora Java Engine M1.3.1 Benchmark ===");
    if let Some((spawn_t, init_t, ram)) = measure_lsp_startup_and_ram() {
        println!("Process cold spawn   : {:?}", spawn_t);
        println!("LSP initialize time  : {:?}", init_t);
        if let Some(mb) = ram {
            println!("Post-init Idle RAM   : {:.2} MB", mb);
        }
    }
    println!(
        "Sample size          : {} bytes (~{} lines)",
        sample.len(),
        sample.lines().count()
    );
    println!("Cold parse + idx     : {:?}", cold_elapsed);
    println!(
        "Symbol extraction    : {:?} ({} top-level items)",
        syms_elapsed,
        syms.len()
    );
    println!("Avg incremental      : {:?} (50 edits)", inc_avg);
    println!("Diagnostics count    : {}", diags.len());
}
