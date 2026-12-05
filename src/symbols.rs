use tower_lsp::lsp_types::{DocumentSymbol, SymbolKind};
use tree_sitter::{Node, Tree};

use crate::line_index::LineIndex;

#[allow(deprecated)]
pub fn extract_document_symbols(
    tree: &Tree,
    source: &str,
    line_index: &LineIndex,
) -> Vec<DocumentSymbol> {
    let mut symbols = Vec::new();
    let root = tree.root_node();
    let mut cursor = root.walk();

    for child in root.children(&mut cursor) {
        symbols.extend(node_to_symbols(child, source, line_index));
    }

    symbols
}

#[allow(deprecated)]
fn node_to_symbols(node: Node, source: &str, line_index: &LineIndex) -> Vec<DocumentSymbol> {
    if node.kind() == "field_declaration" {
        return extract_field_symbols(node, source, line_index);
    }

    let kind = match node.kind() {
        "package_declaration" => SymbolKind::PACKAGE,
        "class_declaration" => SymbolKind::CLASS,
        "interface_declaration" => SymbolKind::INTERFACE,
        "enum_declaration" => SymbolKind::ENUM,
        "record_declaration" => SymbolKind::STRUCT,
        "method_declaration" => SymbolKind::METHOD,
        "constructor_declaration" | "compact_constructor_declaration" => SymbolKind::CONSTRUCTOR,
        _ => return Vec::new(),
    };

    let name = extract_symbol_name(node, source).unwrap_or_else(|| "<unnamed>".to_string());
    let range = line_index.node_to_lsp_range(source, node.start_position(), node.end_position());
    let selection_range = node
        .child_by_field_name("name")
        .map(|n| line_index.node_to_lsp_range(source, n.start_position(), n.end_position()))
        .unwrap_or(range);

    let mut children = Vec::new();
    if let Some(body) = node.child_by_field_name("body") {
        let mut cursor = body.walk();
        for child in body.children(&mut cursor) {
            children.extend(node_to_symbols(child, source, line_index));
        }
    }

    vec![DocumentSymbol {
        name,
        detail: None,
        kind,
        tags: None,
        deprecated: None,
        range,
        selection_range,
        children: if children.is_empty() {
            None
        } else {
            Some(children)
        },
    }]
}

#[allow(deprecated)]
fn extract_field_symbols(node: Node, source: &str, line_index: &LineIndex) -> Vec<DocumentSymbol> {
    let mut out = Vec::new();
    let full_range =
        line_index.node_to_lsp_range(source, node.start_position(), node.end_position());
    let mut cursor = node.walk();

    for child in node.children(&mut cursor) {
        if child.kind() == "variable_declarator" {
            if let Some(id) = child.child_by_field_name("name") {
                if let Ok(name) = id.utf8_text(source.as_bytes()) {
                    let selection_range = line_index.node_to_lsp_range(
                        source,
                        id.start_position(),
                        id.end_position(),
                    );
                    out.push(DocumentSymbol {
                        name: name.to_string(),
                        detail: None,
                        kind: SymbolKind::FIELD,
                        tags: None,
                        deprecated: None,
                        range: full_range,
                        selection_range,
                        children: None,
                    });
                }
            }
        }
    }

    out
}

fn extract_symbol_name(node: Node, source: &str) -> Option<String> {
    if let Some(name_node) = node.child_by_field_name("name") {
        return name_node
            .utf8_text(source.as_bytes())
            .ok()
            .map(|s| s.to_string());
    }

    if node.kind() == "package_declaration" {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "scoped_identifier" || child.kind() == "identifier" {
                return child
                    .utf8_text(source.as_bytes())
                    .ok()
                    .map(|s| s.trim().to_string());
            }
        }
    }

    None
}
