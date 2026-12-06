use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tower_lsp::lsp_types::Url;

use crate::index::SymbolIndex;
use crate::line_index::LineIndex;
use crate::parser::parse_java;
use crate::scope::build_file_symbol_model;
use crate::vfs::{normalize_uri, Vfs};

pub const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "build",
    "out",
    ".gradle",
    ".idea",
    "node_modules",
];
const INDEX_QUEUE_CAPACITY: usize = 128;

pub fn deduplicate_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in roots {
        let canon = std::fs::canonicalize(&r).unwrap_or(r);
        if seen.insert(canon.clone()) {
            out.push(canon);
        }
    }
    out
}

pub fn discover_java_files(root: &Path) -> Vec<PathBuf> {
    let mut visited_dirs = HashSet::new();
    let mut out = Vec::new();
    walk_dir(root, &mut visited_dirs, &mut out);
    out.sort();
    out
}

fn walk_dir(dir: &Path, visited_dirs: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    let Ok(canon) = std::fs::canonicalize(dir) else {
        return;
    };
    // Symlink-loop protection
    if !visited_dirs.insert(canon) {
        return;
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let skip = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| IGNORED_DIRS.contains(&n))
                .unwrap_or(false);
            if !skip {
                walk_dir(&path, visited_dirs, out);
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("java") {
            out.push(path);
        }
    }
}

pub struct WorkspaceIndexerHandle {
    cancel: Arc<AtomicBool>,
    task: JoinHandle<usize>,
}

impl WorkspaceIndexerHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    pub async fn wait(self) -> usize {
        self.task.await.unwrap_or(0)
    }

    pub async fn cancel_and_wait(self) {
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.task.await;
    }
}

