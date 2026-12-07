use tower_lsp::lsp_types::{
    Hover, HoverContents, Location, MarkupContent, MarkupKind, Position, Range, SymbolKind, Url,
};
use tree_sitter::{Node, Tree};

use crate::classfile::{GenericType, TypeArgument, TypeParamDecl};
use crate::line_index::LineIndex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymbolDefKind {
    Package,
    Import,
    Class,
    Interface,
    Enum,
    EnumConstant,
    Record,
    Method,
    Constructor,
    Field,
    Parameter,
    LocalVariable,
}

impl SymbolDefKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Import => "import",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Enum => "enum",
            Self::EnumConstant => "enum constant",
            Self::Record => "record",
            Self::Method => "method",
            Self::Constructor => "constructor",
            Self::Field => "field",
            Self::Parameter => "parameter",
            Self::LocalVariable => "local variable",
        }
    }

    pub fn to_lsp_symbol_kind(&self) -> SymbolKind {
        match self {
            Self::Package => SymbolKind::PACKAGE,
            Self::Import => SymbolKind::NAMESPACE,
            Self::Class => SymbolKind::CLASS,
            Self::Interface => SymbolKind::INTERFACE,
            Self::Enum => SymbolKind::ENUM,
            Self::EnumConstant => SymbolKind::ENUM_MEMBER,
            Self::Record => SymbolKind::STRUCT,
            Self::Method => SymbolKind::METHOD,
            Self::Constructor => SymbolKind::CONSTRUCTOR,
            Self::Field => SymbolKind::FIELD,
            Self::Parameter | Self::LocalVariable => SymbolKind::VARIABLE,
        }
    }

    pub fn is_type_decl(&self) -> bool {
        matches!(
            self,
            Self::Class | Self::Interface | Self::Enum | Self::Record
        )
    }

    pub fn is_static_importable_member(&self) -> bool {
        matches!(
            self,
            Self::Method | Self::Field | Self::EnumConstant | Self::Class | Self::Interface | Self::Enum | Self::Record
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSpec {
    pub path: String,
    pub is_static: bool,
    pub is_wildcard: bool,
}

#[derive(Debug, Clone)]
pub struct ScopedSymbol {
    pub name: String,
    pub kind: SymbolDefKind,
    pub type_name: Option<String>,
    pub generic_type: Option<GenericType>,
    pub signature: String,
    pub doc_comment: Option<String>,
    pub container_name: Option<String>,
    pub is_public: bool,
    pub is_protected: bool,
    pub is_private: bool,
    pub is_static: bool,
    pub is_varargs: bool,
    pub supertypes: Vec<String>,
    pub type_params: Vec<TypeParamDecl>,
    pub param_types: Vec<String>,
    pub generic_param_types: Vec<GenericType>,
    pub selection_range: Range,
    pub selection_start_byte: usize,
    pub selection_end_byte: usize,
    pub scope_start_byte: usize,
    pub scope_end_byte: usize,
}

#[derive(Debug, Clone, Default)]
pub struct FileSymbolModel {
    pub package: Option<String>,
    pub imports: Vec<String>,
    pub import_specs: Vec<ImportSpec>,
    pub symbols: Vec<ScopedSymbol>,
}

pub fn build_file_symbol_model(
    tree: &Tree,
    source: &str,
    line_index: &LineIndex,
) -> FileSymbolModel {
    let mut model = FileSymbolModel::default();
    let root = tree.root_node();
    let file_end = root.end_byte();
    collect_node(root, source, line_index, 0, file_end, None, &mut model);
    model
}

fn collect_node(
    node: Node,
    source: &str,
    line_index: &LineIndex,
    scope_start: usize,
    scope_end: usize,
    container: Option<&str>,
    model: &mut FileSymbolModel,
) {
    match node.kind() {
        "package_declaration" => {
            if let Some(pkg) = extract_ast_qualified_name(node, source) {
                model.package = Some(pkg.clone());
                model.symbols.push(ScopedSymbol {
                    name: pkg.clone(),
                    kind: SymbolDefKind::Package,
                    type_name: None,
                    generic_type: None,
                    signature: format!("package {pkg}"),
                    doc_comment: None,
                    container_name: None,
                    is_public: false,
                    is_protected: false,
                    is_private: false,
                    is_static: false,
                    is_varargs: false,
                    supertypes: Vec::new(),
                    type_params: Vec::new(),
                    param_types: Vec::new(),
                    generic_param_types: Vec::new(),
                    selection_range: line_index.node_to_lsp_range(
                        source,
                        node.start_position(),
                        node.end_position(),
                    ),
                    selection_start_byte: node.start_byte(),
                    selection_end_byte: node.end_byte(),
                    scope_start_byte: 0,
                    scope_end_byte: scope_end,
                });
            }
            return;
        }
        "import_declaration" => {
            let mut is_static = false;
            let mut is_wildcard = false;
            let mut base_name: Option<String> = None;
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                match child.kind() {
                    "static" => is_static = true,
                    "asterisk" => is_wildcard = true,
                    "scoped_identifier" | "identifier" => {
                        base_name = Some(extract_ast_qualified_name(child, source).unwrap_or_else(|| node_text(child, source)));
                    }
                    _ => {}
                }
            }
            if let Some(mut imp) = base_name {
                if is_wildcard && !imp.ends_with(".*") {
                    imp.push_str(".*");
                }
                model.imports.push(imp.clone());
                model.import_specs.push(ImportSpec {
                    path: imp.clone(),
                    is_static,
                    is_wildcard,
                });
                let sig = if is_static {
                    format!("import static {imp}")
                } else {
                    format!("import {imp}")
                };
                if let Some(short_name) = imp.rsplit('.').next() {
                    if short_name != "*" {
                        model.symbols.push(ScopedSymbol {
                            name: short_name.to_string(),
                            kind: SymbolDefKind::Import,
                            type_name: Some(imp.clone()),
                            generic_type: None,
                            signature: sig,
                            doc_comment: None,
                            container_name: None,
                            is_public: false,
                            is_protected: false,
                            is_private: false,
                            is_static: false,
                            is_varargs: false,
                            supertypes: Vec::new(),
                            type_params: Vec::new(),
                            param_types: Vec::new(),
                            generic_param_types: Vec::new(),
                            selection_range: line_index.node_to_lsp_range(
                                source,
                                node.start_position(),
                                node.end_position(),
                            ),
                            selection_start_byte: node.start_byte(),
                            selection_end_byte: node.end_byte(),
                            scope_start_byte: 0,
                            scope_end_byte: scope_end,
                        });
                    }
                }
            }
            return;
        }
        "class_declaration"
        | "interface_declaration"
        | "enum_declaration"
        | "record_declaration" => {
            let kind = match node.kind() {
                "class_declaration" => SymbolDefKind::Class,
                "interface_declaration" => SymbolDefKind::Interface,
                "enum_declaration" => SymbolDefKind::Enum,
                _ => SymbolDefKind::Record,
            };
            let doc_comment = extract_leading_javadoc(node, source);
            let (is_public, is_protected, is_private, is_static) = extract_modifiers(node);
            let supertypes = extract_supertypes(node, source);
            let type_params = extract_type_parameters(node, source);
            let mut next_container = container.map(|s| s.to_string());
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                next_container = Some(match container {
                    Some(parent) => format!("{parent}.{name}"),
                    None => name.clone(),
                });
                let sig = if type_params.is_empty() {
                    format!("{} {}", kind.label(), name)
                } else {
                    let tps: Vec<String> = type_params.iter().map(ToString::to_string).collect();
                    format!("{} {}<{}>", kind.label(), name, tps.join(", "))
                };
                model.symbols.push(ScopedSymbol {
                    name: name.clone(),
                    kind: kind.clone(),
                    type_name: Some(name.clone()),
                    generic_type: None,
                    signature: sig,
                    doc_comment,
                    container_name: container.map(|s| s.to_string()),
                    is_public,
                    is_protected,
                    is_private,
                    is_static,
                    is_varargs: false,
                    supertypes,
                    type_params,
                    param_types: Vec::new(),
                    generic_param_types: Vec::new(),
                    selection_range: line_index.node_to_lsp_range(
                        source,
                        name_node.start_position(),
                        name_node.end_position(),
                    ),
                    selection_start_byte: name_node.start_byte(),
                    selection_end_byte: name_node.end_byte(),
                    scope_start_byte: scope_start,
                    scope_end_byte: scope_end,
                });
            }
            // Extract record components (e.g., `record Point(int x, int y)`) as fields
            if node.kind() == "record_declaration" {
                if let Some(params) = node.child_by_field_name("parameters") {
                    let body_end = node
                        .child_by_field_name("body")
                        .map(|b| b.end_byte())
                        .unwrap_or(node.end_byte());
                    let mut cursor = params.walk();
                    for child in params.children(&mut cursor) {
                        if child.kind() == "formal_parameter" {
                            let ty = child.child_by_field_name("type").map(|n| node_text(n, source));
                            if let Some(id) = child.child_by_field_name("name") {
                                let name = node_text(id, source);
                                let sig = match &ty {
                                    Some(t) => format!("{t} {name}"),
                                    None => name.clone(),
                                };
                                let generic_ty = ty.as_deref().and_then(parse_source_generic_type);
                                model.symbols.push(ScopedSymbol {
                                    name,
                                    kind: SymbolDefKind::Field,
                                    type_name: ty,
                                    generic_type: generic_ty,
                                    signature: sig,
                                    doc_comment: None,
                                    container_name: next_container.clone(),
                                    is_public: false,
                                    is_protected: false,
                                    is_private: false,
                                    is_static: false,
                                    is_varargs: false,
                                    supertypes: Vec::new(),
                                    type_params: Vec::new(),
                                    param_types: Vec::new(),
                                    generic_param_types: Vec::new(),
                                    selection_range: line_index.node_to_lsp_range(
                                        source,
                                        id.start_position(),
                                        id.end_position(),
                                    ),
                                    selection_start_byte: id.start_byte(),
                                    selection_end_byte: id.end_byte(),
                                    scope_start_byte: node.start_byte(),
                                    scope_end_byte: body_end,
                                });
                            }
                        }
                    }
                }
            }
            if let Some(body) = node.child_by_field_name("body") {
                let b_start = body.start_byte();
                let b_end = body.end_byte();
                let mut cursor = body.walk();
                for child in body.children(&mut cursor) {
                    collect_node(
                        child,
                        source,
                        line_index,
                        b_start,
                        b_end,
                        next_container.as_deref(),
                        model,
                    );
                }
            }
            return;
        }
        "enum_constant" => {
            let doc_comment = extract_leading_javadoc(node, source);
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let sig = match container {
                    Some(c) => format!("{c}.{name}"),
                    None => name.clone(),
                };
                model.symbols.push(ScopedSymbol {
                    name,
                    kind: SymbolDefKind::EnumConstant,
                    type_name: container.map(|s| s.to_string()),
                    generic_type: container.and_then(parse_source_generic_type),
                    signature: sig,
                    doc_comment,
                    container_name: container.map(|s| s.to_string()),
                    is_public: true,
                    is_protected: false,
                    is_private: false,
                    is_static: true,
                    is_varargs: false,
                    supertypes: Vec::new(),
                    type_params: Vec::new(),
                    param_types: Vec::new(),
                    generic_param_types: Vec::new(),
                    selection_range: line_index.node_to_lsp_range(
                        source,
                        name_node.start_position(),
                        name_node.end_position(),
                    ),
                    selection_start_byte: name_node.start_byte(),
                    selection_end_byte: name_node.end_byte(),
                    scope_start_byte: scope_start,
                    scope_end_byte: scope_end,
                });
            }
            return;
        }
        "method_declaration" | "constructor_declaration" | "compact_constructor_declaration" => {
            let kind = if node.kind() == "method_declaration" {
                SymbolDefKind::Method
            } else {
                SymbolDefKind::Constructor
            };
            let doc_comment = extract_leading_javadoc(node, source);
            let (is_public, is_protected, is_private, is_static) = extract_modifiers(node);
            let type_params = extract_type_parameters(node, source);
            let ret_type = node.child_by_field_name("type").map(|n| node_text(n, source));
            let params_node = node.child_by_field_name("parameters");
            let params_text = params_node
                .map(|n| node_text(n, source))
                .unwrap_or_else(|| "()".to_string());
            let param_types = params_node
                .map(|n| extract_param_types(n, source))
                .unwrap_or_default();
            let generic_param_types = params_node
                .map(|n| extract_generic_param_types(n, source))
                .unwrap_or_default();
            let generic_ret_type = ret_type.as_deref().and_then(parse_source_generic_type);
            let is_varargs = params_node.is_some_and(has_spread_parameter);
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let tp_prefix = if type_params.is_empty() {
                    String::new()
                } else {
                    let tps: Vec<String> = type_params.iter().map(ToString::to_string).collect();
                    format!("<{}> ", tps.join(", "))
                };
                let sig = match &ret_type {
                    Some(rt) => format!("{tp_prefix}{rt} {name}{params_text}"),
                    None => format!("{tp_prefix}{name}{params_text}"),
                };
                model.symbols.push(ScopedSymbol {
                    name,
                    kind,
                    type_name: ret_type,
                    generic_type: generic_ret_type,
                    signature: sig,
                    doc_comment,
                    container_name: container.map(|s| s.to_string()),
                    is_public,
                    is_protected,
                    is_private,
                    is_static,
                    is_varargs,
                    supertypes: Vec::new(),
                    type_params,
                    param_types,
                    generic_param_types,
                    selection_range: line_index.node_to_lsp_range(
                        source,
                        name_node.start_position(),
                        name_node.end_position(),
                    ),
                    selection_start_byte: name_node.start_byte(),
                    selection_end_byte: name_node.end_byte(),
                    scope_start_byte: scope_start,
                    scope_end_byte: scope_end,
                });
            }
            let m_start = node.start_byte();
            let m_end = node.end_byte();
            if let Some(params) = node.child_by_field_name("parameters") {
                let mut cursor = params.walk();
                for child in params.children(&mut cursor) {
                    collect_node(child, source, line_index, m_start, m_end, container, model);
                }
            }
            if let Some(body) = node.child_by_field_name("body") {
                collect_node(body, source, line_index, m_start, m_end, container, model);
            }
            return;
        }
        "lambda_expression" => {
            let l_start = node.start_byte();
            let l_end = node.end_byte();
            if let Some(params) = node.child_by_field_name("parameters") {
                match params.kind() {
                    "identifier" => {
                        let name = node_text(params, source);
                        model.symbols.push(ScopedSymbol {
                            name: name.clone(),
                            kind: SymbolDefKind::Parameter,
                            type_name: None,
                            generic_type: None,
                            signature: name,
                            doc_comment: None,
                            container_name: container.map(|s| s.to_string()),
                            is_public: false,
                            is_protected: false,
                            is_private: false,
                            is_static: false,
                            is_varargs: false,
                            supertypes: Vec::new(),
                            type_params: Vec::new(),
                            param_types: Vec::new(),
                            generic_param_types: Vec::new(),
                            selection_range: line_index.node_to_lsp_range(
                                source,
                                params.start_position(),
                                params.end_position(),
                            ),
                            selection_start_byte: params.start_byte(),
                            selection_end_byte: params.end_byte(),
                            scope_start_byte: l_start,
                            scope_end_byte: l_end,
                        });
                    }
                    "inferred_parameters" => {
                        let mut cursor = params.walk();
                        for child in params.children(&mut cursor) {
                            if child.kind() == "identifier" {
                                let name = node_text(child, source);
                                model.symbols.push(ScopedSymbol {
                                    name: name.clone(),
                                    kind: SymbolDefKind::Parameter,
                                    type_name: None,
                                    generic_type: None,
                                    signature: name,
                                    doc_comment: None,
                                    container_name: container.map(|s| s.to_string()),
                                    is_public: false,
                                    is_protected: false,
                                    is_private: false,
                                    is_static: false,
                                    is_varargs: false,
                                    supertypes: Vec::new(),
                                    type_params: Vec::new(),
                                    param_types: Vec::new(),
                                    generic_param_types: Vec::new(),
                                    selection_range: line_index.node_to_lsp_range(
                                        source,
                                        child.start_position(),
                                        child.end_position(),
                                    ),
                                    selection_start_byte: child.start_byte(),
                                    selection_end_byte: child.end_byte(),
                                    scope_start_byte: l_start,
                                    scope_end_byte: l_end,
                                });
                            }
                        }
                    }
                    _ => {
                        collect_node(params, source, line_index, l_start, l_end, container, model);
                    }
                }
            }
            if let Some(body) = node.child_by_field_name("body") {
                collect_node(body, source, line_index, l_start, l_end, container, model);
            }
            return;
        }
        "formal_parameter" | "spread_parameter" | "catch_formal_parameter" => {
            let ty = node.child_by_field_name("type").map(|n| node_text(n, source));
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let sig = match &ty {
                    Some(t) => format!("{t} {name}"),
                    None => name.clone(),
                };
                let generic_ty = ty.as_deref().and_then(parse_source_generic_type);
                model.symbols.push(ScopedSymbol {
                    name,
                    kind: SymbolDefKind::Parameter,
                    type_name: ty,
                    generic_type: generic_ty,
                    signature: sig,
                    doc_comment: None,
                    container_name: container.map(|s| s.to_string()),
                    is_public: false,
                    is_protected: false,
                    is_private: false,
                    is_static: false,
                    is_varargs: false,
                    supertypes: Vec::new(),
                    type_params: Vec::new(),
                    param_types: Vec::new(),
                    generic_param_types: Vec::new(),
                    selection_range: line_index.node_to_lsp_range(
                        source,
                        name_node.start_position(),
                        name_node.end_position(),
                    ),
                    selection_start_byte: name_node.start_byte(),
                    selection_end_byte: name_node.end_byte(),
                    scope_start_byte: scope_start,
                    scope_end_byte: scope_end,
                });
            }
            return;
        }
        "resource" => {
            let ty = node.child_by_field_name("type").map(|n| node_text(n, source));
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let sig = match &ty {
                    Some(t) => format!("{t} {name}"),
                    None => name.clone(),
                };
                let generic_ty = ty.as_deref().and_then(parse_source_generic_type);
                model.symbols.push(ScopedSymbol {
                    name,
                    kind: SymbolDefKind::LocalVariable,
                    type_name: ty,
                    generic_type: generic_ty,
                    signature: sig,
                    doc_comment: None,
                    container_name: container.map(|s| s.to_string()),
                    is_public: false,
                    is_protected: false,
                    is_private: false,
                    is_static: false,
                    is_varargs: false,
                    supertypes: Vec::new(),
                    type_params: Vec::new(),
                    param_types: Vec::new(),
                    generic_param_types: Vec::new(),
                    selection_range: line_index.node_to_lsp_range(
                        source,
                        name_node.start_position(),
                        name_node.end_position(),
                    ),
                    selection_start_byte: name_node.start_byte(),
                    selection_end_byte: name_node.end_byte(),
                    scope_start_byte: name_node.start_byte(),
                    scope_end_byte: scope_end,
                });
            }
            return;
        }
        "field_declaration" | "local_variable_declaration" => {
            let is_field = node.kind() == "field_declaration";
            let kind = if is_field {
                SymbolDefKind::Field
            } else {
                SymbolDefKind::LocalVariable
            };
            let doc_comment = if is_field {
                extract_leading_javadoc(node, source)
            } else {
                None
            };
            let (is_public, is_protected, is_private, is_static) = if is_field {
                extract_modifiers(node)
            } else {
                (false, false, false, false)
            };
            let ty = node.child_by_field_name("type").map(|n| node_text(n, source));
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "variable_declarator" {
                    if let Some(id) = child.child_by_field_name("name") {
                        let name = node_text(id, source);
                        let sig = match &ty {
                            Some(t) => format!("{t} {name}"),
                            None => name.clone(),
                        };
                        let decl_start = if is_field {
                            scope_start
                        } else {
                            id.start_byte()
                        };
                        model.symbols.push(ScopedSymbol {
                            name,
                            kind: kind.clone(),
                            type_name: ty.clone(),
                            generic_type: ty.as_deref().and_then(parse_source_generic_type),
                            signature: sig,
                            doc_comment: doc_comment.clone(),
                            container_name: container.map(|s| s.to_string()),
                            is_public,
                            is_protected,
                            is_private,
                            is_static,
                            is_varargs: false,
                            supertypes: Vec::new(),
                            type_params: Vec::new(),
                            param_types: Vec::new(),
                            generic_param_types: Vec::new(),
                            selection_range: line_index.node_to_lsp_range(
                                source,
                                id.start_position(),
                                id.end_position(),
                            ),
                            selection_start_byte: id.start_byte(),
                            selection_end_byte: id.end_byte(),
                            scope_start_byte: decl_start,
                            scope_end_byte: scope_end,
                        });
                    }
                }
            }
            return;
        }
        "enhanced_for_statement" => {
            let b_start = node.start_byte();
            let b_end = node.end_byte();
            let ty = node.child_by_field_name("type").map(|n| node_text(n, source));
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source);
                let sig = match &ty {
                    Some(t) => format!("{t} {name}"),
                    None => name.clone(),
                };
                let generic_ty = ty.as_deref().and_then(parse_source_generic_type);
                model.symbols.push(ScopedSymbol {
                    name,
                    kind: SymbolDefKind::LocalVariable,
                    type_name: ty,
                    generic_type: generic_ty,
                    signature: sig,
                    doc_comment: None,
                    container_name: container.map(|s| s.to_string()),
                    is_public: false,
                    is_protected: false,
                    is_private: false,
                    is_static: false,
                    is_varargs: false,
                    supertypes: Vec::new(),
                    type_params: Vec::new(),
                    param_types: Vec::new(),
                    generic_param_types: Vec::new(),
                    selection_range: line_index.node_to_lsp_range(
                        source,
                        name_node.start_position(),
                        name_node.end_position(),
                    ),
                    selection_start_byte: name_node.start_byte(),
                    selection_end_byte: name_node.end_byte(),
                    scope_start_byte: name_node.start_byte(),
                    scope_end_byte: b_end,
                });
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                collect_node(child, source, line_index, b_start, b_end, container, model);
            }
            return;
        }
        "try_with_resources_statement" => {
            let try_body = node.child_by_field_name("body");
            let try_end = try_body.map(|b| b.end_byte()).unwrap_or(node.end_byte());
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "resource_specification" {
                    collect_node(
                        child,
                        source,
                        line_index,
                        child.start_byte(),
                        try_end,
                        container,
                        model,
                    );
                } else {
                    collect_node(
                        child,
                        source,
                        line_index,
                        scope_start,
                        scope_end,
                        container,
                        model,
                    );
                }
            }
            return;
        }
        "block" | "for_statement" | "catch_clause" | "finally_clause" => {
            let b_start = node.start_byte();
            let b_end = node.end_byte();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                collect_node(child, source, line_index, b_start, b_end, container, model);
            }
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_node(
            child,
            source,
            line_index,
            scope_start,
            scope_end,
            container,
            model,
        );
    }
}

