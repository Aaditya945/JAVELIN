use std::collections::{BTreeSet, HashSet};
use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind, Position};
use tree_sitter::{Node, Tree};

use crate::classfile::GenericType;
use crate::classpath::{ClasspathIndex, ReceiverKind};
use crate::index::SymbolIndex;
use crate::line_index::LineIndex;
use crate::scope::{FileSymbolModel, ImportSpec, SymbolDefKind};

const JAVA_KEYWORDS: &[&str] = &[
    "abstract",
    "assert",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extends",
    "final",
    "finally",
    "float",
    "for",
    "if",
    "implements",
    "import",
    "instanceof",
    "int",
    "interface",
    "long",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "record",
    "return",
    "short",
    "static",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "try",
    "var",
    "void",
    "while",
    "true",
    "false",
];

pub fn basic_completions(tree: Option<&Tree>, source: &str) -> Vec<CompletionItem> {
    let mut items = Vec::new();

    for &kw in JAVA_KEYWORDS {
        items.push(CompletionItem {
            label: kw.to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            ..Default::default()
        });
    }

    if let Some(tree) = tree {
        let mut identifiers = BTreeSet::new();
        collect_identifiers(tree.root_node(), source, &mut identifiers);
        for id in identifiers {
            items.push(CompletionItem {
                label: id,
                kind: Some(CompletionItemKind::TEXT),
                detail: Some("in-file identifier".to_string()),
                ..Default::default()
            });
        }
    }

    items
}

/// Attempts dot-receiver completion (source `SymbolIndex` takes precedence over `ClasspathIndex`),
/// falling back to `basic_completions`.
pub fn context_completions(
    tree: Option<&Tree>,
    source: &str,
    line_index: &LineIndex,
    model: &FileSymbolModel,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
    pos: Position,
) -> Vec<CompletionItem> {
    if tree.is_some() {
        let (byte_offset, _) = line_index.lsp_position_to_offset_and_point(source, pos);
        if let Some(receiver_chain) = extract_dot_receiver_before(source, byte_offset) {
            if let Some(items) = resolve_chain_completions(
                &receiver_chain,
                byte_offset,
                model,
                symbol_index,
                classpath,
            ) {
                if !items.is_empty() {
                    return items;
                }
            }
        }
    }

    basic_completions(tree, source)
}

/// UTF-8 char-boundary safe extraction of receiver chain before `.` (e.g. `name.` or `System.out.`).
fn extract_dot_receiver_before(source: &str, byte_offset: usize) -> Option<Vec<String>> {
    let clamped = byte_offset.min(source.len());
    let mut safe_offset = clamped;
    while safe_offset > 0 && !source.is_char_boundary(safe_offset) {
        safe_offset -= 1;
    }

    let prefix = source.get(..safe_offset)?;
    let trimmed = prefix.trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
    let before_dot = trimmed.strip_suffix('.')?.trim_end();

    let chain_start = before_dot
        .char_indices()
        .rev()
        .find(|&(_, ch)| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '.'))
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);

    let chain = before_dot.get(chain_start..)?;
    if chain.is_empty() {
        return None;
    }
    let parts: Vec<String> = chain
        .split('.')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

enum ResolvedType {
    Project(String, ReceiverKind),
    Classpath(String, ReceiverKind),
}