/// Starts bounded fixed-worker-pool indexing over `roots` with safe cancellation.
pub fn spawn_workspace_indexing(
    roots: Vec<PathBuf>,
    vfs: Arc<Vfs>,
    index: Arc<SymbolIndex>,
    worker_limit: Option<usize>,
) -> WorkspaceIndexerHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_ref = Arc::clone(&cancel);

    let task = tokio::spawn(async move {
        let unique_roots = deduplicate_roots(roots);
        let mut all_files = Vec::new();
        for root in unique_roots {
            if cancel_ref.load(Ordering::SeqCst) {
                return 0;
            }
            all_files.extend(discover_java_files(&root));
        }

        let workers = worker_limit.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 8))
                .unwrap_or(4)
        });

        let (tx, rx) = mpsc::channel::<PathBuf>(INDEX_QUEUE_CAPACITY);
        let shared_rx = Arc::new(Mutex::new(rx));
        let indexed_count = Arc::new(AtomicUsize::new(0));

        let mut worker_handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let rx_ref = Arc::clone(&shared_rx);
            let vfs_ref = Arc::clone(&vfs);
            let idx_ref = Arc::clone(&index);
            let cancel_w = Arc::clone(&cancel_ref);
            let count_ref = Arc::clone(&indexed_count);

            worker_handles.push(tokio::spawn(async move {
                loop {
                    if cancel_w.load(Ordering::SeqCst) {
                        break;
                    }
                    let next_path = {
                        let mut guard = rx_ref.lock().await;
                        guard.recv().await
                    };
                    let Some(path) = next_path else {
                        break;
                    };
                    if cancel_w.load(Ordering::SeqCst) {
                        break;
                    }
                    let vfs_c = Arc::clone(&vfs_ref);
                    let idx_c = Arc::clone(&idx_ref);
                    let ok =
                        tokio::task::spawn_blocking(move || index_disk_file(&path, &vfs_c, &idx_c))
                            .await
                            .unwrap_or(false);
                    if ok {
                        count_ref.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }

        for path in all_files {
            if cancel_ref.load(Ordering::SeqCst) {
                break;
            }
            if tx.send(path).await.is_err() {
                break;
            }
        }
        drop(tx);

        for h in worker_handles {
            let _ = h.await;
        }
        indexed_count.load(Ordering::Relaxed)
    });

    WorkspaceIndexerHandle { cancel, task }
}

pub async fn index_workspace_roots(
    roots: Vec<PathBuf>,
    vfs: Arc<Vfs>,
    index: Arc<SymbolIndex>,
) -> usize {
    spawn_workspace_indexing(roots, vfs, index, None)
        .wait()
        .await
}

pub fn index_disk_file(path: &Path, vfs: &Vfs, index: &SymbolIndex) -> bool {
    let Ok(raw_uri) = Url::from_file_path(path) else {
        return false;
    };
    let uri = normalize_uri(&raw_uri);
    if vfs.is_open(&uri) {
        return false;
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    let shared: Arc<str> = Arc::from(content);
    let Some(tree) = parse_java(&shared, None) else {
        return false;
    };
    let line_index = LineIndex::new(&shared);
    let model = Arc::new(build_file_symbol_model(&tree, &shared, &line_index));
    index
        .commit_disk_if_not_open(vfs, &uri, shared, model)
        .is_some()
}

pub fn remove_disk_or_workspace_file(uri: &Url, vfs: &Vfs, index: &SymbolIndex) {
    let _ = index.remove_disk_if_not_open(vfs, uri);
}

pub fn remove_workspace_folder_entries(folder_uri: &Url, vfs: &Vfs, index: &SymbolIndex) {
    let uris = vfs.disk_files_under_prefix(folder_uri);
    for u in uris {
        remove_disk_or_workspace_file(&u, vfs, index);
    }
}

pub fn handle_file_rename(old_uri: &Url, new_uri: &Url, vfs: &Vfs, index: &SymbolIndex) {
    remove_disk_or_workspace_file(old_uri, vfs, index);
    if let Ok(new_path) = normalize_uri(new_uri).to_file_path() {
        index_disk_file(&new_path, vfs, index);
    }
}

#[derive(Debug, Default)]
struct JarTrackerState {
    roots: HashMap<PathBuf, (u64, HashSet<PathBuf>)>,
    jar_generations: HashMap<PathBuf, u64>,
    next_gen: u64,
}

impl JarTrackerState {
    fn bump_gen(&mut self) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        self.next_gen
    }
}

/// Coordinates multi-root workspace JAR ownership, folder-removal cleanup, and per-JAR
/// generation validation so neither removed folders nor stale background parses can leak or
/// resurrect outdated classes. Lock order is always `WorkspaceJarManager::state -> ClasspathIndex::state`.
#[derive(Debug, Default)]
pub struct WorkspaceJarManager {
    state: std::sync::Mutex<JarTrackerState>,
}

impl WorkspaceJarManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_roots(&self, roots: &[PathBuf]) -> Vec<(PathBuf, u64)> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut registered = Vec::with_capacity(roots.len());
        for r in roots {
            let norm = crate::classpath::normalize_jar_identity(r);
            let gen = guard.bump_gen();
            guard
                .roots
                .entry(norm.clone())
                .and_modify(|(existing_gen, _)| *existing_gen = gen)
                .or_insert_with(|| (gen, HashSet::new()));
            registered.push((norm, gen));
        }
        registered
    }

    pub fn is_root_active(&self, norm_root: &Path, gen: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .roots
            .get(norm_root)
            .map(|(g, _)| *g == gen)
            .unwrap_or(false)
    }

    /// Captures and advances the per-JAR generation before starting an async parse so any
    /// concurrent update, deletion, or newer indexing task invalidates this parse.
    pub fn begin_jar_indexing(&self, jar_path: &Path) -> (PathBuf, u64) {
        let norm_jar = crate::classpath::normalize_jar_identity(jar_path);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let jar_gen = guard.bump_gen();
        guard.jar_generations.insert(norm_jar.clone(), jar_gen);
        (norm_jar, jar_gen)
    }

    pub fn commit_jar_if_active(
        &self,
        norm_root: &Path,
        root_gen: u64,
        norm_jar: &Path,
        jar_gen: u64,
        classes: Vec<crate::classfile::ParsedClassFile>,
        classpath: &crate::classpath::ClasspathIndex,
    ) -> usize {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let root_ok = guard
            .roots
            .get(norm_root)
            .map(|(active_gen, _)| *active_gen == root_gen)
            .unwrap_or(false);
        let jar_ok = guard.jar_generations.get(norm_jar).copied() == Some(jar_gen);
        if !root_ok || !jar_ok {
            return 0;
        }
        if let Some((_, owned)) = guard.roots.get_mut(norm_root) {
            owned.insert(norm_jar.to_path_buf());
        }
        classpath.insert_jar_classes(norm_jar, classes)
    }

    /// Captures active owning workspace roots and advances per-JAR generation before parsing a
    /// watched JAR. Returns `None` if no active workspace root owns or contains `jar_path`.
    #[allow(clippy::type_complexity)]
    pub fn begin_watched_jar_indexing(
        &self,
        jar_path: &Path,
    ) -> Option<(PathBuf, u64, Vec<(PathBuf, u64)>)> {
        let norm_jar = crate::classpath::normalize_jar_identity(jar_path);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let expected_owners: Vec<(PathBuf, u64)> = guard
            .roots
            .iter()
            .filter_map(|(root, (root_gen, owned))| {
                if norm_jar.starts_with(root) || owned.contains(&norm_jar) {
                    Some((root.clone(), *root_gen))
                } else {
                    None
                }
            })
            .collect();
        if expected_owners.is_empty() {
            return None;
        }
        let jar_gen = guard.bump_gen();
        guard.jar_generations.insert(norm_jar.clone(), jar_gen);
        Some((norm_jar, jar_gen, expected_owners))
    }

    /// Commits a watched JAR update only if its captured `jar_gen` is still current AND at least
    /// one of its `expected_owners` is still active at the same root generation.
    pub fn commit_watched_jar_if_current(
        &self,
        jar_path: &Path,
        jar_gen: u64,
        expected_owners: &[(PathBuf, u64)],
        classes: Vec<crate::classfile::ParsedClassFile>,
        classpath: &crate::classpath::ClasspathIndex,
    ) -> usize {
        let norm_jar = crate::classpath::normalize_jar_identity(jar_path);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.jar_generations.get(&norm_jar).copied() != Some(jar_gen) {
            return 0;
        }
        let mut valid_owners = Vec::new();
        for (exp_root, exp_gen) in expected_owners {
            if let Some((active_gen, _)) = guard.roots.get(exp_root) {
                if active_gen == exp_gen {
                    valid_owners.push(exp_root.clone());
                }
            }
        }
        if valid_owners.is_empty() {
            return 0;
        }
        for owner in valid_owners {
            if let Some((_, owned)) = guard.roots.get_mut(&owner) {
                owned.insert(norm_jar.clone());
            }
        }
        classpath.remove_jar(&norm_jar);
        classpath.insert_jar_classes(&norm_jar, classes)
    }

    /// Removes `root` from active tracking and removes its JARs from `classpath` unless
    /// another still-active workspace root also owns the same normalized JAR.
    pub fn remove_root(
        &self,
        root: &Path,
        classpath: &crate::classpath::ClasspathIndex,
    ) -> Vec<PathBuf> {
        let norm_root = crate::classpath::normalize_jar_identity(root);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, owned_jars)) = guard.roots.remove(&norm_root) else {
            return Vec::new();
        };

        let mut still_owned = HashSet::new();
        for (_, jars) in guard.roots.values() {
            still_owned.extend(jars.iter().cloned());
        }

        let mut removed = Vec::new();
        for jar in owned_jars {
            if !still_owned.contains(&jar) {
                let inv_gen = guard.bump_gen();
                guard.jar_generations.insert(jar.clone(), inv_gen);
                classpath.remove_jar(&jar);
                removed.push(jar);
            }
        }
        removed
    }

    pub fn update_watched_jar(
        &self,
        jar_path: &Path,
        classes: Vec<crate::classfile::ParsedClassFile>,
        classpath: &crate::classpath::ClasspathIndex,
    ) -> usize {
        let norm_jar = crate::classpath::normalize_jar_identity(jar_path);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let new_gen = guard.bump_gen();
        guard.jar_generations.insert(norm_jar.clone(), new_gen);
        let mut has_owner = false;
        for (root, (_, owned)) in guard.roots.iter_mut() {
            if norm_jar.starts_with(root) || owned.contains(&norm_jar) {
                owned.insert(norm_jar.clone());
                has_owner = true;
            }
        }
        if !has_owner {
            return 0;
        }
        classpath.remove_jar(&norm_jar);
        classpath.insert_jar_classes(&norm_jar, classes)
    }

    pub fn remove_jar(
        &self,
        jar_path: &Path,
        classpath: &crate::classpath::ClasspathIndex,
    ) {
        let norm_jar = crate::classpath::normalize_jar_identity(jar_path);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let inv_gen = guard.bump_gen();
        guard.jar_generations.insert(norm_jar.clone(), inv_gen);
        for (_, owned) in guard.roots.values_mut() {
            owned.remove(&norm_jar);
        }
        classpath.remove_jar(&norm_jar);
    }

    pub fn owned_jars_for_root(&self, root: &Path) -> HashSet<PathBuf> {
        let norm_root = crate::classpath::normalize_jar_identity(root);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .roots
            .get(&norm_root)
            .map(|(_, jars)| jars.clone())
            .unwrap_or_default()
    }
}

