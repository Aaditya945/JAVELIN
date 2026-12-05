use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};
use tree_sitter::{Node, Tree};

use crate::line_index::LineIndex;

pub fn collect_syntax_diagnostics(
    tree: &Tree,
    source: &str,
    line_index: &LineIndex,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    walk_errors(tree.root_node(), source, line_index, &mut diagnostics);
    diagnostics
}

fn walk_errors(node: Node, source: &str, line_index: &LineIndex, out: &mut Vec<Diagnostic>) {
    if node.is_missing() {
        let range =
            line_index.node_to_lsp_range(source, node.start_position(), node.end_position());
        let expected = node.kind();
        out.push(Diagnostic {
            range,
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("kynora-java".to_string()),
            message: format!("Syntax error: missing `{expected}`"),
            ..Default::default()
        });
        return;
    }

    if node.is_error() {
        let range =
            line_index.node_to_lsp_range(source, node.start_position(), node.end_position());
        let snippet = node
            .utf8_text(source.as_bytes())
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .trim();
        let message = if snippet.is_empty() {
            "Syntax error: unexpected token".to_string()
        } else {
            format!("Syntax error near `{snippet}`")
        };
        out.push(Diagnostic {
            range,
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("kynora-java".to_string()),
            message,
            ..Default::default()
        });
        return;
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.has_error() || child.is_error() || child.is_missing() {
            walk_errors(child, source, line_index, out);
        }
    }
}
