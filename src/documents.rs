use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dashmap::DashMap;
use tower_lsp::lsp_types::{Range, TextDocumentContentChangeEvent, Url};
use tree_sitter::{InputEdit, Point, Tree};

use crate::line_index::LineIndex;
use crate::parser::parse_java;
use crate::scope::{build_file_symbol_model, FileSymbolModel};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    DocumentNotFound,
    StaleVersion { current: i32, received: i32 },
    InstanceReplaced,
    InvalidRange(String),
}

#[derive(Debug, Clone)]
pub struct DocumentSnapshot {
    pub instance_id: u64,
    pub text: Arc<str>,
    pub line_index: Arc<LineIndex>,
    pub version: i32,
    pub tree: Option<Tree>,
    pub symbol_model: Arc<FileSymbolModel>,
}

#[derive(Debug)]
struct DocumentEntry {
    /// Per-URI mutex serializes edits on the same document instance without blocking other URIs.
    edit_lock: Arc<Mutex<()>>,
    snapshot: DocumentSnapshot,
}

#[derive(Debug, Default)]
pub struct DocumentManager {
    docs: DashMap<Url, DocumentEntry>,
    next_instance_id: AtomicU64,
}

impl DocumentManager {
    pub fn new() -> Self {
        Self {
            docs: DashMap::new(),
            next_instance_id: AtomicU64::new(1),
        }
    }

    pub fn open(&self, uri: Url, version: i32, text: String) -> DocumentSnapshot {
        let instance_id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        let tree = parse_java(&text, None);
        let line_index = Arc::new(LineIndex::new(&text));
        let symbol_model = Arc::new(
            tree.as_ref()
                .map(|t| build_file_symbol_model(t, &text, &line_index))
                .unwrap_or_default(),
        );
        let shared: Arc<str> = Arc::from(text);
        let snapshot = DocumentSnapshot {
            instance_id,
            text: shared,
            line_index,
            version,
            tree,
            symbol_model,
        };
        self.docs.insert(
            uri,
            DocumentEntry {
                edit_lock: Arc::new(Mutex::new(())),
                snapshot: snapshot.clone(),
            },
        );
        snapshot
    }

    /// Applies a batch of edits atomically.
    /// Verifies lock identity (`Arc::ptr_eq`) after acquiring the lock, rejects stale versions,
    /// and validates `instance_id` at commit time so close/reopen races cannot corrupt new documents.
    pub fn change(
        &self,
        uri: &Url,
        version: i32,
        changes: Vec<TextDocumentContentChangeEvent>,
    ) -> Result<DocumentSnapshot, EditError> {
        let edit_lock = match self.docs.get(uri) {
            Some(entry) => Arc::clone(&entry.edit_lock),
            None => return Err(EditError::DocumentNotFound),
        };

        let _guard = edit_lock.lock().unwrap_or_else(|e| e.into_inner());

        let (captured_instance_id, current_version, mut buffer, mut line_index, mut old_tree) =
            match self.docs.get(uri) {
                Some(entry) => {
                    if !Arc::ptr_eq(&entry.edit_lock, &edit_lock) {
                        return Err(EditError::InstanceReplaced);
                    }
                    (
                        entry.snapshot.instance_id,
                        entry.snapshot.version,
                        entry.snapshot.text.to_string(),
                        (*entry.snapshot.line_index).clone(),
                        entry.snapshot.tree.clone(),
                    )
                }
                None => return Err(EditError::DocumentNotFound),
            };

        if version <= current_version {
            return Err(EditError::StaleVersion {
                current: current_version,
                received: version,
            });
        }

        for change in changes {
            match change.range {
                Some(range) => {
                    let edit =
                        apply_incremental_edit(&mut buffer, &mut line_index, range, &change.text)?;
                    if let Some(tree) = old_tree.as_mut() {
                        tree.edit(&edit);
                    }
                }
                None => {
                    buffer = change.text;
                    line_index = LineIndex::new(&buffer);
                    old_tree = None;
                }
            }
        }

        let new_tree = parse_java(&buffer, old_tree.as_ref());
        let line_index_arc = Arc::new(line_index);
        let symbol_model = Arc::new(
            new_tree
                .as_ref()
                .map(|t| build_file_symbol_model(t, &buffer, &line_index_arc))
                .unwrap_or_default(),
        );
        let new_snapshot = DocumentSnapshot {
            instance_id: captured_instance_id,
            text: Arc::from(buffer),
            line_index: line_index_arc,
            version,
            tree: new_tree,
            symbol_model,
        };

        if let Some(mut entry) = self.docs.get_mut(uri) {
            if !Arc::ptr_eq(&entry.edit_lock, &edit_lock)
                || entry.snapshot.instance_id != captured_instance_id
            {
                return Err(EditError::InstanceReplaced);
            }
            entry.snapshot = new_snapshot.clone();
            Ok(new_snapshot)
        } else {
            Err(EditError::DocumentNotFound)
        }
    }

