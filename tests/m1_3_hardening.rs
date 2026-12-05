use std::sync::{Arc, Barrier};
use std::thread;

use tower_lsp::lsp_types::{Position, Range, TextDocumentContentChangeEvent, Url};
use tree_sitter::Point;

use kynora_java_engine::coordinator::DocumentCoordinator;
use kynora_java_engine::diagnostics::collect_syntax_diagnostics;
use kynora_java_engine::documents::{DocumentManager, EditError};
use kynora_java_engine::line_index::LineIndex;
use kynora_java_engine::parser::parse_java;
use kynora_java_engine::symbols::extract_document_symbols;

#[test]
fn unicode_and_emoji_positions_align_utf16() {
    let src = "class Demo { String s = \"🚀नमस्ते\"; int x = ; }";
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let diags = collect_syntax_diagnostics(&tree, src, &idx);
    assert!(!diags.is_empty(), "expected syntax error diagnostic");

    let err_pos = diags[0].range.start;
    let prefix_utf16: usize = src[..src.find("= ;").unwrap() + 2].encode_utf16().count();
    assert!(
        err_pos.character as usize >= prefix_utf16 - 2,
        "UTF-16 character offset should account for emoji surrogate pair"
    );
}

#[test]
fn point_to_lsp_position_clamps_out_of_bounds_row() {
    let src = "class A {\n    int x = 1;\n}";
    let idx = LineIndex::new(src);
    let pos = idx.point_to_lsp_position(
        src,
        Point {
            row: 999,
            column: 50,
        },
    );
    assert_eq!(pos.line, 2);
    assert_eq!(pos.character, 1);
}

#[test]
fn seeded_line_index_and_document_state_fuzz() {
    // Fixed deterministic seed for reproducible verification.
    const SEED: u64 = 0x5EED_CAFE_1337_0001;
    let mut state = SEED;
    let mut next_u64 = || -> u64 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    let mgr = DocumentManager::new();
    let uri = Url::parse("file:///SeededFuzz.java").unwrap();
    let initial = "class Fuzz {\r\n    String s = \"🚀नमस्ते\";\r\n    int v = 0;\r\n}\r\n";
    let mut version = 1i32;
    mgr.open(uri.clone(), version, initial.to_string());

    let snippets = [
        "    int x = 1;\n",
        "    int y = 2;\r\n",
        "    String u = \"नमस्ते🚀\";\n",
        "// comment\n",
        "",
    ];

    for step in 0..80 {
        let snap_before = mgr.get_snapshot(&uri).unwrap();
        let text_before = snap_before.text.to_string();
        let line_count = snap_before.line_index.line_count();

        if step % 10 == 0 {
            // Invalid / reversed range must be atomically rejected without advancing version.
            let bad_res = mgr.change(
                &uri,
                version + 1,
                vec![TextDocumentContentChangeEvent {
                    range: Some(Range::new(Position::new(2, 5), Position::new(1, 0))),
                    range_length: None,
                    text: "invalid".to_string(),
                }],
            );
            assert!(matches!(bad_res, Err(EditError::InvalidRange(_))));
            let after_bad = mgr.get_snapshot(&uri).unwrap();
            assert_eq!(after_bad.version, version);
            assert_eq!(after_bad.text.as_ref(), text_before);
            continue;
        }

        let target_line = (next_u64() as usize) % line_count;
        let line_raw = text_before.split('\n').nth(target_line).unwrap_or("");
        let line_clean = line_raw.strip_suffix('\r').unwrap_or(line_raw);
        let _max_utf16 = line_clean.encode_utf16().count() as u32;

        // Pick valid UTF-16 boundary positions (including start=0 and end=max_utf16)
        let mut boundaries: Vec<u32> = vec![0];
        let mut acc = 0u32;
        for ch in line_clean.chars() {
            acc += ch.len_utf16() as u32;
            boundaries.push(acc);
        }
        let idx_a = (next_u64() as usize) % boundaries.len();
        let idx_b = (next_u64() as usize) % boundaries.len();
        let (c_start, c_end) = if idx_a <= idx_b {
            (boundaries[idx_a], boundaries[idx_b])
        } else {
            (boundaries[idx_b], boundaries[idx_a])
        };

        let replacement = snippets[(next_u64() as usize) % snippets.len()].to_string();
        version += 1;
        let updated = mgr
            .change(
                &uri,
                version,
                vec![TextDocumentContentChangeEvent {
                    range: Some(Range::new(
                        Position::new(target_line as u32, c_start),
                        Position::new(target_line as u32, c_end),
                    )),
                    range_length: None,
                    text: replacement,
                }],
            )
            .expect("valid seeded edit must succeed");

        assert_eq!(updated.version, version);
        assert_eq!(*updated.line_index, LineIndex::new(&updated.text));
        let full = parse_java(&updated.text, None).unwrap();
        assert_eq!(
            updated.tree.as_ref().unwrap().root_node().to_sexp(),
            full.root_node().to_sexp()
        );
    }
}