/// Evaluates Java type resolution tiers across BOTH `SymbolIndex` (source-over-binary per tier)
/// and `ClasspathIndex`:
/// 1. Direct FQN
/// 2. Explicit single-type imports (if matched in imports, never falls back to unrelated types)
/// 3. Same-package type
/// 4. `java.lang.*` fallback
/// 5. Unambiguous wildcard imports across both indexes
/// 6. Unique workspace project type fallback
fn resolve_type_cross_index(
    name: &str,
    package: Option<&str>,
    imports: &[ImportSpec],
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
    rk: ReceiverKind,
) -> Option<ResolvedType> {
    let clean = name.split('<').next().unwrap_or(name).trim();
    if clean.is_empty() {
        return None;
    }

    // 1. Direct FQN
    if clean.contains('.') {
        if symbol_index.has_project_type_fqn(clean) {
            return Some(ResolvedType::Project(clean.to_string(), rk));
        }
        if classpath.has_class(clean) {
            return Some(ResolvedType::Classpath(clean.to_string(), rk));
        }
        return None;
    }

    // 2. Explicit single-type imports across both indexes (source-over-binary for identical FQN)
    let mut matched_explicit_import = false;
    for imp in imports {
        if !imp.is_wildcard && !imp.is_static && imp.path.rsplit('.').next() == Some(clean) {
            matched_explicit_import = true;
            if symbol_index.has_project_type_fqn(&imp.path) {
                return Some(ResolvedType::Project(imp.path.clone(), rk));
            }
            if classpath.has_class(&imp.path) {
                return Some(ResolvedType::Classpath(imp.path.clone(), rk));
            }
        }
    }
    if matched_explicit_import {
        // Unresolved explicit import must not silently fall back to an unrelated type
        return None;
    }

    // 3. Same-package type across both indexes
    if let Some(pkg) = package {
        let candidate = format!("{pkg}.{clean}");
        if symbol_index.has_project_type_fqn(&candidate) {
            return Some(ResolvedType::Project(candidate, rk));
        }
        if classpath.has_class(&candidate) {
            return Some(ResolvedType::Classpath(candidate, rk));
        }
    }

    // 4. `java.lang.*` fallback across both indexes
    let jl = format!("java.lang.{clean}");
    if symbol_index.has_project_type_fqn(&jl) {
        return Some(ResolvedType::Project(jl, rk));
    }
    if classpath.has_class(&jl) {
        return Some(ResolvedType::Classpath(jl, rk));
    }

    // 5. Unambiguous wildcard imports across both indexes
    let mut wildcard_matches: Vec<(String, bool)> = Vec::new();
    for imp in imports {
        if imp.is_wildcard && !imp.is_static {
            if let Some(prefix) = imp.path.strip_suffix(".*") {
                let candidate = format!("{prefix}.{clean}");
                let in_proj = symbol_index.has_project_type_fqn(&candidate);
                let in_cp = classpath.has_class(&candidate);
                if in_proj || in_cp {
                    if let Some(existing) = wildcard_matches.iter_mut().find(|(f, _)| *f == candidate)
                    {
                        existing.1 |= in_proj;
                    } else {
                        wildcard_matches.push((candidate, in_proj));
                    }
                }
            }
        }
    }
    if wildcard_matches.len() == 1 {
        let (fqn, is_proj) = wildcard_matches.into_iter().next().unwrap();
        return Some(if is_proj {
            ResolvedType::Project(fqn, rk)
        } else {
            ResolvedType::Classpath(fqn, rk)
        });
    }
    if wildcard_matches.len() > 1 {
        return None;
    }

    // 6. Unique workspace project type fallback
    if let Some(proj_fqn) = symbol_index.unique_project_type_by_short_name(clean) {
        return Some(ResolvedType::Project(proj_fqn, rk));
    }

    None
}

struct MergedMember {
    name: String,
    kind: CompletionItemKind,
    detail: String,
    value_type: Option<String>,
    declaring_package: Option<String>,
    declaring_imports: Vec<ImportSpec>,
}

/// Collects project-source members for `fqn` and merges inherited external JDK/JAR members
/// (preserving source-over-binary precedence, private hiding, static/instance filtering,
/// override deduplication, and actual field/return types for chained completion).
fn collect_merged_project_members(
    fqn: &str,
    rk: ReceiverKind,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
) -> Vec<MergedMember> {
    let (members, external_supertypes) =
        symbol_index.members_of_project_type_with_external_supertypes(fqn, rk);
    let mut seen_fields: HashSet<String> = HashSet::new();
    let mut seen_methods: HashSet<(String, Vec<String>)> = HashSet::new();
    let mut out = Vec::new();

    for m in members {
        let kind = match m.symbol.kind {
            SymbolDefKind::Method => {
                let norm_params: Vec<String> = m
                    .symbol
                    .param_types
                    .iter()
                    .map(|p| p.rsplit('.').next().unwrap_or(p).to_string())
                    .collect();
                seen_methods.insert((m.symbol.name.clone(), norm_params));
                CompletionItemKind::METHOD
            }
            SymbolDefKind::EnumConstant => {
                seen_fields.insert(m.symbol.name.clone());
                CompletionItemKind::ENUM_MEMBER
            }
            _ => {
                seen_fields.insert(m.symbol.name.clone());
                CompletionItemKind::FIELD
            }
        };
        let (declaring_package, declaring_imports) =
            symbol_index.file_package_and_imports(m.file_id);
        out.push(MergedMember {
            name: m.symbol.name,
            kind,
            detail: m.symbol.signature,
            value_type: m.symbol.type_name,
            declaring_package,
            declaring_imports,
        });
    }

    let mut visited_ext = HashSet::new();
    for ext_ref in external_supertypes {
        if let Some(cp_fqn) = classpath.resolve_type_fqn_in_package(
            &ext_ref.name,
            ext_ref.package.as_deref(),
            &ext_ref.imports,
        ) {
            if !visited_ext.insert(cp_fqn.clone()) {
                continue;
            }
            let (ext_fields, ext_methods) = classpath.collect_inherited_members(&cp_fqn, rk);
            for f in ext_fields {
                if seen_fields.insert(f.name.clone()) {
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
                    out.push(MergedMember {
                        name: f.name,
                        kind: CompletionItemKind::FIELD,
                        detail: short_ty,
                        value_type: Some(f.type_name),
                        declaring_package: None,
                        declaring_imports: Vec::new(),
                    });
                }
            }
            for m in ext_methods {
                let norm_params: Vec<String> = m
                    .param_types
                    .iter()
                    .map(|p| p.rsplit('.').next().unwrap_or(p.as_str()).to_string())
                    .collect();
                if seen_methods.insert((m.name.clone(), norm_params.clone())) {
                    let display_params: Vec<String> = if m.generic_param_types.len()
                        == m.param_types.len()
                        && !m.generic_param_types.is_empty()
                    {
                        m.generic_param_types
                            .iter()
                            .map(GenericType::short_name)
                            .collect()
                    } else {
                        norm_params
                    };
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
                    out.push(MergedMember {
                        name: m.name.clone(),
                        kind: CompletionItemKind::METHOD,
                        detail: format!(
                            "{}({}) -> {}",
                            m.name,
                            display_params.join(", "),
                            short_ret
                        ),
                        value_type: Some(m.return_type),
                        declaring_package: None,
                        declaring_imports: Vec::new(),
                    });
                }
            }
        }
    }

    out
}

