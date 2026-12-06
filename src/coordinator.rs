use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use tower_lsp::lsp_types::{Diagnostic, TextDocumentContentChangeEvent, Url};

use crate::diagnostics;
use crate::documents::{DocumentManager, DocumentSnapshot, EditError};
use crate::index::SymbolIndex;
use crate::line_index::LineIndex;
use crate::parser::parse_java;
use crate::scope::build_file_symbol_model;
use crate::vfs::{normalize_uri, Vfs};

const QUEUE_CAPACITY: usize = 64;

pub type DiagnosticsCallback = Arc<dyn Fn(Url, Vec<Diagnostic>, Option<i32>) + Send + Sync>;
pub type WarningCallback = Arc<dyn Fn(String) + Send + Sync>;

enum DocOp {
    Open {
        version: i32,
        text: String,
    },
    Change {
        version: i32,
        changes: Vec<TextDocumentContentChangeEvent>,
    },
    Close,
    GetSnapshot {
        reply: oneshot::Sender<Option<DocumentSnapshot>>,
    },
}

#[derive(Clone)]
struct QueueEntry {
    worker_id: u64,
    tx: mpsc::Sender<DocOp>,
}

pub struct DocumentCoordinator {
    documents: Arc<DocumentManager>,
    vfs: Arc<Vfs>,
    index: Arc<SymbolIndex>,
    queues: Arc<DashMap<Url, QueueEntry>>,
    next_worker_id: AtomicU64,
    handles: Mutex<Vec<JoinHandle<()>>>,
    active_workers: Arc<AtomicUsize>,
    on_diagnostics: Option<DiagnosticsCallback>,
    on_warning: Option<WarningCallback>,
}

impl DocumentCoordinator {
    pub fn new(
        on_diagnostics: Option<DiagnosticsCallback>,
        on_warning: Option<WarningCallback>,
    ) -> Self {
        Self::with_workspace(
            Arc::new(Vfs::new()),
            Arc::new(SymbolIndex::new()),
            on_diagnostics,
            on_warning,
        )
    }

    pub fn with_workspace(
        vfs: Arc<Vfs>,
        index: Arc<SymbolIndex>,
        on_diagnostics: Option<DiagnosticsCallback>,
        on_warning: Option<WarningCallback>,
    ) -> Self {
        Self {
            documents: Arc::new(DocumentManager::new()),
            vfs,
            index,
            queues: Arc::new(DashMap::new()),
            next_worker_id: AtomicU64::new(1),
            handles: Mutex::new(Vec::new()),
            active_workers: Arc::new(AtomicUsize::new(0)),
            on_diagnostics,
            on_warning,
        }
    }

    pub fn vfs(&self) -> Arc<Vfs> {
        Arc::clone(&self.vfs)
    }

    pub fn index(&self) -> Arc<SymbolIndex> {
        Arc::clone(&self.index)
    }

    pub fn active_worker_count(&self) -> usize {
        self.active_workers.load(Ordering::SeqCst)
    }

    pub fn queue_count(&self) -> usize {
        self.queues.len()
    }

