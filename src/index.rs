use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use tower_lsp::lsp_types::{Hover, Location, Position, SymbolInformation, Url};
use tree_sitter::Tree;

use crate::classpath::ReceiverKind;
use crate::line_index::LineIndex;
use crate::scope::{
    format_hover, identifier_at_position, resolve_local_symbol_at_position, FileSymbolModel,
    ScopedSymbol, SymbolDefKind,
};
use crate::vfs::{FileId, Vfs};

#[derive(Debug, Clone)]
pub struct ExternalSupertypeRef {
    pub name: String,
    pub package: Option<String>,
    pub imports: Vec<crate::scope::ImportSpec>,
}

#[derive(Debug, Clone)]
pub struct IndexedSymbolEntry {
    pub file_id: FileId,
    pub uri: Url,
    pub package: Option<String>,
    pub fqn: String,
    pub symbol: ScopedSymbol,
}

#[derive(Debug, Clone)]
pub struct IndexedFile {
    pub file_id: FileId,
    pub uri: Url,
    pub model: Arc<FileSymbolModel>,
}

#[derive(Debug, Default)]
struct IndexState {
    files: HashMap<FileId, IndexedFile>,
    by_fqn: HashMap<String, Vec<IndexedSymbolEntry>>,
    by_short_name: HashMap<String, Vec<IndexedSymbolEntry>>,
}

/// Concurrent project-wide symbol index with atomic multi-map synchronization:
/// - All updates/removals mutate `files`, `by_fqn`, and `by_short_name` under a single write lock.
/// - Readers acquire a consistent read snapshot across all three maps.
#[derive(Debug, Default)]
pub struct SymbolIndex {
    state: RwLock<IndexState>,
}