fn resolve_chain_completions(
    chain: &[String],
    byte_offset: usize,
    model: &FileSymbolModel,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
) -> Option<Vec<CompletionItem>> {
    let first = chain.first()?;
    let pkg = model.package.as_deref();

    let mut current = if let Some(sym) = model
        .symbols
        .iter()
        .filter(|s| {
            !matches!(s.kind, SymbolDefKind::Package | SymbolDefKind::Import)
                && s.name == *first
                && byte_offset >= s.scope_start_byte
                && byte_offset <= s.scope_end_byte
        })
        .min_by_key(|s| s.scope_end_byte.saturating_sub(s.scope_start_byte))
    {
        if sym.kind.is_type_decl() {
            let fqn = symbol_index
                .resolve_project_type_fqn(&sym.name, pkg, &model.import_specs)
                .unwrap_or_else(|| sym.name.clone());
            ResolvedType::Project(fqn, ReceiverKind::StaticType)
        } else {
            let raw_ty = sym.type_name.as_deref()?;
            resolve_type_cross_index(
                raw_ty,
                pkg,
                &model.import_specs,
                symbol_index,
                classpath,
                ReceiverKind::Instance,
            )?
        }
    } else {
        resolve_type_cross_index(
            first,
            pkg,
            &model.import_specs,
            symbol_index,
            classpath,
            ReceiverKind::StaticType,
        )?
    };

    for member in &chain[1..] {
        let (next_raw_ty, decl_pkg, decl_imports) = match &current {
            ResolvedType::Project(fqn, rk) => {
                let found = collect_merged_project_members(fqn, *rk, symbol_index, classpath)
                    .into_iter()
                    .find(|m| m.name == *member)?;
                let ty = found.value_type?;
                (ty, found.declaring_package, found.declaring_imports)
            }
            ResolvedType::Classpath(fqn, rk) => {
                let (fields, methods) = classpath.collect_members(fqn, *rk);
                let ty = if let Some(f) = fields.into_iter().find(|f| f.name == *member) {
                    f.type_name
                } else {
                    let m = methods.into_iter().find(|m| m.name == *member)?;
                    m.return_type
                };
                (ty, None, Vec::new())
            }
        };

        current = resolve_type_cross_index(
            &next_raw_ty,
            decl_pkg.as_deref(),
            &decl_imports,
            symbol_index,
            classpath,
            ReceiverKind::Instance,
        )?;
    }

    match current {
        ResolvedType::Project(fqn, rk) => {
            let items = collect_merged_project_members(&fqn, rk, symbol_index, classpath)
                .into_iter()
                .map(|m| CompletionItem {
                    label: m.name,
                    kind: Some(m.kind),
                    detail: Some(m.detail),
                    ..Default::default()
                })
                .collect();
            Some(items)
        }
        ResolvedType::Classpath(fqn, rk) => Some(classpath.completion_items_for_type(&fqn, rk)),
    }
}

fn collect_identifiers(node: Node, source: &str, out: &mut BTreeSet<String>) {
    if node.kind() == "identifier" || node.kind() == "type_identifier" {
        if let Ok(text) = node.utf8_text(source.as_bytes()) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.insert(trimmed.to_string());
            }
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_identifiers(child, source, out);
    }
}