/// Deterministic synchronization gate for testing async JAR indexing interleavings without sleeps.
#[derive(Clone)]
pub struct JarParseGate {
    pub entered: Arc<tokio::sync::Notify>,
    pub proceed: Arc<tokio::sync::Notify>,
}

/// Indexes all `.jar` files under `roots` on a cancellable background task, tracking per-root
/// ownership and per-JAR generations so removed folders or superseded updates cannot commit stale classes.
pub fn spawn_jar_indexing(
    roots: Vec<PathBuf>,
    classpath: Arc<crate::classpath::ClasspathIndex>,
    jar_manager: Arc<WorkspaceJarManager>,
) -> WorkspaceIndexerHandle {
    spawn_jar_indexing_with_gate(roots, classpath, jar_manager, None)
}

pub fn spawn_jar_indexing_with_gate(
    roots: Vec<PathBuf>,
    classpath: Arc<crate::classpath::ClasspathIndex>,
    jar_manager: Arc<WorkspaceJarManager>,
    gate: Option<JarParseGate>,
) -> WorkspaceIndexerHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_ref = Arc::clone(&cancel);
    let unique_roots = deduplicate_roots(roots);
    let registered = jar_manager.register_roots(&unique_roots);

    let task = tokio::spawn(async move {
        let mut total = 0usize;
        for (norm_root, root_gen) in registered {
            if cancel_ref.load(Ordering::SeqCst)
                || !jar_manager.is_root_active(&norm_root, root_gen)
            {
                break;
            }
            let jars = crate::classpath::discover_workspace_jars(std::slice::from_ref(&norm_root));
            for jar in jars {
                if cancel_ref.load(Ordering::SeqCst)
                    || !jar_manager.is_root_active(&norm_root, root_gen)
                {
                    break;
                }
                let (norm_jar, jar_gen) = jar_manager.begin_jar_indexing(&jar);
                let jar_clone = jar.clone();
                let (_, classes) = tokio::task::spawn_blocking(move || {
                    crate::classpath::ClasspathIndex::parse_jar_classes(&jar_clone)
                })
                .await
                .unwrap_or_else(|_| (norm_jar.clone(), Vec::new()));

                if let Some(ref g) = gate {
                    g.entered.notify_one();
                    g.proceed.notified().await;
                }

                if cancel_ref.load(Ordering::SeqCst) {
                    break;
                }
                total += jar_manager.commit_jar_if_active(
                    &norm_root,
                    root_gen,
                    &norm_jar,
                    jar_gen,
                    classes,
                    &classpath,
                );
            }
        }
        total
    });

    WorkspaceIndexerHandle { cancel, task }
}