    async fn send_op(&self, uri: &Url, op: DocOp) {
        let norm_uri = normalize_uri(uri);
        let mut op_opt = Some(op);
        loop {
            let current_op = op_opt.take().expect("op must be present");
            enum Outcome {
                Done,
                Retry { op: DocOp, yield_first: bool },
                Spawned(JoinHandle<()>),
            }

            let outcome = match self.queues.entry(norm_uri.clone()) {
                Entry::Occupied(occupied) => match occupied.get().tx.try_send(current_op) {
                    Ok(()) => Outcome::Done,
                    Err(TrySendError::Full(returned)) => Outcome::Retry {
                        op: returned,
                        yield_first: true,
                    },
                    Err(TrySendError::Closed(returned)) => {
                        occupied.remove();
                        Outcome::Retry {
                            op: returned,
                            yield_first: false,
                        }
                    }
                },
                Entry::Vacant(vacant) => {
                    let worker_id = self.next_worker_id.fetch_add(1, Ordering::Relaxed);
                    let (tx, mut rx) = mpsc::channel::<DocOp>(QUEUE_CAPACITY);
                    let _ = tx.try_send(current_op);
                    vacant.insert(QueueEntry { worker_id, tx });

                    let docs = Arc::clone(&self.documents);
                    let vfs = Arc::clone(&self.vfs);
                    let index = Arc::clone(&self.index);
                    let queues = Arc::clone(&self.queues);
                    let active_workers = Arc::clone(&self.active_workers);
                    let on_diag = self.on_diagnostics.clone();
                    let on_warn = self.on_warning.clone();
                    let worker_uri = norm_uri.clone();

                    active_workers.fetch_add(1, Ordering::SeqCst);
                    let handle = tokio::spawn(async move {
                        let mut is_open = false;

                        while let Some(op) = rx.recv().await {
                            match op {
                                DocOp::Open { version, text } => {
                                    is_open = true;
                                    let docs_ref = Arc::clone(&docs);
                                    let vfs_ref = Arc::clone(&vfs);
                                    let idx_ref = Arc::clone(&index);
                                    let u = worker_uri.clone();
                                    let diags = tokio::task::spawn_blocking(move || {
                                        let snap = docs_ref.open(u.clone(), version, text);
                                        let file_id =
                                            vfs_ref.set_open_buffer(&u, Arc::clone(&snap.text));
                                        idx_ref.update_file(
                                            file_id,
                                            u,
                                            Arc::clone(&snap.symbol_model),
                                        );
                                        snap.tree
                                            .as_ref()
                                            .map(|t| {
                                                diagnostics::collect_syntax_diagnostics(
                                                    t,
                                                    &snap.text,
                                                    &snap.line_index,
                                                )
                                            })
                                            .unwrap_or_default()
                                    })
                                    .await
                                    .unwrap_or_default();

                                    if let Some(cb) = &on_diag {
                                        cb(worker_uri.clone(), diags, Some(version));
                                    }
                                }
                                DocOp::Change { version, changes } => {
                                    let docs_ref = Arc::clone(&docs);
                                    let vfs_ref = Arc::clone(&vfs);
                                    let idx_ref = Arc::clone(&index);
                                    let u = worker_uri.clone();
                                    let outcome = tokio::task::spawn_blocking(move || {
                                        docs_ref.change(&u, version, changes).map(|snap| {
                                            let file_id =
                                                vfs_ref.set_open_buffer(&u, Arc::clone(&snap.text));
                                            idx_ref.update_file(
                                                file_id,
                                                u.clone(),
                                                Arc::clone(&snap.symbol_model),
                                            );
                                            snap.tree
                                                .as_ref()
                                                .map(|t| {
                                                    diagnostics::collect_syntax_diagnostics(
                                                        t,
                                                        &snap.text,
                                                        &snap.line_index,
                                                    )
                                                })
                                                .unwrap_or_default()
                                        })
                                    })
                                    .await;

                                    match outcome {
                                        Ok(Ok(diags)) => {
                                            if let Some(cb) = &on_diag {
                                                cb(worker_uri.clone(), diags, Some(version));
                                            }
                                        }
                                        Ok(Err(err)) => {
                                            if let Some(cb) = &on_warn {
                                                cb(format!(
                                                    "Rejected edit for {worker_uri}: {err:?}"
                                                ));
                                            }
                                        }
                                        Err(join_err) => {
                                            if let Some(cb) = &on_warn {
                                                cb(format!(
                                                    "Worker join error for {worker_uri}: {join_err}"
                                                ));
                                            }
                                        }
                                    }
                                }
                                DocOp::Close => {
                                    is_open = false;
                                    let docs_ref = Arc::clone(&docs);
                                    let vfs_ref = Arc::clone(&vfs);
                                    let idx_ref = Arc::clone(&index);
                                    let u = worker_uri.clone();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        docs_ref.close(&u);
                                        let disk_text: Option<Arc<str>> = u
                                            .to_file_path()
                                            .ok()
                                            .and_then(|p| std::fs::read_to_string(p).ok())
                                            .map(Arc::from);
                                        let disk_state = disk_text.and_then(|text| {
                                            let tree = parse_java(&text, None)?;
                                            let idx = LineIndex::new(&text);
                                            let model =
                                                Arc::new(build_file_symbol_model(&tree, &text, &idx));
                                            Some((text, model))
                                        });
                                        idx_ref.commit_close_and_restore_disk(
                                            &vfs_ref,
                                            &u,
                                            disk_state,
                                        );
                                    })
                                    .await;
                                    if let Some(cb) = &on_diag {
                                        cb(worker_uri.clone(), Vec::new(), None);
                                    }
                                }
                                DocOp::GetSnapshot { reply } => {
                                    let _ = reply.send(docs.get_snapshot(&worker_uri));
                                }
                            }

                            if !is_open {
                                if let Entry::Occupied(entry) = queues.entry(worker_uri.clone()) {
                                    if entry.get().worker_id == worker_id && rx.is_empty() {
                                        rx.close();
                                        entry.remove();
                                        break;
                                    }
                                }
                            }
                        }

                        if let Entry::Occupied(entry) = queues.entry(worker_uri) {
                            if entry.get().worker_id == worker_id {
                                entry.remove();
                            }
                        }
                        active_workers.fetch_sub(1, Ordering::SeqCst);
                    });

                    Outcome::Spawned(handle)
                }
            };