fn extract_leading_javadoc(node: Node, source: &str) -> Option<String> {
    let mut prev = node.prev_sibling();
    while let Some(p) = prev {
        match p.kind() {
            "block_comment" => {
                let raw = node_text(p, source);
                if raw.starts_with("/**") {
                    return Some(clean_javadoc(&raw));
                }
                return None;
            }
            "line_comment" | "modifiers" | "marker_annotation" | "annotation" => {
                prev = p.prev_sibling();
            }
            _ => break,
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "modifiers" {
            let mut m_prev = child.prev_sibling();
            while let Some(p) = m_prev {
                if p.kind() == "block_comment" {
                    let raw = node_text(p, source);
                    if raw.starts_with("/**") {
                        return Some(clean_javadoc(&raw));
                    }
                }
                m_prev = p.prev_sibling();
            }
        }
    }

    None
}

fn clean_javadoc(raw: &str) -> String {
    let trimmed = raw
        .trim_start_matches("/**")
        .trim_end_matches("*/")
        .trim();
    trimmed
        .lines()
        .map(|line| line.trim().trim_start_matches('*').trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_ast_qualified_name(node: Node, source: &str) -> Option<String> {
    match node.kind() {
        "identifier" => {
            let s = node_text(node, source);
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
        "scoped_identifier" => {
            let scope = node
                .child_by_field_name("scope")
                .and_then(|n| extract_ast_qualified_name(n, source));
            let name = node
                .child_by_field_name("name")
                .and_then(|n| extract_ast_qualified_name(n, source));
            match (scope, name) {
                (Some(s), Some(n)) => Some(format!("{s}.{n}")),
                (None, Some(n)) => Some(n),
                (Some(s), None) => Some(s),
                (None, None) => None,
            }
        }
        "package_declaration" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "scoped_identifier" || child.kind() == "identifier" {
                    return extract_ast_qualified_name(child, source);
                }
            }
            None
        }
        _ => None,
    }
}

fn node_text(node: Node, source: &str) -> String {
    node.utf8_text(source.as_bytes())
        .unwrap_or("")
        .trim()
        .to_string()
}

pub fn identifier_at_position(
    tree: &Tree,
    source: &str,
    line_index: &LineIndex,
    pos: Position,
) -> Option<String> {
    let (byte_offset, _) = line_index.lsp_position_to_offset_and_point(source, pos);
    let root = tree.root_node();
    let leaf = root
        .descendant_for_byte_range(byte_offset, byte_offset)
        .or_else(|| {
            if byte_offset > 0 {
                root.descendant_for_byte_range(byte_offset - 1, byte_offset - 1)
            } else {
                None
            }
        })?;

    if leaf.kind() != "identifier" && leaf.kind() != "type_identifier" {
        return None;
    }

    let name = node_text(leaf, source);
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

pub fn resolve_local_symbol_at_position<'a>(
    tree: &Tree,
    source: &str,
    line_index: &LineIndex,
    model: &'a FileSymbolModel,
    pos: Position,
) -> Option<&'a ScopedSymbol> {
    let (byte_offset, _) = line_index.lsp_position_to_offset_and_point(source, pos);
    let target_name = identifier_at_position(tree, source, line_index, pos)?;

    if let Some(exact) = model.symbols.iter().find(|s| {
        s.kind != SymbolDefKind::Import
            && s.name == target_name
            && byte_offset >= s.selection_start_byte
            && byte_offset <= s.selection_end_byte
    }) {
        return Some(exact);
    }

    model
        .symbols
        .iter()
        .filter(|s| {
            s.kind != SymbolDefKind::Import
                && s.name == target_name
                && byte_offset >= s.scope_start_byte
                && byte_offset <= s.scope_end_byte
        })
        .min_by_key(|s| {
            (
                s.scope_end_byte.saturating_sub(s.scope_start_byte),
                std::cmp::Reverse(s.selection_start_byte),
            )
        })
}

pub fn format_hover(sym: &ScopedSymbol, package: Option<&str>) -> Hover {
    let pkg_line = package
        .map(|p| format!("\n\nPackage: `{p}`"))
        .unwrap_or_default();

    let doc_section = sym
        .doc_comment
        .as_ref()
        .map(|d| format!("\n\n{d}"))
        .unwrap_or_default();

    let markdown = format!(
        "```java\n{}\n```\n*{}*{}{}",
        sym.signature,
        sym.kind.label(),
        pkg_line,
        doc_section
    );

    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: markdown,
        }),
        range: None,
    }
}

