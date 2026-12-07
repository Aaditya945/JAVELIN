use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use tower_lsp::lsp_types::{
    CompletionItem, CompletionItemKind, Hover, HoverContents, MarkupContent, MarkupKind,
};
use zip::ZipArchive;

use crate::classfile::{
    parse_class_bytes, ClassFieldInfo, ClassMethodInfo, GenericType, ParsedClassFile,
    TypeArgument, TypeParamDecl,
};
use crate::scope::ImportSpec;

/// Maximum decompressed size (16 MB) accepted for a single `.class` entry inside a JAR.
pub const MAX_CLASS_ENTRY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassOrigin {
    /// Built-in fallback metadata for core JDK types (used when full JDK jmods/jimage is absent).
    FallbackJdkMetadata,
    /// Real JDK bytecode loaded lazily from `jmods/` or `lib/modules`.
    Jdk { module: String },
    Jar(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClasspathEntry {
    pub class: ParsedClassFile,
    pub origin: ClassOrigin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReceiverKind {
    Instance,
    StaticType,
}

/// Returns `true` if `path` has a `.jar` extension (case-insensitive, safe for non-UTF-8 paths).
pub fn is_jar_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("jar"))
        .unwrap_or(false)
}

/// Normalizes a JAR or workspace-root path into a canonical identity so `std::fs::canonicalize`
/// (`\\?\C:\...`), LSP watcher paths (`C:\...`), mixed separators, drive-letter casing, and
/// already-deleted paths all resolve to the exact same `PathBuf`.
pub fn normalize_jar_identity(path: &Path) -> PathBuf {
    let resolved = if path.exists() {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };

    let raw = resolved.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else if let Some(unc) = raw.strip_prefix("//?/UNC/") {
        format!("//{unc}")
    } else if let Some(rest) = raw.strip_prefix("//?/") {
        rest.to_string()
    } else {
        raw.into_owned()
    };

    let bytes = stripped.as_bytes();
    let is_unc_prefix = stripped.starts_with(r"\\") || stripped.starts_with("//");
    let is_windows_style = cfg!(windows)
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || is_unc_prefix;

    if is_windows_style {
        let is_unc = stripped.starts_with(r"\\") || stripped.starts_with("//");
        let (prefix, rest) = if is_unc {
            let trimmed = stripped.trim_start_matches(['\\', '/']);
            (r"\\".to_string(), trimmed)
        } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            let after_colon = &stripped[2..];
            let has_root = after_colon.starts_with(['\\', '/']);
            let pfx = if has_root {
                format!("{drive}:\\")
            } else {
                format!("{drive}:")
            };
            (pfx, after_colon.trim_start_matches(['\\', '/']))
        } else {
            (String::new(), stripped.as_str())
        };

        let mut stack: Vec<String> = Vec::new();
        for seg in rest.split(['\\', '/']) {
            match seg {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                s => stack.push(s.to_ascii_lowercase()),
            }
        }
        PathBuf::from(format!("{prefix}{}", stack.join(r"\")))
    } else {
        let is_abs = stripped.starts_with('/');
        let mut stack: Vec<&str> = Vec::new();
        for seg in stripped.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                s => stack.push(s),
            }
        }
        if is_abs {
            PathBuf::from(format!("/{}", stack.join("/")))
        } else {
            PathBuf::from(stack.join("/"))
        }
    }
}

#[derive(Debug, Default)]
struct JdkSlot {
    generation: u64,
    index: Option<Arc<crate::jdk::JdkIndex>>,
}

#[derive(Debug, Default)]
struct ClasspathState {
    classes: HashMap<String, ClasspathEntry>,
    by_simple_name: HashMap<String, Vec<String>>,
}

/// Thread-safe classpath index using a single `RwLock<ClasspathState>` so `classes` and
/// `by_simple_name` are always mutated atomically with zero lock-ordering deadlock risk.
#[derive(Debug, Default)]
pub struct ClasspathIndex {
    state: RwLock<ClasspathState>,
    jdk: RwLock<JdkSlot>,
}

impl ClasspathIndex {
    /// Creates a `ClasspathIndex` pre-seeded with built-in fallback JDK metadata.
    pub fn new_with_fallback_jdk() -> Self {
        let idx = Self::default();
        idx.seed_fallback_jdk_metadata();
        idx
    }

    pub fn attach_jdk(&self, jdk: Arc<crate::jdk::JdkIndex>) {
        let mut slot = self.jdk.write().unwrap_or_else(|e| e.into_inner());
        slot.generation = slot.generation.wrapping_add(1);
        slot.index = Some(jdk);
    }

    pub fn detach_jdk(&self) {
        let mut slot = self.jdk.write().unwrap_or_else(|e| e.into_inner());
        slot.generation = slot.generation.wrapping_add(1);
        slot.index = None;
    }

    pub fn bump_jdk_generation_and_detach(&self) -> u64 {
        let mut slot = self.jdk.write().unwrap_or_else(|e| e.into_inner());
        slot.generation = slot.generation.wrapping_add(1).max(1);
        slot.index = None;
        slot.generation
    }

    pub fn current_jdk_generation(&self) -> u64 {
        self.jdk
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Atomically checks `expected_gen` and attaches/detaches `jdk` under a single write lock.
    pub fn commit_jdk_if_generation(
        &self,
        expected_gen: u64,
        jdk: Option<Arc<crate::jdk::JdkIndex>>,
    ) -> bool {
        let mut slot = self.jdk.write().unwrap_or_else(|e| e.into_inner());
        if slot.generation != expected_gen {
            return false;
        }
        slot.index = jdk;
        true
    }

    pub fn jdk_index(&self) -> Option<Arc<crate::jdk::JdkIndex>> {
        self.jdk
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .index
            .clone()
    }

    fn normalize_origin(origin: ClassOrigin) -> ClassOrigin {
        match origin {
            ClassOrigin::FallbackJdkMetadata => ClassOrigin::FallbackJdkMetadata,
            ClassOrigin::Jdk { module } => ClassOrigin::Jdk { module },
            ClassOrigin::Jar(p) => ClassOrigin::Jar(normalize_jar_identity(&p)),
        }
    }

    /// Inserts a class only if its FQN is not already present (first-wins classpath determinism).
    /// Returns `true` if inserted, `false` if skipped as a duplicate.
    pub fn insert_class_if_absent(&self, cls: ParsedClassFile, origin: ClassOrigin) -> bool {
        let norm_origin = Self::normalize_origin(origin);
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        Self::insert_class_locked(&mut guard, cls, norm_origin)
    }

    fn insert_class_locked(
        state: &mut ClasspathState,
        cls: ParsedClassFile,
        origin: ClassOrigin,
    ) -> bool {
        let fqn = cls.fqn.clone();
        let simple = cls.simple_name.clone();
        if state.classes.contains_key(&fqn) {
            return false;
        }
        state.classes.insert(fqn.clone(), ClasspathEntry { class: cls, origin });
        let list = state.by_simple_name.entry(simple).or_default();
        if !list.contains(&fqn) {
            list.push(fqn);
        }
        true
    }

    /// Atomically inserts a batch of parsed classes for a normalized JAR path.
    pub fn insert_jar_classes(&self, jar_path: &Path, classes: Vec<ParsedClassFile>) -> usize {
        let norm_jar = normalize_jar_identity(jar_path);
        let origin = ClassOrigin::Jar(norm_jar);
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let mut count = 0usize;
        for cls in classes {
            if Self::insert_class_locked(&mut guard, cls, origin.clone()) {
                count += 1;
            }
        }
        count
    }

    pub fn remove_jar(&self, jar_path: &Path) {
        let target = normalize_jar_identity(jar_path);
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let removed_fqns: Vec<String> = guard
            .classes
            .iter()
            .filter_map(|(k, v)| match &v.origin {
                ClassOrigin::Jar(p) if *p == target => Some(k.clone()),
                _ => None,
            })
            .collect();
        if removed_fqns.is_empty() {
            return;
        }
        for k in &removed_fqns {
            guard.classes.remove(k);
        }
        for list in guard.by_simple_name.values_mut() {
            list.retain(|fqn| !removed_fqns.contains(fqn));
        }
        guard.by_simple_name.retain(|_, list| !list.is_empty());
    }

    pub fn class_count(&self) -> usize {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .classes
            .len()
    }

    pub fn has_class(&self, fqn: &str) -> bool {
        let in_state = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .classes
            .contains_key(fqn);
        if in_state {
            return true;
        }
        let jdk = self.jdk_index();
        jdk.map(|j| j.contains_class(fqn)).unwrap_or(false)
    }

    pub fn get_entry(&self, fqn: &str) -> Option<ClasspathEntry> {
        let fallback = {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            match guard.classes.get(fqn) {
                Some(e) if e.origin != ClassOrigin::FallbackJdkMetadata => return Some(e.clone()),
                Some(e) => Some(e.clone()),
                None => None,
            }
        };
        let jdk = self.jdk_index();
        if let Some(j) = jdk {
            if let Some(real_entry) = j.get_or_load_class(fqn) {
                return Some(real_entry);
            }
        }
        fallback
    }

    pub fn get_class(&self, fqn: &str) -> Option<ParsedClassFile> {
        self.get_entry(fqn).map(|e| e.class)
    }

    /// Parses base `.class` entries inside a `.jar` archive without mutating `ClasspathIndex`.
    ///
    /// Safety & determinism:
    /// - Enforces `MAX_CLASS_ENTRY_BYTES` per decompressed entry (rejecting oversized/corrupt entries).
    /// - Skips `META-INF/versions/` multi-release entries deterministically (base bytecode only in M3.1).
    pub fn parse_jar_classes(jar_path: &Path) -> (PathBuf, Vec<ParsedClassFile>) {
        let norm_jar = normalize_jar_identity(jar_path);
        let Ok(file) = File::open(jar_path) else {
            return (norm_jar, Vec::new());
        };
        let Ok(mut archive) = ZipArchive::new(file) else {
            return (norm_jar, Vec::new());
        };

        let mut parsed_classes = Vec::new();
        let mut buf = Vec::new();
        for i in 0..archive.len() {
            let Ok(entry) = archive.by_index(i) else {
                continue;
            };
            let name = entry.name().to_string();
            if !name.ends_with(".class")
                || name.ends_with("module-info.class")
                || name.ends_with("package-info.class")
                || name.starts_with("META-INF/versions/")
            {
                continue;
            }
            if entry.size() > MAX_CLASS_ENTRY_BYTES as u64 {
                continue;
            }
            buf.clear();
            let mut limited = entry.take((MAX_CLASS_ENTRY_BYTES + 1) as u64);
            if limited.read_to_end(&mut buf).is_err() || buf.len() > MAX_CLASS_ENTRY_BYTES {
                continue;
            }
            if let Ok(parsed) = parse_class_bytes(&buf) {
                parsed_classes.push(parsed);
            }
        }
        (norm_jar, parsed_classes)
    }

    /// Indexes base `.class` entries inside a `.jar` archive without launching a JVM.
    /// Never silently overwrites an already-indexed FQN (first-wins classpath order).
    pub fn index_jar(&self, jar_path: &Path) -> usize {
        let (norm_jar, parsed_classes) = Self::parse_jar_classes(jar_path);
        self.insert_jar_classes(&norm_jar, parsed_classes)
    }

    /// Resolves a short class name (like `String` or `List`) against explicit imports,
    /// implicit `java.lang.*`, and unambiguous wildcard imports.
    pub fn resolve_type_fqn(&self, name: &str, imports: &[ImportSpec]) -> Option<String> {
        self.resolve_type_fqn_in_package(name, None, imports)
    }

    /// Resolves a class name using Java JLS precedence:
    /// 1. Direct FQN (if already qualified)
    /// 2. Explicit single-type imports (shadow same-package types from other compilation units)
    /// 3. Same-package type
    /// 4. Implicit `java.lang.*` fallback
    /// 5. Unambiguous wildcard imports
    pub fn resolve_type_fqn_in_package(
        &self,
        name: &str,
        package: Option<&str>,
        imports: &[ImportSpec],
    ) -> Option<String> {
        let clean = name.split('<').next().unwrap_or(name).trim();
        if clean.is_empty() {
            return None;
        }
        if clean.contains('.') && self.has_class(clean) {
            return Some(clean.to_string());
        }

        for imp in imports {
            if !imp.is_wildcard
                && !imp.is_static
                && imp.path.rsplit('.').next() == Some(clean)
                && self.has_class(&imp.path)
            {
                return Some(imp.path.clone());
            }
        }

        if let Some(pkg) = package {
            let candidate = format!("{pkg}.{clean}");
            if self.has_class(&candidate) {
                return Some(candidate);
            }
        }

        let jl = format!("java.lang.{clean}");
        if self.has_class(&jl) {
            return Some(jl);
        }

        let mut wildcard_matches = Vec::new();
        for imp in imports {
            if imp.is_wildcard && !imp.is_static {
                if let Some(prefix) = imp.path.strip_suffix(".*") {
                    let candidate = format!("{prefix}.{clean}");
                    if self.has_class(&candidate) && !wildcard_matches.contains(&candidate) {
                        wildcard_matches.push(candidate);
                    }
                }
            }
        }
        if wildcard_matches.len() == 1 {
            return wildcard_matches.into_iter().next();
        }

        None
    }

    /// Collects visible members for `fqn`, walking `super_class` and `interfaces`:
    /// - Acquires a single read snapshot across the entire inheritance walk.
    /// - Cycle-safe (`visited` set).
    /// - Filters out `private` members from superclasses/interfaces.
    /// - Deduplicates overridden methods by `(name, param_types)` (subclass wins).
    /// - Respects `ReceiverKind::StaticType` vs `ReceiverKind::Instance`.
    pub fn collect_members(
        &self,
        fqn: &str,
        receiver_kind: ReceiverKind,
    ) -> (Vec<ClassFieldInfo>, Vec<ClassMethodInfo>) {
        self.collect_members_with_direct(fqn, true, receiver_kind)
    }

    /// Collects visible inherited members from `fqn` as a superclass (`is_direct = false`),
    /// hiding `private` members declared on `fqn` and its supertypes.
    pub fn collect_inherited_members(
        &self,
        fqn: &str,
        receiver_kind: ReceiverKind,
    ) -> (Vec<ClassFieldInfo>, Vec<ClassMethodInfo>) {
        self.collect_members_with_direct(fqn, false, receiver_kind)
    }

    fn collect_members_with_direct(
        &self,
        fqn: &str,
        is_direct: bool,
        receiver_kind: ReceiverKind,
    ) -> (Vec<ClassFieldInfo>, Vec<ClassMethodInfo>) {
        let mut visited = HashSet::new();
        let mut fields = Vec::new();
        let mut methods = Vec::new();
        let mut seen_methods: HashSet<(String, Vec<String>)> = HashSet::new();
        self.collect_members_rec(
            fqn,
            is_direct,
            receiver_kind,
            &mut visited,
            &mut fields,
            &mut methods,
            &mut seen_methods,
        );
        (fields, methods)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_members_rec(
        &self,
        fqn: &str,
        is_direct: bool,
        receiver_kind: ReceiverKind,
        visited: &mut HashSet<String>,
        fields: &mut Vec<ClassFieldInfo>,
        methods: &mut Vec<ClassMethodInfo>,
        seen_methods: &mut HashSet<(String, Vec<String>)>,
    ) {
        if !visited.insert(fqn.to_string()) {
            return;
        }
        let Some(entry) = self.get_entry(fqn) else {
            return;
        };
        let cls = &entry.class;

        for f in &cls.fields {
            if !is_direct && f.is_private {
                continue;
            }
            let static_ok = match receiver_kind {
                ReceiverKind::StaticType => f.is_static,
                ReceiverKind::Instance => !f.is_static,
            };
            if static_ok && !fields.iter().any(|existing| existing.name == f.name) {
                fields.push(f.clone());
            }
        }

        for m in &cls.methods {
            if m.name == "<init>" || (!is_direct && m.is_private) {
                continue;
            }
            let static_ok = match receiver_kind {
                ReceiverKind::StaticType => m.is_static,
                ReceiverKind::Instance => !m.is_static,
            };
            if static_ok && seen_methods.insert((m.name.clone(), m.param_types.clone())) {
                methods.push(m.clone());
            }
        }

        if let Some(sup) = &cls.super_class {
            self.collect_members_rec(
                sup,
                false,
                receiver_kind,
                visited,
                fields,
                methods,
                seen_methods,
            );
        }
        for iface in &cls.interfaces {
            self.collect_members_rec(
                iface,
                false,
                receiver_kind,
                visited,
                fields,
                methods,
                seen_methods,
            );
        }
    }

    pub fn completion_items_for_type(
        &self,
        fqn: &str,
        receiver_kind: ReceiverKind,
    ) -> Vec<CompletionItem> {
        let (fields, methods) = self.collect_inherited_members(fqn, receiver_kind);
        let mut items = Vec::new();

        for f in fields {
            let short_ty = f
                .generic_type
                .as_ref()
                .map(GenericType::short_name)
                .unwrap_or_else(|| {
                    f.type_name
                        .rsplit('.')
                        .next()
                        .unwrap_or(&f.type_name)
                        .to_string()
                });
            items.push(CompletionItem {
                label: f.name,
                kind: Some(CompletionItemKind::FIELD),
                detail: Some(short_ty),
                ..Default::default()
            });
        }

        for m in methods {
            let short_ret = m
                .generic_return_type
                .as_ref()
                .map(GenericType::short_name)
                .unwrap_or_else(|| {
                    m.return_type
                        .rsplit('.')
                        .next()
                        .unwrap_or(&m.return_type)
                        .to_string()
                });
            let params: Vec<String> = if m.generic_param_types.len() == m.param_types.len()
                && !m.generic_param_types.is_empty()
            {
                m.generic_param_types
                    .iter()
                    .map(GenericType::short_name)
                    .collect()
            } else {
                m.param_types
                    .iter()
                    .map(|p| p.rsplit('.').next().unwrap_or(p.as_str()).to_string())
                    .collect()
            };
            items.push(CompletionItem {
                label: m.name.clone(),
                kind: Some(CompletionItemKind::METHOD),
                detail: Some(format!("{}({}) -> {}", m.name, params.join(", "), short_ret)),
                ..Default::default()
            });
        }

        items
    }

    pub fn hover_for_type(&self, fqn: &str) -> Option<Hover> {
        let entry = self.get_entry(fqn)?;
        let cls = &entry.class;
        let mut mods = Vec::new();
        if cls.is_public {
            mods.push("public");
        }
        if cls.is_abstract && !cls.is_interface {
            mods.push("abstract");
        }
        if cls.is_final && !cls.is_enum {
            mods.push("final");
        }
        let kind = if cls.is_interface {
            "interface"
        } else if cls.is_enum {
            "enum"
        } else {
            "class"
        };
        let tp_suffix = if cls.type_params.is_empty() {
            String::new()
        } else {
            let tps: Vec<String> = cls.type_params.iter().map(ToString::to_string).collect();
            format!("<{}>", tps.join(", "))
        };
        let header = if mods.is_empty() {
            format!("{kind} {}{tp_suffix}", cls.fqn)
        } else {
            format!("{} {kind} {}{tp_suffix}", mods.join(" "), cls.fqn)
        };
        let origin_label = match &entry.origin {
            ClassOrigin::FallbackJdkMetadata => "Fallback JDK metadata".to_string(),
            ClassOrigin::Jdk { module } => format!("JDK module: {module}"),
            ClassOrigin::Jar(p) => {
                let s = p.to_string_lossy();
                let fname = s.rsplit(['/', '\\']).next().unwrap_or("archive.jar");
                format!("JAR: {fname}")
            }
        };
        let pkg = cls
            .package
            .as_deref()
            .map(|p| format!("\n\nPackage: `{p}`"))
            .unwrap_or_default();
        let sup = if let Some(gsup) = &cls.generic_super_class {
            format!("\nExtends: `{gsup}`")
        } else {
            cls.super_class
                .as_deref()
                .map(|s| format!("\nExtends: `{s}`"))
                .unwrap_or_default()
        };
        let ifaces = if !cls.generic_interfaces.is_empty() {
            let list: Vec<String> = cls
                .generic_interfaces
                .iter()
                .map(ToString::to_string)
                .collect();
            format!("\nImplements: `{}`", list.join("`, `"))
        } else if cls.interfaces.is_empty() {
            String::new()
        } else {
            format!("\nImplements: `{}`", cls.interfaces.join("`, `"))
        };

        Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: format!(
                    "```java\n{header}\n```\n*{origin_label}*{pkg}{sup}{ifaces}\n\nMembers: {} fields, {} methods",
                    cls.fields.len(),
                    cls.methods.len()
                ),
            }),
            range: None,
        })
    }

    fn seed_fallback_jdk_metadata(&self) {
        let core = vec![
            cls("java.lang.Object", None, vec![], false, false, true, false, false, vec![], vec![
                m("toString", vec![], "java.lang.String", false),
                m("equals", vec!["java.lang.Object"], "boolean", false),
                m("hashCode", vec![], "int", false),
                m("getClass", vec![], "java.lang.Class", false),
            ]),
            cls("java.lang.CharSequence", None, vec![], true, false, true, true, false, vec![], vec![
                m("length", vec![], "int", false),
                m("charAt", vec!["int"], "char", false),
                m("subSequence", vec!["int", "int"], "java.lang.CharSequence", false),
            ]),
            cls("java.lang.Class", Some("java.lang.Object"), vec![], false, false, true, false, true, vec![], vec![
                m("getName", vec![], "java.lang.String", false),
                m("getSimpleName", vec![], "java.lang.String", false),
            ]),
            cls("java.lang.String", Some("java.lang.Object"), vec!["java.lang.CharSequence"], false, false, true, false, true, vec![], vec![
                m("length", vec![], "int", false),
                m("isEmpty", vec![], "boolean", false),
                m("isBlank", vec![], "boolean", false),
                m("charAt", vec!["int"], "char", false),
                m("substring", vec!["int", "int"], "java.lang.String", false),
                m("toLowerCase", vec![], "java.lang.String", false),
                m("toUpperCase", vec![], "java.lang.String", false),
                m("trim", vec![], "java.lang.String", false),
                m("contains", vec!["java.lang.CharSequence"], "boolean", false),
                m("split", vec!["java.lang.String"], "java.lang.String[]", false),
                m("valueOf", vec!["java.lang.Object"], "java.lang.String", true),
            ]),
            cls("java.lang.StringBuilder", Some("java.lang.Object"), vec!["java.lang.CharSequence"], false, false, true, false, true, vec![], vec![
                m("append", vec!["java.lang.String"], "java.lang.StringBuilder", false),
                m("reverse", vec![], "java.lang.StringBuilder", false),
                m("length", vec![], "int", false),
                m("toString", vec![], "java.lang.String", false),
            ]),
            cls("java.io.InputStream", Some("java.lang.Object"), vec![], false, false, true, true, false, vec![], vec![
                m("read", vec![], "int", false),
                m("close", vec![], "void", false),
            ]),
            cls("java.io.PrintStream", Some("java.lang.Object"), vec![], false, false, true, false, false, vec![], vec![
                m("println", vec!["java.lang.String"], "void", false),
                m("print", vec!["java.lang.String"], "void", false),
                {
                    let mut pm = m("printf", vec!["java.lang.String", "java.lang.Object[]"], "java.io.PrintStream", false);
                    pm.is_varargs = true;
                    pm
                },
            ]),
            cls("java.lang.System", Some("java.lang.Object"), vec![], false, false, true, false, true, vec![
                f("out", "java.io.PrintStream", true),
                f("err", "java.io.PrintStream", true),
                f("in", "java.io.InputStream", true),
            ], vec![
                m("currentTimeMillis", vec![], "long", true),
                m("exit", vec!["int"], "void", true),
            ]),
            {
                let mut c = cls("java.util.Collection", None, vec![], true, false, true, true, false, vec![], vec![
                    m("size", vec![], "int", false),
                    m("isEmpty", vec![], "boolean", false),
                    mg("add", vec!["java.lang.Object"], vec![tv("E")], "boolean", Some(prim("boolean")), false),
                    m("contains", vec!["java.lang.Object"], "boolean", false),
                    m("clear", vec![], "void", false),
                ]);
                c.type_params = vec![tp("E")];
                c
            },
            {
                let mut c = cls("java.util.List", None, vec!["java.util.Collection"], true, false, true, true, false, vec![], vec![
                    mg("get", vec!["int"], vec![prim("int")], "java.lang.Object", Some(tv("E")), false),
                    mg("remove", vec!["int"], vec![prim("int")], "java.lang.Object", Some(tv("E")), false),
                ]);
                c.type_params = vec![tp("E")];
                c.generic_interfaces = vec![gcls("java.util.Collection", vec![TypeArgument::Exact(tv("E"))])];
                c
            },
            {
                let mut c = cls("java.util.ArrayList", Some("java.lang.Object"), vec!["java.util.List"], false, false, true, false, false, vec![], vec![
                    m("ensureCapacity", vec!["int"], "void", false),
                    m("trimToSize", vec![], "void", false),
                ]);
                c.type_params = vec![tp("E")];
                c.generic_interfaces = vec![gcls("java.util.List", vec![TypeArgument::Exact(tv("E"))])];
                c
            },
            {
                let mut c = cls("java.util.Map", None, vec![], true, false, true, true, false, vec![], vec![
                    mg("get", vec!["java.lang.Object"], vec![gcls("java.lang.Object", vec![])], "java.lang.Object", Some(tv("V")), false),
                    mg("put", vec!["java.lang.Object", "java.lang.Object"], vec![tv("K"), tv("V")], "java.lang.Object", Some(tv("V")), false),
                    m("containsKey", vec!["java.lang.Object"], "boolean", false),
                    m("size", vec![], "int", false),
                ]);
                c.type_params = vec![tp("K"), tp("V")];
                c
            },
        ];

        for c in core {
            self.insert_class_if_absent(c, ClassOrigin::FallbackJdkMetadata);
        }
    }
}