    pub fn close(&self, uri: &Url) {
        self.docs.remove(uri);
    }

    pub fn get_snapshot(&self, uri: &Url) -> Option<DocumentSnapshot> {
        self.docs.get(uri).map(|e| e.snapshot.clone())
    }
}

fn apply_incremental_edit(
    text: &mut String,
    line_index: &mut LineIndex,
    range: Range,
    replacement: &str,
) -> Result<InputEdit, EditError> {
    if range.start.line > range.end.line
        || (range.start.line == range.end.line && range.start.character > range.end.character)
    {
        return Err(EditError::InvalidRange(format!(
            "start {:?} is after end {:?}",
            range.start, range.end
        )));
    }

    let (start_byte, start_point) = line_index
        .try_lsp_position_to_offset_and_point(text, range.start)
        .ok_or_else(|| EditError::InvalidRange(format!("invalid start {:?}", range.start)))?;
    let (old_end_byte, old_end_point) = line_index
        .try_lsp_position_to_offset_and_point(text, range.end)
        .ok_or_else(|| EditError::InvalidRange(format!("invalid end {:?}", range.end)))?;

    if start_byte > old_end_byte || old_end_byte > text.len() {
        return Err(EditError::InvalidRange(
            "byte range out of bounds".to_string(),
        ));
    }

    let new_end_byte = start_byte + replacement.len();
    let new_end_point = advance_point(start_point, replacement);

    text.replace_range(start_byte..old_end_byte, replacement);
    line_index.apply_edit(start_byte, old_end_byte, replacement);

    Ok(InputEdit {
        start_byte,
        old_end_byte,
        new_end_byte,
        start_position: start_point,
        old_end_position: old_end_point,
        new_end_position: new_end_point,
    })
}

fn advance_point(start: Point, inserted: &str) -> Point {
    let mut row = start.row;
    let mut column = start.column;
    for segment in inserted.split_inclusive('\n') {
        if segment.ends_with('\n') {
            row += 1;
            column = 0;
        } else {
            column += segment.len();
        }
    }
    Point { row, column }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn old_lock_holder_is_rejected_after_close_and_reopen() {
        let mgr = Arc::new(DocumentManager::new());
        let uri = Url::parse("file:///DeterministicRace.java").unwrap();
        let old_snap = mgr.open(uri.clone(), 1, "class OldDoc { int a = 1; }".to_string());

        let old_lock = Arc::clone(&mgr.docs.get(&uri).unwrap().edit_lock);
        let held_guard = old_lock.lock().unwrap();

        let mgr_worker = Arc::clone(&mgr);
        let uri_worker = uri.clone();
        let worker = thread::spawn(move || {
            mgr_worker.change(
                &uri_worker,
                2,
                vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "class OldDoc { int a = 999; }".to_string(),
                }],
            )
        });

        // Wait deterministically with timeout until worker has cloned `old_lock` and blocked.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&old_lock) < 3 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for worker to acquire old_lock reference"
            );
            thread::yield_now();
        }

        mgr.close(&uri);
        let expected_new = "class NewDoc { String ok = \"yes\"; }";
        let new_snap = mgr.open(uri.clone(), 1, expected_new.to_string());

        drop(held_guard);
        let worker_result = worker.join().unwrap();
        assert!(matches!(worker_result, Err(EditError::InstanceReplaced)));

        let final_snap = mgr.get_snapshot(&uri).unwrap();
        assert!(new_snap.instance_id > old_snap.instance_id);
        assert_eq!(final_snap.instance_id, new_snap.instance_id);
        assert_eq!(final_snap.version, 1);
        assert_eq!(final_snap.text.as_ref(), expected_new);
        assert_eq!(*final_snap.line_index, LineIndex::new(&final_snap.text));
        let full = parse_java(&final_snap.text, None).unwrap();
        assert_eq!(
            final_snap.tree.as_ref().unwrap().root_node().to_sexp(),
            full.root_node().to_sexp()
        );
    }
}