impl SymbolIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update_file(&self, file_id: FileId, uri: Url, model: Arc<FileSymbolModel>) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        Self::remove_file_locked(&mut guard, file_id);
        Self::insert_file_locked(&mut guard, file_id, uri, model);
    }

    /// Atomically commits a disk parse to both `Vfs` and `SymbolIndex` only if the file
    /// is NOT currently open as an editor buffer.
    pub fn commit_disk_if_not_open(
        &self,
        vfs: &Vfs,
        uri: &Url,
        text: Arc<str>,
        model: Arc<FileSymbolModel>,
    ) -> Option<FileId> {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let committed_id = vfs.set_disk_if_not_open(uri, text)?;
        Self::remove_file_locked(&mut guard, committed_id);
        Self::insert_file_locked(&mut guard, committed_id, uri.clone(), model);
        Some(committed_id)
    }

    /// Atomically restores disk-backed state or removes index entries on `didClose`.
    pub fn commit_close_and_restore_disk(
        &self,
        vfs: &Vfs,
        uri: &Url,
        disk_state: Option<(Arc<str>, Arc<FileSymbolModel>)>,
    ) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let disk_text = disk_state.as_ref().map(|(t, _)| Arc::clone(t));
        if let Some(file_id) = vfs.mark_closed(uri, disk_text) {
            Self::remove_file_locked(&mut guard, file_id);
            if let Some((_, model)) = disk_state {
                Self::insert_file_locked(&mut guard, file_id, uri.clone(), model);
            }
        }
    }

    /// Atomically removes a disk-backed file from both `Vfs` and `SymbolIndex`,
    /// doing nothing if the file is currently an active open editor buffer.
    pub fn remove_disk_if_not_open(&self, vfs: &Vfs, uri: &Url) -> Option<FileId> {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let file_id = vfs.remove_disk_file(uri)?;
        Self::remove_file_locked(&mut guard, file_id);
        Some(file_id)
    }

    pub fn remove_file(&self, file_id: FileId) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        Self::remove_file_locked(&mut guard, file_id);
    }

    pub fn lookup_fqn(&self, fqn: &str) -> Vec<IndexedSymbolEntry> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard.by_fqn.get(fqn).cloned().unwrap_or_default()
    }

    fn insert_file_locked(
        state: &mut IndexState,
        file_id: FileId,
        uri: Url,
        model: Arc<FileSymbolModel>,
    ) {
        let pkg = model.package.as_deref();
        for sym in &model.symbols {
            if matches!(
                sym.kind,
                SymbolDefKind::Package
                    | SymbolDefKind::Import
                    | SymbolDefKind::LocalVariable
                    | SymbolDefKind::Parameter
            ) {
                continue;
            }

            let fqn = match (&sym.container_name, pkg) {
                (Some(container), Some(p)) => format!("{p}.{container}.{}", sym.name),
                (Some(container), None) => format!("{container}.{}", sym.name),
                (None, Some(p)) => format!("{p}.{}", sym.name),
                (None, None) => sym.name.clone(),
            };

            let entry = IndexedSymbolEntry {
                file_id,
                uri: uri.clone(),
                package: pkg.map(|s| s.to_string()),
                fqn: fqn.clone(),
                symbol: sym.clone(),
            };

            state.by_fqn.entry(fqn).or_default().push(entry.clone());
            state
                .by_short_name
                .entry(sym.name.clone())
                .or_default()
                .push(entry);
        }

        state.files.insert(
            file_id,
            IndexedFile {
                file_id,
                uri,
                model,
            },
        );
    }

    fn remove_file_locked(state: &mut IndexState, file_id: FileId) {
        if let Some(old_file) = state.files.remove(&file_id) {
            let pkg = old_file.model.package.as_deref();
            for sym in &old_file.model.symbols {
                let fqn = match (&sym.container_name, pkg) {
                    (Some(container), Some(p)) => format!("{p}.{container}.{}", sym.name),
                    (Some(container), None) => format!("{container}.{}", sym.name),
                    (None, Some(p)) => format!("{p}.{}", sym.name),
                    (None, None) => sym.name.clone(),
                };
                if let Some(list) = state.by_fqn.get_mut(&fqn) {
                    list.retain(|e| e.file_id != file_id);
                    if list.is_empty() {
                        state.by_fqn.remove(&fqn);
                    }
                }
                if let Some(list) = state.by_short_name.get_mut(&sym.name) {
                    list.retain(|e| e.file_id != file_id);
                    if list.is_empty() {
                        state.by_short_name.remove(&sym.name);
                    }
                }
            }
        }
    }

    pub fn get_file_model(&self, file_id: FileId) -> Option<Arc<FileSymbolModel>> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard.files.get(&file_id).map(|f| Arc::clone(&f.model))
    }

    pub fn has_project_type_fqn(&self, fqn: &str) -> bool {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_fqn
            .get(fqn)
            .map(|v| v.iter().any(|e| e.symbol.kind.is_type_decl()))
            .unwrap_or(false)
    }

    pub fn unique_project_type_by_short_name(&self, short_name: &str) -> Option<String> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let entries = guard.by_short_name.get(short_name)?;
        let types: Vec<&IndexedSymbolEntry> = entries
            .iter()
            .filter(|e| e.symbol.kind.is_type_decl())
            .collect();
        if types.len() == 1 {
            Some(types[0].fqn.clone())
        } else {
            None
        }
    }

    pub fn file_package_and_imports(
        &self,
        file_id: FileId,
    ) -> (Option<String>, Vec<crate::scope::ImportSpec>) {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        match guard.files.get(&file_id) {
            Some(f) => (f.model.package.clone(), f.model.import_specs.clone()),
            None => (None, Vec::new()),
        }
    }

    pub fn indexed_file_count(&self) -> usize {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard.files.len()
    }

    /// Resolves an identifier at `pos` under a consistent read lock across all index maps:
    /// 1. Innermost local symbol
    /// 2. Explicit non-static imports (types only) & explicit static imports (members only)
    /// 3. Same-package type declaration
    /// 4. Wildcard imports (respecting static vs non-static distinction, only if unambiguous)
    /// 5. Unambiguous workspace top-level type fallback
    pub fn resolve_cross_file(
        &self,
        file_id: FileId,
        tree: &Tree,
        source: &str,
        line_index: &LineIndex,
        model: &FileSymbolModel,
        pos: Position,
    ) -> Option<IndexedSymbolEntry> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());

        if let Some(local) = resolve_local_symbol_at_position(tree, source, line_index, model, pos)
        {
            let uri = guard.files.get(&file_id).map(|f| f.uri.clone())?;
            return Some(IndexedSymbolEntry {
                file_id,
                uri,
                package: model.package.clone(),
                fqn: local.name.clone(),
                symbol: local.clone(),
            });
        }

        let name = identifier_at_position(tree, source, line_index, pos)?;

        // 1. Explicit imports (distinguish static vs ordinary imports)
        for imp in &model.import_specs {
            if !imp.is_wildcard {
                if let Some(short) = imp.path.rsplit('.').next() {
                    if short == name {
                        if let Some(entries) = guard.by_fqn.get(&imp.path) {
                            let filtered: Vec<&IndexedSymbolEntry> = entries
                                .iter()
                                .filter(|e| {
                                    if imp.is_static {
                                        e.symbol.kind.is_static_importable_member()
                                    } else {
                                        e.symbol.kind.is_type_decl()
                                    }
                                })
                                .collect();
                            if filtered.len() == 1 {
                                return Some(filtered[0].clone());
                            }
                        }
                    }
                }
            }
        }

        // 2. Same-package type declaration
        if let Some(pkg) = &model.package {
            let candidate = format!("{pkg}.{name}");
            if let Some(entries) = guard.by_fqn.get(&candidate) {
                let type_matches: Vec<&IndexedSymbolEntry> = entries
                    .iter()
                    .filter(|e| e.symbol.kind.is_type_decl())
                    .collect();
                if type_matches.len() == 1 {
                    return Some(type_matches[0].clone());
                }
            }
        }

        // 3. Wildcard imports (respecting static vs ordinary)
        let mut wildcard_matches = Vec::new();
        for imp in &model.import_specs {
            if imp.is_wildcard {
                if let Some(prefix) = imp.path.strip_suffix(".*") {
                    let candidate = format!("{prefix}.{name}");
                    if let Some(entries) = guard.by_fqn.get(&candidate) {
                        for e in entries {
                            let ok = if imp.is_static {
                                e.symbol.kind.is_static_importable_member()
                            } else {
                                e.symbol.kind.is_type_decl()
                            };
                            if ok {
                                wildcard_matches.push(e.clone());
                            }
                        }
                    }
                }
            }
        }
        if wildcard_matches.len() == 1 {
            return wildcard_matches.into_iter().next();
        }

        // 4. Unambiguous workspace top-level type fallback
        if let Some(entries) = guard.by_short_name.get(&name) {
            let type_matches: Vec<&IndexedSymbolEntry> = entries
                .iter()
                .filter(|e| e.symbol.kind.is_type_decl())
                .collect();
            if type_matches.len() == 1 {
                return Some(type_matches[0].clone());
            }
        }

        None
    }

    #[allow(clippy::too_many_arguments)]
    pub fn goto_definition(
        &self,
        file_id: FileId,
        uri: &Url,
        tree: &Tree,
        source: &str,
        line_index: &LineIndex,
        model: &FileSymbolModel,
        pos: Position,
    ) -> Option<Location> {
        if let Some(entry) =
            self.resolve_cross_file(file_id, tree, source, line_index, model, pos)
        {
            return Some(Location {
                uri: entry.uri,
                range: entry.symbol.selection_range,
            });
        }
        crate::scope::goto_definition(uri, tree, source, line_index, model, pos)
    }

    pub fn hover_info(
        &self,
        file_id: FileId,
        tree: &Tree,
        source: &str,
        line_index: &LineIndex,
        model: &FileSymbolModel,
        pos: Position,
    ) -> Option<Hover> {
        if let Some(entry) =
            self.resolve_cross_file(file_id, tree, source, line_index, model, pos)
        {
            return Some(format_hover(&entry.symbol, entry.package.as_deref()));
        }
        crate::scope::hover_info(tree, source, line_index, model, pos)
    }

    /// Resolves a short type name against project source files (explicit imports, same-package,
    /// unambiguous wildcard, or unique workspace type).
    pub fn resolve_project_type_fqn(
        &self,
        name: &str,
        package: Option<&str>,
        imports: &[crate::scope::ImportSpec],
    ) -> Option<String> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        Self::resolve_project_type_fqn_locked(&guard, name, package, imports)
    }

    fn resolve_project_type_fqn_locked(
        guard: &IndexState,
        name: &str,
        package: Option<&str>,
        imports: &[crate::scope::ImportSpec],
    ) -> Option<String> {
        let clean = name.split('<').next().unwrap_or(name).trim();

        if guard
            .by_fqn
            .get(clean)
            .map(|v| v.iter().any(|e| e.symbol.kind.is_type_decl()))
            .unwrap_or(false)
        {
            return Some(clean.to_string());
        }

        for imp in imports {
            if !imp.is_wildcard
                && !imp.is_static
                && imp.path.rsplit('.').next() == Some(clean)
                && guard
                    .by_fqn
                    .get(&imp.path)
                    .map(|v| v.iter().any(|e| e.symbol.kind.is_type_decl()))
                    .unwrap_or(false)
            {
                return Some(imp.path.clone());
            }
        }

        if let Some(pkg) = package {
            let candidate = format!("{pkg}.{clean}");
            if guard
                .by_fqn
                .get(&candidate)
                .map(|v| v.iter().any(|e| e.symbol.kind.is_type_decl()))
                .unwrap_or(false)
            {
                return Some(candidate);
            }
        }

        for imp in imports {
            if imp.is_wildcard && !imp.is_static {
                if let Some(prefix) = imp.path.strip_suffix(".*") {
                    let candidate = format!("{prefix}.{clean}");
                    if guard
                        .by_fqn
                        .get(&candidate)
                        .map(|v| v.iter().any(|e| e.symbol.kind.is_type_decl()))
                        .unwrap_or(false)
                    {
                        return Some(candidate);
                    }
                }
            }
        }

        if let Some(entries) = guard.by_short_name.get(clean) {
            let types: Vec<&IndexedSymbolEntry> = entries
                .iter()
                .filter(|e| e.symbol.kind.is_type_decl())
                .collect();
            if types.len() == 1 {
                return Some(types[0].fqn.clone());
            }
        }

        None
    }

    /// Returns visible field and method symbols for project type `type_fqn`:
    /// - Walks project-defined `supertypes` (`extends` / `implements`) cycle-safely.
    /// - Filters out `private` members from supertypes.
    /// - Respects `ReceiverKind::Instance` vs `ReceiverKind::StaticType`.
    /// - Deduplicates overridden methods and shadowed fields (subclass wins).
    pub fn members_of_project_type(
        &self,
        type_fqn: &str,
        receiver_kind: ReceiverKind,
    ) -> Vec<IndexedSymbolEntry> {
        self.members_of_project_type_with_external_supertypes(type_fqn, receiver_kind)
            .0
    }

    /// Returns visible project members together with any unresolved external supertypes
    /// (with declaring file package and imports) so completion can merge inherited JAR/JDK members.
    pub fn members_of_project_type_with_external_supertypes(
        &self,
        type_fqn: &str,
        receiver_kind: ReceiverKind,
    ) -> (Vec<IndexedSymbolEntry>, Vec<ExternalSupertypeRef>) {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut visited = HashSet::new();
        let mut seen_fields = HashSet::new();
        let mut seen_methods = HashSet::new();
        let mut out = Vec::new();
        let mut external_supertypes = Vec::new();
        Self::collect_project_members_rec(
            &guard,
            type_fqn,
            true,
            receiver_kind,
            &mut visited,
            &mut seen_fields,
            &mut seen_methods,
            &mut out,
            &mut external_supertypes,
        );
        out.sort_by(|a, b| a.symbol.name.cmp(&b.symbol.name));
        (out, external_supertypes)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_project_members_rec(
        guard: &IndexState,
        type_fqn: &str,
        is_direct: bool,
        receiver_kind: ReceiverKind,
        visited: &mut HashSet<String>,
        seen_fields: &mut HashSet<String>,
        seen_methods: &mut HashSet<(String, Vec<String>)>,
        out: &mut Vec<IndexedSymbolEntry>,
        external_supertypes: &mut Vec<ExternalSupertypeRef>,
    ) {
        if !visited.insert(type_fqn.to_string()) {
            return;
        }

        let prefix = format!("{type_fqn}.");
        for (fqn, entries) in &guard.by_fqn {
            if let Some(rest) = fqn.strip_prefix(&prefix) {
                if !rest.contains('.') {
                    for e in entries {
                        if !matches!(
                            e.symbol.kind,
                            SymbolDefKind::Field
                                | SymbolDefKind::Method
                                | SymbolDefKind::EnumConstant
                        ) {
                            continue;
                        }
                        if !is_direct && e.symbol.is_private {
                            continue;
                        }
                        let is_static = e.symbol.is_static
                            || e.symbol.kind == SymbolDefKind::EnumConstant;
                        let static_ok = match receiver_kind {
                            ReceiverKind::StaticType => is_static,
                            ReceiverKind::Instance => !is_static,
                        };
                        if !static_ok {
                            continue;
                        }
                        match e.symbol.kind {
                            SymbolDefKind::Field | SymbolDefKind::EnumConstant => {
                                if seen_fields.insert(e.symbol.name.clone()) {
                                    out.push(e.clone());
                                }
                            }
                            SymbolDefKind::Method => {
                                let norm_params: Vec<String> = e
                                    .symbol
                                    .param_types
                                    .iter()
                                    .map(|p| p.rsplit('.').next().unwrap_or(p).to_string())
                                    .collect();
                                if seen_methods.insert((e.symbol.name.clone(), norm_params)) {
                                    out.push(e.clone());
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        if let Some(type_entries) = guard.by_fqn.get(type_fqn) {
            for te in type_entries.iter().filter(|e| e.symbol.kind.is_type_decl()) {
                let (pkg, imports): (Option<&str>, &[crate::scope::ImportSpec]) =
                    match guard.files.get(&te.file_id) {
                        Some(f) => (f.model.package.as_deref(), &f.model.import_specs),
                        None => (te.package.as_deref(), &[]),
                    };
                for sup in &te.symbol.supertypes {
                    if let Some(sup_fqn) =
                        Self::resolve_project_type_fqn_locked(guard, sup, pkg, imports)
                    {
                        Self::collect_project_members_rec(
                            guard,
                            &sup_fqn,
                            false,
                            receiver_kind,
                            visited,
                            seen_fields,
                            seen_methods,
                            out,
                            external_supertypes,
                        );
                    } else {
                        external_supertypes.push(ExternalSupertypeRef {
                            name: sup.clone(),
                            package: pkg.map(|p| p.to_string()),
                            imports: imports.to_vec(),
                        });
                    }
                }
            }
        }
    }

    #[allow(deprecated)]
    pub fn search_workspace_symbols(&self, query: &str) -> Vec<SymbolInformation> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let q = query.trim().to_lowercase();
        let mut results = Vec::new();

        for (name, list) in &guard.by_short_name {
            let name_lower = name.to_lowercase();
            if !q.is_empty() && !name_lower.contains(&q) {
                continue;
            }
            for item in list {
                results.push(SymbolInformation {
                    name: item.symbol.name.clone(),
                    kind: item.symbol.kind.to_lsp_symbol_kind(),
                    tags: None,
                    deprecated: None,
                    location: Location {
                        uri: item.uri.clone(),
                        range: item.symbol.selection_range,
                    },
                    container_name: item
                        .symbol
                        .container_name
                        .clone()
                        .or_else(|| item.package.clone()),
                });
            }
        }

        results.sort_by(|a, b| a.name.cmp(&b.name));
        results.truncate(200);
        results
    }
}