/// Discovers `.jar` files under `roots` with symlink-loop protection.
pub fn discover_workspace_jars(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut visited_dirs = HashSet::new();
    let mut jars = Vec::new();
    for root in roots {
        collect_jars(root, &mut visited_dirs, &mut jars);
    }
    for j in &mut jars {
        *j = normalize_jar_identity(j);
    }
    jars.sort();
    jars.dedup();
    jars
}

fn collect_jars(dir: &Path, visited_dirs: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    let Ok(canon) = std::fs::canonicalize(dir) else {
        return;
    };
    if !visited_dirs.insert(canon) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !crate::workspace::IGNORED_DIRS.contains(&name) {
                collect_jars(&p, visited_dirs, out);
            }
        } else if is_jar_path(&p) {
            out.push(p);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn cls(
    fqn: &str,
    super_class: Option<&str>,
    interfaces: Vec<&str>,
    is_interface: bool,
    is_enum: bool,
    is_public: bool,
    is_abstract: bool,
    is_final: bool,
    fields: Vec<ClassFieldInfo>,
    methods: Vec<ClassMethodInfo>,
) -> ParsedClassFile {
    let (package, simple_name) = match fqn.rsplit_once('.') {
        Some((p, s)) => (Some(p.to_string()), s.to_string()),
        None => (None, fqn.to_string()),
    };
    ParsedClassFile {
        fqn: fqn.to_string(),
        simple_name,
        package,
        type_params: Vec::new(),
        super_class: super_class.map(|s| s.to_string()),
        generic_super_class: None,
        interfaces: interfaces.into_iter().map(|s| s.to_string()).collect(),
        generic_interfaces: Vec::new(),
        is_public,
        is_final,
        is_abstract,
        is_interface,
        is_enum,
        fields,
        methods,
    }
}

fn f(name: &str, type_name: &str, is_static: bool) -> ClassFieldInfo {
    ClassFieldInfo {
        name: name.to_string(),
        type_name: type_name.to_string(),
        generic_type: None,
        descriptor: String::new(),
        is_public: true,
        is_protected: false,
        is_private: false,
        is_static,
    }
}

fn m(name: &str, params: Vec<&str>, ret: &str, is_static: bool) -> ClassMethodInfo {
    ClassMethodInfo {
        name: name.to_string(),
        type_params: Vec::new(),
        param_types: params.into_iter().map(|s| s.to_string()).collect(),
        generic_param_types: Vec::new(),
        return_type: ret.to_string(),
        generic_return_type: None,
        descriptor: String::new(),
        is_public: true,
        is_protected: false,
        is_private: false,
        is_static,
        is_varargs: false,
    }
}

fn mg(
    name: &str,
    params: Vec<&str>,
    generic_params: Vec<GenericType>,
    ret: &str,
    generic_ret: Option<GenericType>,
    is_static: bool,
) -> ClassMethodInfo {
    ClassMethodInfo {
        name: name.to_string(),
        type_params: Vec::new(),
        param_types: params.into_iter().map(|s| s.to_string()).collect(),
        generic_param_types: generic_params,
        return_type: ret.to_string(),
        generic_return_type: generic_ret,
        descriptor: String::new(),
        is_public: true,
        is_protected: false,
        is_private: false,
        is_static,
        is_varargs: false,
    }
}

fn tp(name: &str) -> TypeParamDecl {
    TypeParamDecl {
        name: name.to_string(),
        bounds: Vec::new(),
    }
}

fn tv(name: &str) -> GenericType {
    GenericType::TypeVariable(name.to_string())
}

fn prim(name: &str) -> GenericType {
    GenericType::Primitive(name.to_string())
}

fn gcls(fqn: &str, type_args: Vec<TypeArgument>) -> GenericType {
    GenericType::Class {
        fqn: fqn.to_string(),
        type_args,
        outer: None,
    }
}