/// Processes a single LSP watched-file event, routing `.jar` (case-insensitive) to the
/// ownership-checked JAR lifecycle and `.java` files to the source indexer.
pub async fn process_watched_file_event(
    uri: &Url,
    typ: tower_lsp::lsp_types::FileChangeType,
    vfs: &Arc<Vfs>,
    index: &Arc<SymbolIndex>,
    classpath: &Arc<crate::classpath::ClasspathIndex>,
    jar_manager: &Arc<WorkspaceJarManager>,
) {
    let Ok(path) = uri.to_file_path() else {
        return;
    };
    let is_jar = crate::classpath::is_jar_path(&path);
    match typ {
        tower_lsp::lsp_types::FileChangeType::CREATED
        | tower_lsp::lsp_types::FileChangeType::CHANGED => {
            if is_jar {
                if let Some((norm_jar, jar_gen, owners)) =
                    jar_manager.begin_watched_jar_indexing(&path)
                {
                    let cp_ref = Arc::clone(classpath);
                    let jm_ref = Arc::clone(jar_manager);
                    let _ = tokio::task::spawn_blocking(move || {
                        let (_, classes) =
                            crate::classpath::ClasspathIndex::parse_jar_classes(&path);
                        jm_ref.commit_watched_jar_if_current(
                            &norm_jar,
                            jar_gen,
                            &owners,
                            classes,
                            &cp_ref,
                        );
                    })
                    .await;
                }
            } else {
                let vfs_ref = Arc::clone(vfs);
                let idx_ref = Arc::clone(index);
                let _ = tokio::task::spawn_blocking(move || {
                    index_disk_file(&path, &vfs_ref, &idx_ref);
                })
                .await;
            }
        }
        tower_lsp::lsp_types::FileChangeType::DELETED => {
            if is_jar {
                jar_manager.remove_jar(&path, classpath);
            } else {
                remove_disk_or_workspace_file(uri, vfs, index);
            }
        }
        _ => {}
    }
}