pub fn goto_definition(
    uri: &Url,
    tree: &Tree,
    source: &str,
    line_index: &LineIndex,
    model: &FileSymbolModel,
    pos: Position,
) -> Option<Location> {
    let sym = resolve_local_symbol_at_position(tree, source, line_index, model, pos)?;
    Some(Location {
        uri: uri.clone(),
        range: sym.selection_range,
    })
}

pub fn hover_info(
    tree: &Tree,
    source: &str,
    line_index: &LineIndex,
    model: &FileSymbolModel,
    pos: Position,
) -> Option<Hover> {
    let sym = resolve_local_symbol_at_position(tree, source, line_index, model, pos)?;
    Some(format_hover(sym, model.package.as_deref()))
}

fn extract_modifiers(node: Node) -> (bool, bool, bool, bool) {
    let mut is_public = false;
    let mut is_protected = false;
    let mut is_private = false;
    let mut is_static = false;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "modifiers" {
            let mut mod_cursor = child.walk();
            for m in child.children(&mut mod_cursor) {
                match m.kind() {
                    "public" => is_public = true,
                    "protected" => is_protected = true,
                    "private" => is_private = true,
                    "static" => is_static = true,
                    _ => {}
                }
            }
        }
    }
    (is_public, is_protected, is_private, is_static)
}