#[test]
fn empty_file_and_final_newline_line_index_cases() {
    for sample in ["", "\n", "\r\n", "class A {}\n", "class A {}\r\n"] {
        let idx = LineIndex::new(sample);
        let tree = parse_java(sample, None).unwrap();
        let _ = collect_syntax_diagnostics(&tree, sample, &idx);
        let _ = extract_document_symbols(&tree, sample, &idx);
    }
}

#[test]
fn invalid_edit_does_not_corrupt_text_or_advance_version() {
    let mgr = DocumentManager::new();
    let uri = Url::parse("file:///Recovery.java").unwrap();
    mgr.open(uri.clone(), 1, "class Recovery { int x = 1; }".to_string());

    let res = mgr.change(
        &uri,
        2,
        vec![TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(99, 0), Position::new(99, 5))),
            range_length: None,
            text: "broken".to_string(),
        }],
    );
    assert!(matches!(res, Err(EditError::InvalidRange(_))));

    let snap = mgr.get_snapshot(&uri).unwrap();
    assert_eq!(snap.version, 1);
    assert_eq!(snap.text.as_ref(), "class Recovery { int x = 1; }");
}

#[test]
fn same_uri_multithreaded_edits_verify_outcomes_and_final_state() {
    let mgr = Arc::new(DocumentManager::new());
    let uri = Url::parse("file:///SameUriConcurrent.java").unwrap();
    mgr.open(
        uri.clone(),
        1,
        "class SameUriConcurrent { int v = 1; }".to_string(),
    );

    let start_barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    // Versions 2..=40 across 4 threads (distinct version numbers per thread)
    for t in 0..4i32 {
        let mgr_ref = Arc::clone(&mgr);
        let uri_ref = uri.clone();
        let barrier = Arc::clone(&start_barrier);
        handles.push(thread::spawn(move || {
            let mut ok_count = 0usize;
            let mut stale_count = 0usize;
            barrier.wait();
            for step in 0..10i32 {
                let ver = 2 + step * 4 + t;
                match mgr_ref.change(
                    &uri_ref,
                    ver,
                    vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: format!("class SameUriConcurrent {{ int v = {ver}; }}"),
                    }],
                ) {
                    Ok(_) => ok_count += 1,
                    Err(EditError::StaleVersion { .. }) => stale_count += 1,
                    Err(other) => panic!("unexpected error in same-URI test: {other:?}"),
                }
            }
            (ok_count, stale_count)
        }));
    }

    let mut total_ok = 0usize;
    let mut total_stale = 0usize;
    for h in handles {
        let (ok, stale) = h.join().unwrap();
        total_ok += ok;
        total_stale += stale;
    }

    assert_eq!(total_ok + total_stale, 40);
    assert!(total_ok >= 1);

    let snap = mgr.get_snapshot(&uri).unwrap();
    // Highest possible version is 2 + 9 * 4 + 3 = 41
    assert_eq!(snap.version, 41);
    assert_eq!(
        snap.text.as_ref(),
        "class SameUriConcurrent { int v = 41; }"
    );
    assert_eq!(*snap.line_index, LineIndex::new(&snap.text));
    let full = parse_java(&snap.text, None).unwrap();
    assert_eq!(
        snap.tree.as_ref().unwrap().root_node().to_sexp(),
        full.root_node().to_sexp()
    );
}