pub fn spawn_jdk_indexing(
    config: crate::jdk::JdkConfig,
    classpath: Arc<crate::classpath::ClasspathIndex>,
) -> WorkspaceIndexerHandle {
    let expected_gen = classpath.bump_jdk_generation_and_detach();
    spawn_jdk_indexing_tracked(config, classpath, expected_gen)
}

/// Discovers and atomically commits the workspace JDK only if `ClasspathIndex`'s internal
/// generation still equals `expected_gen`, preventing stale async attachment races.
pub fn spawn_jdk_indexing_tracked(
    config: crate::jdk::JdkConfig,
    classpath: Arc<crate::classpath::ClasspathIndex>,
    expected_gen: u64,
) -> WorkspaceIndexerHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_ref = Arc::clone(&cancel);

    let task = tokio::spawn(async move {
        if cancel_ref.load(Ordering::SeqCst) || classpath.current_jdk_generation() != expected_gen {
            return 0;
        }
        let res = tokio::task::spawn_blocking(move || {
            let (inst_opt, _status) = crate::jdk::discover_jdk_with_status(&config);
            inst_opt.map(|inst| Arc::new(crate::jdk::JdkIndex::from_installation(inst)))
        })
        .await
        .ok()
        .flatten();

        if cancel_ref.load(Ordering::SeqCst) {
            return 0;
        }
        let count = res.as_ref().map(|j| j.indexed_class_count()).unwrap_or(0);
        if classpath.commit_jdk_if_generation(expected_gen, res) {
            count
        } else {
            0
        }
    });

    WorkspaceIndexerHandle { cancel, task }
}

/// Atomically bumps `ClasspathIndex`'s JDK generation, detaches any stale global JDK, and
/// starts a fresh tracked JDK discovery for `roots`.
pub fn reevaluate_workspace_jdk(
    roots: Vec<PathBuf>,
    explicit_home: Option<PathBuf>,
    classpath: Arc<crate::classpath::ClasspathIndex>,
) -> WorkspaceIndexerHandle {
    let next_gen = classpath.bump_jdk_generation_and_detach();
    spawn_jdk_indexing_tracked(
        crate::jdk::JdkConfig {
            explicit_home,
            workspace_roots: roots,
        },
        classpath,
        next_gen,
    )
}