fn extract_supertypes(node: Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "superclass" | "super_interfaces" | "extends_interfaces" => {
                collect_type_names(child, source, &mut out);
            }
            _ => {}
        }
    }
    out
}

fn collect_type_names(node: Node, source: &str, out: &mut Vec<String>) {
    match node.kind() {
        "type_identifier" | "scoped_type_identifier" => {
            let raw = node_text(node, source);
            let clean = raw.split('<').next().unwrap_or(&raw).trim();
            if !clean.is_empty() && !out.contains(&clean.to_string()) {
                out.push(clean.to_string());
            }
        }
        "generic_type" => {
            if let Some(first) = node.named_child(0) {
                collect_type_names(first, source, out);
            }
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                collect_type_names(child, source, out);
            }
        }
    }
}


fn has_spread_parameter(params_node: Node) -> bool {
    let mut cursor = params_node.walk();
    for c in params_node.children(&mut cursor) {
        if c.kind() == "spread_parameter" {
            return true;
        }
    }
    false
}

fn extract_param_types(params_node: Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = params_node.walk();
    for child in params_node.children(&mut cursor) {
        match child.kind() {
            "formal_parameter" => {
                if let Some(ty_node) = child.child_by_field_name("type") {
                    let mut ty = normalize_type_for_signature(&node_text(ty_node, source));
                    if let Some(dims) = child.child_by_field_name("dimensions") {
                        ty.push_str(&node_text(dims, source).replace(' ', ""));
                    }
                    out.push(ty);
                }
            }
            "spread_parameter" => {
                let mut ty = String::new();
                let mut sc = child.walk();
                for sub in child.children(&mut sc) {
                    if sub.kind().ends_with("type")
                        || sub.kind() == "type_identifier"
                        || sub.kind() == "scoped_type_identifier"
                        || sub.kind() == "integral_type"
                        || sub.kind() == "floating_point_type"
                        || sub.kind() == "boolean_type"
                        || sub.kind() == "array_type"
                        || sub.kind() == "generic_type"
                    {
                        ty = normalize_type_for_signature(&node_text(sub, source));
                        break;
                    }
                }
                if !ty.is_empty() {
                    ty.push_str("[]");
                    out.push(ty);
                }
            }
            _ => {}
        }
    }
    out
}