            match outcome {
                Outcome::Done => return,
                Outcome::Spawned(handle) => {
                    let mut handles = self.handles.lock().await;
                    handles.retain(|existing| !existing.is_finished());
                    handles.push(handle);
                    return;
                }
                Outcome::Retry { op, yield_first } => {
                    op_opt = Some(op);
                    if yield_first {
                        tokio::task::yield_now().await;
                    }
                }
            }
        }
    }

    pub async fn open(&self, uri: Url, version: i32, text: String) {
        self.send_op(&uri, DocOp::Open { version, text }).await;
    }

    pub async fn change(
        &self,
        uri: Url,
        version: i32,
        changes: Vec<TextDocumentContentChangeEvent>,
    ) {
        self.send_op(&uri, DocOp::Change { version, changes }).await;
    }

    pub async fn close(&self, uri: Url) {
        self.send_op(&uri, DocOp::Close).await;
    }

    pub async fn get_latest_snapshot(&self, uri: &Url) -> Option<DocumentSnapshot> {
        let norm_uri = normalize_uri(uri);
        let (tx_chan, rx_chan) = oneshot::channel();
        let mut reply_tx_opt = Some(tx_chan);

        loop {
            enum Attempt {
                Sent,
                Retry(oneshot::Sender<Option<DocumentSnapshot>>),
                NoWorker,
            }

            let reply_tx = reply_tx_opt.take().expect("reply_tx must be present");
            let attempt = match self.queues.get(&norm_uri) {
                Some(entry) => match entry.tx.try_send(DocOp::GetSnapshot { reply: reply_tx }) {
                    Ok(()) => Attempt::Sent,
                    Err(TrySendError::Full(DocOp::GetSnapshot { reply }))
                    | Err(TrySendError::Closed(DocOp::GetSnapshot { reply })) => {
                        Attempt::Retry(reply)
                    }
                    Err(_) => unreachable!(),
                },
                None => Attempt::NoWorker,
            };

            match attempt {
                Attempt::Sent => return rx_chan.await.ok().flatten(),
                Attempt::Retry(reply) => {
                    reply_tx_opt = Some(reply);
                    tokio::task::yield_now().await;
                }
                Attempt::NoWorker => return self.documents.get_snapshot(&norm_uri),
            }
        }
    }

    /// Unified open-buffer or disk-file snapshot for LSP read requests.
    pub async fn get_open_or_disk_snapshot(&self, uri: &Url) -> Option<DocumentSnapshot> {
        if let Some(open) = self.get_latest_snapshot(uri).await {
            return Some(open);
        }
        let norm_uri = normalize_uri(uri);
        let vfs = Arc::clone(&self.vfs);
        tokio::task::spawn_blocking(move || {
            let text = vfs.get_text(&norm_uri).or_else(|| {
                norm_uri
                    .to_file_path()
                    .ok()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .map(Arc::from)
            })?;
            let tree = parse_java(&text, None);
            let line_index = Arc::new(LineIndex::new(&text));
            let symbol_model = Arc::new(
                tree.as_ref()
                    .map(|t| build_file_symbol_model(t, &text, &line_index))
                    .unwrap_or_default(),
            );
            Some(DocumentSnapshot {
                instance_id: 0,
                text,
                line_index,
                version: 0,
                tree,
                symbol_model,
            })
        })
        .await
        .ok()
        .flatten()
    }

    /// Migrates an active open buffer if renamed before `didClose`/`didOpen`.
    pub async fn rename_if_open(&self, old_uri: &Url, new_uri: &Url) -> bool {
        if let Some(snap) = self.get_latest_snapshot(old_uri).await {
            self.close(old_uri.clone()).await;
            if self.get_latest_snapshot(new_uri).await.is_none() {
                self.open(new_uri.clone(), 1, snap.text.to_string()).await;
            }
            return true;
        }
        false
    }

    pub fn raw_manager(&self) -> &DocumentManager {
        &self.documents
    }

    pub async fn shutdown(&self) {
        self.queues.clear();
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.handles.lock().await;
            std::mem::take(&mut *guard)
        };
        for h in handles {
            let _ = h.await;
        }
    }
}

pub fn format_edit_error(err: &EditError) -> String {
    format!("{err:?}")
}
