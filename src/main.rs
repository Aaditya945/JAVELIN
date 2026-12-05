use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{mpsc, Mutex};
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, Server};

use kynora_java_engine::classpath::ClasspathIndex;
use kynora_java_engine::completion;
use kynora_java_engine::coordinator::DocumentCoordinator;
use kynora_java_engine::scope;
use kynora_java_engine::symbols;
use kynora_java_engine::workspace::{self, WorkspaceIndexerHandle, WorkspaceJarManager};

enum ClientEvent {
    Diagnostics {
        uri: Url,
        diags: Vec<Diagnostic>,
        version: Option<i32>,
    },
    Warning(String),
}

struct KynoraBackend {
    coordinator: Arc<DocumentCoordinator>,
    workspace_roots: Mutex<Vec<PathBuf>>,
    explicit_jdk_home: Mutex<Option<PathBuf>>,
    indexing_handles: Mutex<Vec<WorkspaceIndexerHandle>>,
    classpath: Arc<ClasspathIndex>,
    jar_manager: Arc<WorkspaceJarManager>,
}

impl KynoraBackend {
    fn new(client: Client) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<ClientEvent>();
        let client_clone = client.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    ClientEvent::Diagnostics {
                        uri,
                        diags,
                        version,
                    } => {
                        client_clone.publish_diagnostics(uri, diags, version).await;
                    }
                    ClientEvent::Warning(msg) => {
                        client_clone.log_message(MessageType::WARNING, msg).await;
                    }
                }
            }
        });

        let tx_diag = tx.clone();
        let on_diag = Arc::new(
            move |uri: Url, diags: Vec<Diagnostic>, version: Option<i32>| {
                let _ = tx_diag.send(ClientEvent::Diagnostics {
                    uri,
                    diags,
                    version,
                });
            },
        );

        let on_warn = Arc::new(move |msg: String| {
            let _ = tx.send(ClientEvent::Warning(msg));
        });

        Self {
            coordinator: Arc::new(DocumentCoordinator::new(Some(on_diag), Some(on_warn))),
            workspace_roots: Mutex::new(Vec::new()),
            explicit_jdk_home: Mutex::new(None),
            indexing_handles: Mutex::new(Vec::new()),
            classpath: Arc::new(ClasspathIndex::new_with_fallback_jdk()),
            jar_manager: Arc::new(WorkspaceJarManager::new()),
        }
    }

    async fn await_pending_indexing(&self) {
        let handles: Vec<WorkspaceIndexerHandle> = {
            let mut guard = self.indexing_handles.lock().await;
            std::mem::take(&mut *guard)
        };
        for h in handles {
            let _ = h.wait().await;
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for KynoraBackend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let mut roots = Vec::new();
        if let Some(folders) = params.workspace_folders {
            for f in folders {
                if let Ok(p) = f.uri.to_file_path() {
                    roots.push(p);
                }
            }
        } else if let Some(root_uri) = params.root_uri {
            if let Ok(p) = root_uri.to_file_path() {
                roots.push(p);
            }
        }
        *self.workspace_roots.lock().await = workspace::deduplicate_roots(roots);
        if let Some(opts) = params.initialization_options {
            let explicit = opts
                .get("jdkHome")
                .or_else(|| opts.get("javaHome"))
                .or_else(|| opts.get("java").and_then(|j| j.get("home")))
                .and_then(|v| v.as_str())
                .map(PathBuf::from);
            *self.explicit_jdk_home.lock().await = explicit;
        }

        let java_filter = FileOperationRegistrationOptions {
            filters: vec![FileOperationFilter {
                scheme: Some("file".to_string()),
                pattern: FileOperationPattern {
                    glob: "**/*.java".to_string(),
                    matches: Some(FileOperationPatternKind::File),
                    options: None,
                },
            }],
        };

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "kynora-java-lsp".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::INCREMENTAL,
                )),
                document_symbol_provider: Some(OneOf::Left(true)),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                definition_provider: Some(OneOf::Left(true)),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![".".to_string()]),
                    ..Default::default()
                }),
                workspace: Some(WorkspaceServerCapabilities {
                    workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(OneOf::Left(true)),
                    }),
                    file_operations: Some(WorkspaceFileOperationsServerCapabilities {
                        did_create: Some(java_filter.clone()),
                        did_rename: Some(java_filter.clone()),
                        did_delete: Some(java_filter),
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        let roots = self.workspace_roots.lock().await.clone();
        let explicit_home = self.explicit_jdk_home.lock().await.clone();
        let jdk_handle = workspace::reevaluate_workspace_jdk(
            roots.clone(),
            explicit_home,
            Arc::clone(&self.classpath),
        );
        let mut handles = vec![jdk_handle];
        if !roots.is_empty() {
            let vfs = self.coordinator.vfs();
            let index = self.coordinator.index();
            handles.push(workspace::spawn_workspace_indexing(
                roots.clone(),
                vfs,
                index,
                None,
            ));
            handles.push(workspace::spawn_jar_indexing(
                roots,
                Arc::clone(&self.classpath),
                Arc::clone(&self.jar_manager),
            ));
        }
        let mut guard = self.indexing_handles.lock().await;
        guard.extend(handles);
    }

    async fn shutdown(&self) -> Result<()> {
        let handles: Vec<WorkspaceIndexerHandle> = {
            let mut guard = self.indexing_handles.lock().await;
            std::mem::take(&mut *guard)
        };
        for h in handles {
            h.cancel_and_wait().await;
        }
        self.coordinator.shutdown().await;
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let doc = params.text_document;
        self.coordinator.open(doc.uri, doc.version, doc.text).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        self.coordinator
            .change(
                params.text_document.uri,
                params.text_document.version,
                params.content_changes,
            )
            .await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.coordinator.close(params.text_document.uri).await;
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        let vfs = self.coordinator.vfs();
        let index = self.coordinator.index();

        for removed in params.event.removed {
            workspace::remove_workspace_folder_entries(&removed.uri, &vfs, &index);
            if let Ok(p) = removed.uri.to_file_path() {
                self.jar_manager.remove_root(&p, &self.classpath);
                let norm_removed = kynora_java_engine::classpath::normalize_jar_identity(&p);
                let mut roots_guard = self.workspace_roots.lock().await;
                roots_guard.retain(|r| {
                    kynora_java_engine::classpath::normalize_jar_identity(r) != norm_removed
                });
            }
        }

        let mut added_roots = Vec::new();
        for added in params.event.added {
            if let Ok(p) = added.uri.to_file_path() {
                added_roots.push(p);
            }
        }
        if !added_roots.is_empty() {
            {
                let mut roots_guard = self.workspace_roots.lock().await;
                let mut merged = std::mem::take(&mut *roots_guard);
                merged.extend(added_roots.iter().cloned());
                *roots_guard = workspace::deduplicate_roots(merged);
            }
            let java_handle =
                workspace::spawn_workspace_indexing(added_roots.clone(), vfs, index, None);
            let jar_handle = workspace::spawn_jar_indexing(
                added_roots,
                Arc::clone(&self.classpath),
                Arc::clone(&self.jar_manager),
            );
            let mut guard = self.indexing_handles.lock().await;
            guard.push(java_handle);
            guard.push(jar_handle);
        }
        let updated_roots = self.workspace_roots.lock().await.clone();
        let explicit_home = self.explicit_jdk_home.lock().await.clone();
        let jdk_handle = workspace::reevaluate_workspace_jdk(
            updated_roots,
            explicit_home,
            Arc::clone(&self.classpath),
        );
        self.indexing_handles.lock().await.push(jdk_handle);
    }

    async fn did_create_files(&self, params: CreateFilesParams) {
        let vfs = self.coordinator.vfs();
        let index = self.coordinator.index();
        for f in params.files {
            if let Ok(uri) = Url::parse(&f.uri) {
                if let Ok(path) = uri.to_file_path() {
                    let v = Arc::clone(&vfs);
                    let i = Arc::clone(&index);
                    let _ = tokio::task::spawn_blocking(move || {
                        workspace::index_disk_file(&path, &v, &i);
                    })
                    .await;
                }
            }
        }
    }

    async fn did_rename_files(&self, params: RenameFilesParams) {
        let vfs = self.coordinator.vfs();
        let index = self.coordinator.index();
        for f in params.files {
            if let (Ok(old_uri), Ok(new_uri)) = (Url::parse(&f.old_uri), Url::parse(&f.new_uri)) {
                if !self.coordinator.rename_if_open(&old_uri, &new_uri).await {
                    let v = Arc::clone(&vfs);
                    let i = Arc::clone(&index);
                    let _ = tokio::task::spawn_blocking(move || {
                        workspace::handle_file_rename(&old_uri, &new_uri, &v, &i);
                    })
                    .await;
                }
            }
        }
    }

    async fn did_delete_files(&self, params: DeleteFilesParams) {
        let vfs = self.coordinator.vfs();
        let index = self.coordinator.index();
        for f in params.files {
            if let Ok(uri) = Url::parse(&f.uri) {
                workspace::remove_disk_or_workspace_file(&uri, &vfs, &index);
            }
        }
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let vfs = self.coordinator.vfs();
        let index = self.coordinator.index();
        for ev in params.changes {
            workspace::process_watched_file_event(
                &ev.uri,
                ev.typ,
                &vfs,
                &index,
                &self.classpath,
                &self.jar_manager,
            )
            .await;
        }
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri;
        let Some(snap) = self.coordinator.get_open_or_disk_snapshot(&uri).await else {
            return Ok(None);
        };

        let syms = tokio::task::spawn_blocking(move || {
            let tree = snap.tree.as_ref()?;
            Some(symbols::extract_document_symbols(
                tree,
                &snap.text,
                &snap.line_index,
            ))
        })
        .await
        .ok()
        .flatten();

        Ok(syms.map(DocumentSymbolResponse::Nested))
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<Vec<SymbolInformation>>> {
        self.await_pending_indexing().await;
        let index = self.coordinator.index();
        let query = params.query;
        let results = tokio::task::spawn_blocking(move || index.search_workspace_symbols(&query))
            .await
            .ok()
            .unwrap_or_default();
        Ok(Some(results))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        self.await_pending_indexing().await;
        let uri = params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let Some(snap) = self.coordinator.get_open_or_disk_snapshot(&uri).await else {
            return Ok(None);
        };

        let vfs = self.coordinator.vfs();
        let index = self.coordinator.index();
        let loc = tokio::task::spawn_blocking(move || {
            let tree = snap.tree.as_ref()?;
            let file_id = vfs.get_or_assign_id(&uri);
            index.goto_definition(
                file_id,
                &uri,
                tree,
                &snap.text,
                &snap.line_index,
                &snap.symbol_model,
                pos,
            )
        })
        .await
        .ok()
        .flatten();

        Ok(loc.map(GotoDefinitionResponse::Scalar))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        self.await_pending_indexing().await;
        let uri = params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let Some(snap) = self.coordinator.get_open_or_disk_snapshot(&uri).await else {
            return Ok(None);
        };

        let vfs = self.coordinator.vfs();
        let index = self.coordinator.index();
        let cp = Arc::clone(&self.classpath);
        let info = tokio::task::spawn_blocking(move || {
            let tree = snap.tree.as_ref()?;
            let file_id = vfs.get_or_assign_id(&uri);
            if let Some(h) = index.hover_info(
                file_id,
                tree,
                &snap.text,
                &snap.line_index,
                &snap.symbol_model,
                pos,
            ) {
                return Some(h);
            }
            let ident = scope::identifier_at_position(tree, &snap.text, &snap.line_index, pos)?;
            let fqn = cp.resolve_type_fqn(&ident, &snap.symbol_model.import_specs)?;
            cp.hover_for_type(&fqn)
        })
        .await
        .ok()
        .flatten();

        Ok(info)
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        self.await_pending_indexing().await;
        let uri = params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let Some(snap) = self.coordinator.get_open_or_disk_snapshot(&uri).await else {
            return Ok(None);
        };

        let index = self.coordinator.index();
        let cp = Arc::clone(&self.classpath);
        let items = tokio::task::spawn_blocking(move || {
            Some(completion::context_completions(
                snap.tree.as_ref(),
                &snap.text,
                &snap.line_index,
                &snap.symbol_model,
                &index,
                &cp,
                pos,
            ))
        })
        .await
        .ok()
        .flatten();

        Ok(items.map(CompletionResponse::Array))
    }
}

#[tokio::main]
async fn main() {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::new(KynoraBackend::new);
    Server::new(stdin, stdout, socket)
        .concurrency_level(1)
        .serve(service)
        .await;
}