fn extract_generic_param_types(params_node: Node, source: &str) -> Vec<GenericType> {
    let mut out = Vec::new();
    let mut cursor = params_node.walk();
    for child in params_node.children(&mut cursor) {
        match child.kind() {
            "formal_parameter" => {
                if let Some(ty_node) = child.child_by_field_name("type") {
                    if let Some(mut gt) = parse_source_generic_type(&node_text(ty_node, source)) {
                        if let Some(dims) = child.child_by_field_name("dimensions") {
                            let dim_text = node_text(dims, source).replace(' ', "");
                            let pairs = dim_text.matches("[]").count();
                            for _ in 0..pairs {
                                gt = GenericType::Array(Box::new(gt));
                            }
                        }
                        out.push(gt);
                    }
                }
            }
            "spread_parameter" => {
                let mut sc = child.walk();
                for sub in child.children(&mut sc) {
                    if sub.kind().ends_with("type")
                        || sub.kind() == "type_identifier"
                        || sub.kind() == "scoped_type_identifier"
                        || sub.kind() == "integral_type"
                        || sub.kind() == "floating_point_type"
                        || sub.kind() == "boolean_type"
                        || sub.kind() == "array_type"
                        || sub.kind() == "generic_type"
                    {
                        if let Some(gt) = parse_source_generic_type(&node_text(sub, source)) {
                            out.push(GenericType::Array(Box::new(gt)));
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn normalize_type_for_signature(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 && !ch.is_whitespace() => out.push(ch),
            _ => {}
        }
    }
    out
}

fn extract_type_parameters(node: Node, source: &str) -> Vec<TypeParamDecl> {
    let tp_node = match node.child_by_field_name("type_parameters") {
        Some(tp) => Some(tp),
        None => {
            let mut cursor = node.walk();
            let mut found = None;
            for c in node.children(&mut cursor) {
                if c.kind() == "type_parameters" {
                    found = Some(c);
                    break;
                }
            }
            found
        }
    };
    let Some(tp_node) = tp_node else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cursor = tp_node.walk();
    for child in tp_node.children(&mut cursor) {
        if child.kind() != "type_parameter" {
            continue;
        }
        let mut name = String::new();
        let mut bounds = Vec::new();
        let mut tc = child.walk();
        for sub in child.children(&mut tc) {
            match sub.kind() {
                "type_identifier" if name.is_empty() => {
                    name = node_text(sub, source);
                }
                "type_bound" => {
                    let mut bc = sub.walk();
                    for b in sub.children(&mut bc) {
                        if matches!(
                            b.kind(),
                            "type_identifier"
                                | "scoped_type_identifier"
                                | "generic_type"
                                | "array_type"
                        ) {
                            if let Some(gt) = parse_source_generic_type(&node_text(b, source)) {
                                bounds.push(gt);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !name.is_empty() {
            out.push(TypeParamDecl { name, bounds });
        }
    }
    out
}

/// Parses a Java source-level type expression (e.g. `List<String>`, `Map<String, ? extends Number>`, `int[]`)
/// into a `GenericType`. Returns `None` on empty or malformed input.
pub fn parse_source_generic_type(raw: &str) -> Option<GenericType> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut p = SourceTypeParser {
        bytes: trimmed.as_bytes(),
        pos: 0,
        depth: 0,
    };
    let ty = p.parse_type()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return None;
    }
    Some(ty)
}

struct SourceTypeParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> SourceTypeParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn read_ident(&mut self) -> Option<String> {
        self.skip_ws();
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return None;
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()
            .map(ToString::to_string)
    }

    fn parse_type(&mut self) -> Option<GenericType> {
        self.depth += 1;
        if self.depth > 64 {
            return None;
        }
        let first = self.read_ident()?;
        self.skip_ws();
        let mut full_fqn = first;
        let first_args = if self.peek() == Some(b'<') {
            self.parse_type_args()?
        } else {
            Vec::new()
        };

        let mut current = if first_args.is_empty() && is_primitive_name(&full_fqn) {
            GenericType::Primitive(full_fqn.clone())
        } else {
            GenericType::Class {
                fqn: full_fqn.clone(),
                type_args: first_args,
                outer: None,
            }
        };

        loop {
            self.skip_ws();
            if self.peek() != Some(b'.') {
                break;
            }
            if matches!(current, GenericType::Primitive(_)) {
                return None;
            }
            self.pos += 1;
            let seg = self.read_ident()?;
            self.skip_ws();
            let seg_args = if self.peek() == Some(b'<') {
                self.parse_type_args()?
            } else {
                Vec::new()
            };
            full_fqn = format!("{full_fqn}.{seg}");
            let has_outer_args = match &current {
                GenericType::Class {
                    type_args, outer, ..
                } => !type_args.is_empty() || outer.is_some(),
                _ => false,
            };
            current = if has_outer_args {
                GenericType::Class {
                    fqn: full_fqn.clone(),
                    type_args: seg_args,
                    outer: Some(Box::new(current)),
                }
            } else {
                GenericType::Class {
                    fqn: full_fqn.clone(),
                    type_args: seg_args,
                    outer: None,
                }
            };
        }

        loop {
            self.skip_ws();
            if self.peek() != Some(b'[') {
                break;
            }
            self.pos += 1;
            self.skip_ws();
            if self.peek() != Some(b']') {
                return None;
            }
            self.pos += 1;
            current = GenericType::Array(Box::new(current));
        }

        self.depth = self.depth.saturating_sub(1);
        Some(current)
    }

    fn parse_type_args(&mut self) -> Option<Vec<TypeArgument>> {
        self.depth += 1;
        if self.depth > 64 {
            return None;
        }
        if self.peek() != Some(b'<') {
            return None;
        }
        self.pos += 1;
        let mut args = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b'>') {
                if args.is_empty() {
                    return None;
                }
                self.pos += 1;
                break;
            }
            args.push(self.parse_type_arg()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'>') => {
                    self.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        self.depth = self.depth.saturating_sub(1);
        Some(args)
    }

    fn parse_type_arg(&mut self) -> Option<TypeArgument> {
        self.skip_ws();
        if self.peek() == Some(b'?') {
            self.pos += 1;
            self.skip_ws();
            if self.consume_keyword("extends") {
                return Some(TypeArgument::Extends(self.parse_type()?));
            }
            if self.consume_keyword("super") {
                return Some(TypeArgument::Super(self.parse_type()?));
            }
            return Some(TypeArgument::Wildcard);
        }
        Some(TypeArgument::Exact(self.parse_type()?))
    }

    fn consume_keyword(&mut self, kw: &str) -> bool {
        let rest = &self.bytes[self.pos..];
        let kb = kw.as_bytes();
        if rest.len() > kb.len() && &rest[..kb.len()] == kb && rest[kb.len()].is_ascii_whitespace()
        {
            self.pos += kb.len();
            self.skip_ws();
            true
        } else {
            false
        }
    }
}

fn is_primitive_name(s: &str) -> bool {
    matches!(
        s,
        "byte" | "char" | "double" | "float" | "int" | "long" | "short" | "boolean" | "void"
    )
}