#[test]
fn multiple_fields_on_one_line_extracted() {
    let src = "public class Student { int age, marks, rollNumber; }";
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let syms = extract_document_symbols(&tree, src, &idx);
    let fields: Vec<&str> = syms[0]
        .children
        .as_ref()
        .unwrap()
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(fields, vec!["age", "marks", "rollNumber"]);
}

#[test]
fn concurrent_edits_across_documents_succeed() {
    let mgr = Arc::new(DocumentManager::new());
    let mut handles = Vec::new();

    for i in 0..8 {
        let mgr_ref = Arc::clone(&mgr);
        handles.push(thread::spawn(move || {
            let uri = Url::parse(&format!("file:///Doc{i}.java")).unwrap();
            mgr_ref.open(uri.clone(), 1, format!("class Doc{i} {{ int v = 0; }}"));
            for v in 2..=20 {
                mgr_ref
                    .change(
                        &uri,
                        v,
                        vec![TextDocumentContentChangeEvent {
                            range: None,
                            range_length: None,
                            text: format!("class Doc{i} {{ int v = {v}; }}"),
                        }],
                    )
                    .unwrap();
            }
            let snap = mgr_ref.get_snapshot(&uri).unwrap();
            assert_eq!(snap.version, 20);
            assert!(snap.tree.is_some());
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_simultaneous_first_queue_creation_spawns_one_worker() {
    let coord = Arc::new(DocumentCoordinator::new(None, None));
    let uri = Url::parse("file:///RaceInit.java").unwrap();

    let mut tasks = Vec::new();
    for i in 0..4 {
        let c = Arc::clone(&coord);
        let u = uri.clone();
        tasks.push(tokio::spawn(async move {
            c.open(u, 1, format!("class Init{i} {{}}")).await;
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }

    let snap = coord.get_latest_snapshot(&uri).await;
    assert!(snap.is_some());
    assert_eq!(coord.active_worker_count(), 1);
    assert_eq!(coord.queue_count(), 1);

    coord.close(uri.clone()).await;
    // Barrier via shutdown guarantees worker exited cleanly
    coord.shutdown().await;
    assert_eq!(coord.active_worker_count(), 0);
    assert_eq!(coord.queue_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_rapid_open_change_close_reopen_and_cleanup() {
    let coord = Arc::new(DocumentCoordinator::new(None, None));
    let uri = Url::parse("file:///Lifecycle.java").unwrap();

    coord
        .open(uri.clone(), 1, "class OldLife { int a = 1; }".to_string())
        .await;
    coord
        .change(
            uri.clone(),
            2,
            vec![TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 24), Position::new(0, 25))),
                range_length: None,
                text: "2".to_string(),
            }],
        )
        .await;
    coord.close(uri.clone()).await;

    // Immediately reopen and edit
    coord
        .open(uri.clone(), 1, "class NewLife { int b = 10; }".to_string())
        .await;
    coord
        .change(
            uri.clone(),
            2,
            vec![TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 24), Position::new(0, 26))),
                range_length: None,
                text: "99".to_string(),
            }],
        )
        .await;

    let snap = coord.get_latest_snapshot(&uri).await.unwrap();
    assert_eq!(snap.version, 2);
    assert_eq!(snap.text.as_ref(), "class NewLife { int b = 99; }");

    // Repeated open/close cycles must not accumulate workers
    for i in 0..30 {
        let u = Url::parse(&format!("file:///Cycle{i}.java")).unwrap();
        coord
            .open(u.clone(), 1, format!("class Cycle{i} {{}}"))
            .await;
        coord.close(u).await;
    }

    coord.shutdown().await;
    assert_eq!(coord.active_worker_count(), 0);
    assert_eq!(coord.queue_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_shutdown_exits_with_open_documents() {
    use std::time::Duration;

    let coord = Arc::new(DocumentCoordinator::new(None, None));
    for i in 0..5 {
        let uri = Url::parse(&format!("file:///OpenShutdown{i}.java")).unwrap();
        coord
            .open(uri, 1, format!("class OpenShutdown{i} {{ int x = {i}; }}"))
            .await;
    }
    assert_eq!(coord.active_worker_count(), 5);

    tokio::time::timeout(Duration::from_secs(2), coord.shutdown())
        .await
        .expect("coordinator shutdown timed out with open documents");

    assert_eq!(coord.active_worker_count(), 0);
    assert_eq!(coord.queue_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_close_followed_by_snapshot_still_exits_worker() {
    use std::time::Duration;

    let coord = Arc::new(DocumentCoordinator::new(None, None));
    let uri = Url::parse("file:///CloseThenSnap.java").unwrap();
    coord
        .open(uri.clone(), 1, "class CloseThenSnap {}".to_string())
        .await;
    coord.close(uri.clone()).await;

    let snap = coord.get_latest_snapshot(&uri).await;
    assert!(snap.is_none());

    tokio::time::timeout(Duration::from_secs(2), coord.shutdown())
        .await
        .expect("shutdown timed out");
    assert_eq!(coord.active_worker_count(), 0);
    assert_eq!(coord.queue_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_retires_workers_before_shutdown_and_never_loses_reopen() {
    use std::time::{Duration, Instant};

    let coord = Arc::new(DocumentCoordinator::new(None, None));
    let uri = Url::parse("file:///RetireRace.java").unwrap();

    // 1. Rapid close -> immediate reopen cycles on the SAME URI: no accepted op may be lost.
    for cycle in 1..=25i32 {
        coord
            .open(
                uri.clone(),
                1,
                format!("class Cycle{cycle} {{ int a = 1; }}"),
            )
            .await;
        coord
            .change(
                uri.clone(),
                2,
                vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: format!("class Cycle{cycle} {{ int a = {cycle}; }}"),
                }],
            )
            .await;
        if cycle < 25 {
            coord.close(uri.clone()).await;
        }
    }

    let snap = coord.get_latest_snapshot(&uri).await.unwrap();
    assert_eq!(snap.version, 2);
    assert_eq!(snap.text.as_ref(), "class Cycle25 { int a = 25; }");

    // 2. Close final document and verify worker + queue retire *before* calling shutdown().
    coord.close(uri.clone()).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while coord.active_worker_count() > 0 || coord.queue_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "worker did not retire on Close before shutdown (workers={}, queues={})",
            coord.active_worker_count(),
            coord.queue_count()
        );
        tokio::task::yield_now().await;
    }

    assert_eq!(coord.active_worker_count(), 0);
    assert_eq!(coord.queue_count(), 0);
    coord.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_full_queue_snapshot_waits_for_latest_edit() {
    let coord = Arc::new(DocumentCoordinator::new(None, None));
    let uri = Url::parse("file:///QueueFull.java").unwrap();

    coord
        .open(uri.clone(), 1, "class QueueFull { int v = 1; }".to_string())
        .await;

    // Enqueue 80 edits (> QUEUE_CAPACITY = 64) to exercise backpressure & queue-full conditions
    for ver in 2..=81 {
        coord
            .change(
                uri.clone(),
                ver,
                vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: format!("class QueueFull {{ int v = {ver}; }}"),
                }],
            )
            .await;
    }

    let snap = coord
        .get_latest_snapshot(&uri)
        .await
        .expect("snapshot must exist");
    assert_eq!(snap.version, 81);
    assert_eq!(snap.text.as_ref(), "class QueueFull { int v = 81; }");

    coord.shutdown().await;
}
