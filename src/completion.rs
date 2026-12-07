use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind, Position};
use tree_sitter::{Node, Tree};

use crate::classfile::{ClassFieldInfo, ClassMethodInfo, GenericType};
use crate::classpath::{ClasspathIndex, ReceiverKind};
use crate::index::SymbolIndex;
use crate::line_index::LineIndex;
use crate::scope::{FileSymbolModel, ImportSpec, SymbolDefKind};

const MAX_CHAIN_DEPTH: usize = 32;
const MAX_ARG_EXPR_DEPTH: usize = 4;
const MAX_DELIM_DEPTH: usize = 64;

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
    if let Some(tree) = tree {
        let (byte_offset, _) = line_index.lsp_position_to_offset_and_point(source, pos);
        if let Some(receiver_chain) = extract_dot_receiver_before(source, byte_offset) {
            let mut cache = RequestMemberCache::default();
            if let Some(items) = resolve_chain_completions(
                &receiver_chain,
                byte_offset,
                Some(tree),
                source,
                model,
                symbol_index,
                classpath,
                &mut cache,
            ) {
                if !items.is_empty() {
                    return items;
                }
            }
            if tree.root_node().has_error() {
                let mut safe = byte_offset.min(source.len());
                while safe > 0 && !source.is_char_boundary(safe) {
                    safe -= 1;
                }
                let mut repaired = String::with_capacity(source.len() + 12);
                repaired.push_str(&source[..safe]);
                repaired.push_str("__kynora__;");
                repaired.push_str(&source[safe..]);
                if let Some(rep_tree) = crate::parser::parse_java(&repaired, None) {
                    let rep_li = LineIndex::new(&repaired);
                    let rep_model =
                        crate::scope::build_file_symbol_model(&rep_tree, &repaired, &rep_li);
                    let mut rep_cache = RequestMemberCache::default();
                    if let Some(items) = resolve_chain_completions(
                        &receiver_chain,
                        safe,
                        Some(&rep_tree),
                        &repaired,
                        &rep_model,
                        symbol_index,
                        classpath,
                        &mut rep_cache,
                    ) {
                        if !items.is_empty() {
                            return items;
                        }
                    }
                }
            }
        }
    }

    basic_completions(tree, source)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChainSegment {
    Ident(String),
    MethodCall { name: String, args: Vec<String> },
    NewObject(String),
    StringLiteral,
}

fn is_java_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{0900}'..='\u{0903}'
            | '\u{093A}'..='\u{094F}'
            | '\u{0951}'..='\u{0957}'
            | '\u{0962}'..='\u{0963}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

fn is_java_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '$' || (!ch.is_ascii() && ch.is_alphabetic())
}

fn is_java_ident_part(ch: char) -> bool {
    is_java_ident_start(ch) || ch.is_numeric() || (!ch.is_ascii() && is_java_combining_mark(ch))
}

fn is_valid_java_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    is_java_ident_start(first) && chars.all(is_java_ident_part)
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum LexState {
    Normal,
    LineComment,
    BlockComment,
    StringLit,
    TextBlock,
    InvalidTripleQuote,
    CharLit,
}

/// Checks whether `rest` starts with a JLS Â§3.10.6 text-block opening delimiter:
/// `"""` followed by zero or more horizontal whitespace chars (`' '`, `'\t'`, `'\x0C'`)
/// and a line terminator (`\n`, `\r\n`, or `\r`). Returns the byte length of the opening header.
fn text_block_opening_len(rest: &str) -> Option<usize> {
    if !rest.starts_with("\"\"\"") {
        return None;
    }
    let mut pos = 3usize;
    while pos < rest.len() {
        let b = rest.as_bytes()[pos];
        match b {
            b' ' | b'\t' | 0x0C => pos += 1,
            b'\r' => {
                if rest.as_bytes().get(pos + 1) == Some(&b'\n') {
                    return Some(pos + 2);
                }
                return Some(pos + 1);
            }
            b'\n' => return Some(pos + 1),
            _ => return None,
        }
    }
    None
}

/// Forward-scans `input` to strip `//` and `/* ... */` comments into spaces while preserving
/// ordinary string literals, Java text blocks (`"""..."""`), and char literals intact.
/// Returns `None` if `input` ends inside a comment, string, text block, or char literal.
fn sanitize_comments_if_normal_at_end(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut state = LexState::Normal;
    let mut pos = 0usize;

    while pos < input.len() {
        let rest = &input[pos..];
        let ch = rest.chars().next()?;
        let ch_len = ch.len_utf8();
        match state {
            LexState::Normal => {
                if rest.starts_with("//") {
                    out.push_str("  ");
                    pos += 2;
                    state = LexState::LineComment;
                } else if rest.starts_with("/*") {
                    out.push_str("  ");
                    pos += 2;
                    state = LexState::BlockComment;
                } else if let Some(hdr_len) = text_block_opening_len(rest) {
                    out.push_str(&rest[..hdr_len]);
                    pos += hdr_len;
                    state = LexState::TextBlock;
                } else if rest.starts_with("\"\"\"") {
                    out.push_str("   ");
                    pos += 3;
                    state = LexState::InvalidTripleQuote;
                } else if ch == '"' {
                    out.push(ch);
                    pos += ch_len;
                    state = LexState::StringLit;
                } else if ch == '\'' {
                    out.push(ch);
                    pos += ch_len;
                    state = LexState::CharLit;
                } else {
                    out.push(ch);
                    pos += ch_len;
                }
            }
            LexState::LineComment => {
                if ch == '\n' {
                    out.push('\n');
                    state = LexState::Normal;
                } else {
                    out.push(' ');
                }
                pos += ch_len;
            }
            LexState::BlockComment => {
                if rest.starts_with("*/") {
                    out.push_str("  ");
                    pos += 2;
                    state = LexState::Normal;
                } else if ch == '\n' {
                    out.push('\n');
                    pos += ch_len;
                } else {
                    out.push(' ');
                    pos += ch_len;
                }
            }
            LexState::StringLit => {
                out.push(ch);
                pos += ch_len;
                if ch == '\\' {
                    if let Some(esc) = input[pos..].chars().next() {
                        out.push(esc);
                        pos += esc.len_utf8();
                    }
                } else if ch == '"' {
                    state = LexState::Normal;
                }
            }
            LexState::TextBlock => {
                if ch == '\\' {
                    out.push(ch);
                    pos += ch_len;
                    if let Some(esc) = input[pos..].chars().next() {
                        out.push(esc);
                        pos += esc.len_utf8();
                    }
                } else if rest.starts_with("\"\"\"") {
                    out.push_str("\"\"\"");
                    pos += 3;
                    state = LexState::Normal;
                } else {
                    out.push(ch);
                    pos += ch_len;
                }
            }
            LexState::InvalidTripleQuote => {
                if ch == '\\' {
                    out.push(' ');
                    pos += ch_len;
                    if let Some(esc) = input[pos..].chars().next() {
                        out.push(if esc == '\n' { '\n' } else { ' ' });
                        pos += esc.len_utf8();
                        if esc == '\n' {
                            state = LexState::Normal;
                        }
                    }
                } else if rest.starts_with("\"\"\"") {
                    out.push_str("   ");
                    pos += 3;
                    state = LexState::Normal;
                } else if ch == '\n' {
                    // Bound malformed single-line triple-quote recovery to the current line.
                    out.push('\n');
                    pos += ch_len;
                    state = LexState::Normal;
                } else {
                    out.push(' ');
                    pos += ch_len;
                }
            }
            LexState::CharLit => {
                out.push(ch);
                pos += ch_len;
                if ch == '\\' {
                    if let Some(esc) = input[pos..].chars().next() {
                        out.push(esc);
                        pos += esc.len_utf8();
                    }
                } else if ch == '\'' {
                    state = LexState::Normal;
                }
            }
        }
    }

    if state == LexState::Normal {
        Some(out)
    } else {
        None
    }
}

fn skip_ws_back(s: &str, mut pos: usize) -> usize {
    while pos > 0 {
        let Some((idx, ch)) = s[..pos].char_indices().next_back() else {
            break;
        };
        if ch.is_whitespace() {
            pos = idx;
        } else {
            break;
        }
    }
    pos
}

fn skip_horiz_ws_back(s: &str, mut pos: usize) -> usize {
    while pos > 0 {
        let Some((idx, ch)) = s[..pos].char_indices().next_back() else {
            break;
        };
        if ch == ' ' || ch == '\t' {
            pos = idx;
        } else {
            break;
        }
    }
    pos
}

/// Scans backwards from immediately before a closing quote `"` or `'` to its matching unescaped opening quote.
fn find_matching_quote_back(s: &str, close_quote_start: usize, quote: char) -> Option<usize> {
    let mut pos = close_quote_start;
    while pos > 0 {
        let (idx, ch) = s[..pos].char_indices().next_back()?;
        if ch == quote {
            let mut backslashes = 0usize;
            let mut bpos = idx;
            while bpos > 0 {
                let (bidx, bch) = s[..bpos].char_indices().next_back()?;
                if bch == '\\' {
                    backslashes += 1;
                    bpos = bidx;
                } else {
                    break;
                }
            }
            if backslashes.is_multiple_of(2) {
                return Some(idx);
            }
        }
        pos = idx;
    }
    None
}

fn find_matching_text_block_back(s: &str, close_end: usize) -> Option<usize> {
    let mut pos = close_end.checked_sub(3)?;
    while pos >= 3 {
        if s[..pos].ends_with("\"\"\"") {
            let open_idx = pos - 3;
            let mut backslashes = 0usize;
            let mut bpos = open_idx;
            while bpos > 0 {
                let (bidx, bch) = s[..bpos].char_indices().next_back()?;
                if bch == '\\' {
                    backslashes += 1;
                    bpos = bidx;
                } else {
                    break;
                }
            }
            if backslashes.is_multiple_of(2) {
                if let Some(hdr_len) = text_block_opening_len(&s[open_idx..]) {
                    if open_idx + hdr_len <= close_end - 3 {
                        return Some(open_idx);
                    }
                }
            }
            pos = open_idx;
            continue;
        }
        let (idx, _) = s[..pos].char_indices().next_back()?;
        pos = idx;
    }
    None
}

/// Scans backwards from immediately before a closing `)` or `>` to its matching opening delimiter.
fn find_matching_delim_back(
    s: &str,
    close_delim_idx: usize,
    open: char,
    close: char,
) -> Option<usize> {
    let mut depth = 1usize;
    let mut pos = close_delim_idx;
    while pos > 0 {
        let (idx, ch) = s[..pos].char_indices().next_back()?;
        if ch == '"' && s[..idx + 1].ends_with("\"\"\"") {
            pos = find_matching_text_block_back(s, idx + 1)?;
            continue;
        }
        if ch == '"' || ch == '\'' {
            pos = find_matching_quote_back(s, idx, ch)?;
            continue;
        }
        if ch == close {
            depth += 1;
            if depth > MAX_DELIM_DEPTH {
                return None;
            }
        } else if ch == open {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
        pos = idx;
    }
    None
}

fn read_ident_back(s: &str, end: usize) -> Option<(usize, &str)> {
    let mut start = end;
    while start > 0 {
        let (idx, ch) = s[..start].char_indices().next_back()?;
        if is_java_ident_part(ch) {
            start = idx;
        } else {
            break;
        }
    }
    let ident = &s[start..end];
    if is_valid_java_ident(ident) {
        Some((start, ident))
    } else {
        None
    }
}

/// Splits top-level comma-separated argument expressions inside a method call `(...)`
/// (already comment-sanitized), respecting nested `(...)`, `[...]`, `{...}`, and literals/text blocks.
fn split_call_arguments(args_slice: &str) -> Vec<String> {
    if args_slice.trim().is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut state = LexState::Normal;
    let mut start = 0usize;
    let mut pos = 0usize;

    while pos < args_slice.len() {
        let rest = &args_slice[pos..];
        let ch = rest.chars().next().unwrap();
        let ch_len = ch.len_utf8();
        match state {
            LexState::Normal => {
                if let Some(hdr_len) = text_block_opening_len(rest) {
                    state = LexState::TextBlock;
                    pos += hdr_len;
                    continue;
                }
                if rest.starts_with("\"\"\"") {
                    state = LexState::InvalidTripleQuote;
                    pos += 3;
                    continue;
                }
                match ch {
                    '"' => state = LexState::StringLit,
                    '\'' => state = LexState::CharLit,
                    '(' => paren += 1,
                    ')' => paren = paren.saturating_sub(1),
                    '[' => bracket += 1,
                    ']' => bracket = bracket.saturating_sub(1),
                    '{' => brace += 1,
                    '}' => brace = brace.saturating_sub(1),
                    ',' if paren == 0 && bracket == 0 && brace == 0 => {
                        out.push(args_slice[start..pos].trim().to_string());
                        start = pos + 1;
                    }
                    _ => {}
                }
                pos += ch_len;
            }
            LexState::StringLit => {
                pos += ch_len;
                if ch == '\\' {
                    if let Some(esc) = args_slice[pos..].chars().next() {
                        pos += esc.len_utf8();
                    }
                } else if ch == '"' {
                    state = LexState::Normal;
                }
            }
            LexState::TextBlock => {
                if ch == '\\' {
                    pos += ch_len;
                    if let Some(esc) = args_slice[pos..].chars().next() {
                        pos += esc.len_utf8();
                    }
                } else if rest.starts_with("\"\"\"") {
                    state = LexState::Normal;
                    pos += 3;
                } else {
                    pos += ch_len;
                }
            }
            LexState::CharLit => {
                pos += ch_len;
                if ch == '\\' {
                    if let Some(esc) = args_slice[pos..].chars().next() {
                        pos += esc.len_utf8();
                    }
                } else if ch == '\'' {
                    state = LexState::Normal;
                }
            }
            LexState::InvalidTripleQuote => {
                if ch == '\\' {
                    pos += ch_len;
                    if let Some(esc) = args_slice[pos..].chars().next() {
                        pos += esc.len_utf8();
                        if esc == '\n' {
                            state = LexState::Normal;
                        }
                    }
                } else if rest.starts_with("\"\"\"") {
                    state = LexState::Normal;
                    pos += 3;
                } else if ch == '\n' {
                    state = LexState::Normal;
                    pos += ch_len;
                } else {
                    pos += ch_len;
                }
            }
            LexState::LineComment | LexState::BlockComment => {
                pos += ch_len;
            }
        }
    }
    let tail = args_slice[start..].trim();
    if !tail.is_empty() || !out.is_empty() {
        out.push(tail.to_string());
    }
    out
}

/// Attempts to parse `new pkg.Outer<A>.Inner<B>` immediately ending at `end` (before `(`).
fn try_parse_new_object_back(s: &str, end: usize) -> Option<(usize, String)> {
    let mut pos = skip_ws_back(s, end);
    let mut parts_rev: Vec<&str> = Vec::new();

    loop {
        if pos > 0 && s[..pos].ends_with('>') {
            let close_idx = pos - 1;
            pos = find_matching_delim_back(s, close_idx, '<', '>')?;
            pos = skip_ws_back(s, pos);
        }

        let (ident_start, ident) = read_ident_back(s, pos)?;
        parts_rev.push(ident);
        let before_ident = skip_ws_back(s, ident_start);
        if before_ident > 0 && s[..before_ident].ends_with('.') {
            pos = skip_ws_back(s, before_ident - 1);
        } else {
            pos = before_ident;
            break;
        }
    }

    let before_new = pos.checked_sub(3)?;
    if s.get(before_new..pos) != Some("new") {
        return None;
    }
    if before_new > 0 {
        let prev = s[..before_new].chars().next_back()?;
        if is_java_ident_part(prev) {
            return None;
        }
    }

    parts_rev.reverse();
    Some((before_new, parts_rev.join(".")))
}

/// UTF-8 char-boundary safe, comment-aware extraction of receiver chain before `.`.
fn extract_dot_receiver_before(source: &str, byte_offset: usize) -> Option<Vec<ChainSegment>> {
    let clamped = byte_offset.min(source.len());
    let mut safe_offset = clamped;
    while safe_offset > 0 && !source.is_char_boundary(safe_offset) {
        safe_offset -= 1;
    }

    let raw_prefix = source.get(..safe_offset)?;
    let sanitized = sanitize_comments_if_normal_at_end(raw_prefix)?;
    extract_dot_receiver_sanitized(&sanitized, 0)
}

fn extract_dot_receiver_sanitized(before_raw: &str, depth: usize) -> Option<Vec<ChainSegment>> {
    extract_dot_receiver_sanitized_ex(before_raw, depth, false)
}

fn extract_full_expr_chain(expr: &str) -> Option<Vec<ChainSegment>> {
    let synthetic = format!("{}.", expr.trim());
    extract_dot_receiver_sanitized_ex(&synthetic, 0, true)
}

fn extract_dot_receiver_sanitized_ex(
    before_raw: &str,
    depth: usize,
    require_full: bool,
) -> Option<Vec<ChainSegment>> {
    if depth > 16 {
        return None;
    }
    let trimmed = before_raw.trim_end_matches(is_java_ident_part);
    let before_dot = trimmed.strip_suffix('.')?;
    if before_dot.ends_with('.') {
        return None;
    }

    let mut pos = skip_ws_back(before_dot, before_dot.len());
    let mut segments_rev: Vec<ChainSegment> = Vec::new();

    while pos > 0 {
        if segments_rev.len() >= MAX_CHAIN_DEPTH {
            return None;
        }
        let last_ch = before_dot[..pos].chars().next_back()?;
        let next_pos = match last_ch {
            ')' => {
                let close_idx = pos - 1;
                let open_idx = find_matching_delim_back(before_dot, close_idx, '(', ')')?;
                let before_paren = skip_ws_back(before_dot, open_idx);

                if let Some((new_start, type_name)) =
                    try_parse_new_object_back(before_dot, before_paren)
                {
                    segments_rev.push(ChainSegment::NewObject(type_name));
                    pos = new_start;
                    break;
                } else if let Some((id_start, method_name)) =
                    read_ident_back(before_dot, before_paren)
                {
                    if matches!(
                        method_name,
                        "if" | "while" | "for" | "switch" | "catch" | "synchronized" | "return"
                    ) {
                        return None;
                    }
                    let args_slice = &before_dot[open_idx + 1..close_idx];
                    let args = split_call_arguments(args_slice);
                    segments_rev.push(ChainSegment::MethodCall {
                        name: method_name.to_string(),
                        args,
                    });
                    id_start
                } else {
                    let inner = before_dot[open_idx + 1..close_idx].trim();
                    let synthetic = format!("{inner}.");
                    let mut inner_segs =
                        extract_dot_receiver_sanitized_ex(&synthetic, depth + 1, true)?;
                    inner_segs.reverse();
                    segments_rev.extend(inner_segs);
                    pos = open_idx;
                    break;
                }
            }
            '"' => {
                let open_idx = if before_dot[..pos].ends_with("\"\"\"") {
                    find_matching_text_block_back(before_dot, pos)?
                } else {
                    let close_idx = pos - 1;
                    find_matching_quote_back(before_dot, close_idx, '"')?
                };
                segments_rev.push(ChainSegment::StringLiteral);
                pos = open_idx;
                break;
            }
            ch if is_java_ident_part(ch) => {
                let (id_start, ident) = read_ident_back(before_dot, pos)?;
                if matches!(
                    ident,
                    "return" | "throw" | "else" | "case" | "yield" | "new"
                ) {
                    break;
                }
                segments_rev.push(ChainSegment::Ident(ident.to_string()));
                id_start
            }
            _ => break,
        };

        let before_seg = skip_horiz_ws_back(before_dot, next_pos);
        if before_seg > 0 && before_dot[..before_seg].ends_with('.') {
            let dot_idx = before_seg - 1;
            if dot_idx > 0 && before_dot[..dot_idx].ends_with('.') {
                pos = before_seg;
                break;
            }
            pos = skip_ws_back(before_dot, dot_idx);
        } else {
            pos = before_seg;
            break;
        }
    }

    if require_full && skip_ws_back(before_dot, pos) != 0 {
        return None;
    }
    if segments_rev.is_empty() {
        return None;
    }
    segments_rev.reverse();
    Some(segments_rev)
}

#[derive(Clone)]
enum ResolvedType {
    Project(String, ReceiverKind),
    Classpath(String, ReceiverKind),
    LocalAst {
        decl_start: usize,
        decl_end: usize,
        rk: ReceiverKind,
    },
}

/// Evaluates Java type resolution tiers across BOTH `SymbolIndex` (source-over-binary per tier)
/// and `ClasspathIndex`.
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

#[derive(Clone)]
struct MergedMember {
    name: String,
    kind: CompletionItemKind,
    detail: String,
    value_type: Option<String>,
    param_types: Vec<String>,
    is_varargs: bool,
    local_decl_pos: Option<usize>,
    declaring_package: Option<String>,
    declaring_imports: Vec<ImportSpec>,
}

/// Request-local memoization cache for `context_completions` (never stored globally, never stale).
#[derive(Default)]
#[allow(clippy::type_complexity)]
struct RequestMemberCache {
    project_members: HashMap<(String, ReceiverKind), Arc<Vec<MergedMember>>>,
    classpath_members:
        HashMap<(String, ReceiverKind), Arc<(Vec<ClassFieldInfo>, Vec<ClassMethodInfo>)>>,
    local_members: HashMap<(usize, usize, ReceiverKind), Arc<Vec<MergedMember>>>,
}

impl RequestMemberCache {
    fn get_project_members(
        &mut self,
        fqn: &str,
        rk: ReceiverKind,
        symbol_index: &SymbolIndex,
        classpath: &ClasspathIndex,
    ) -> Arc<Vec<MergedMember>> {
        let key = (fqn.to_string(), rk);
        if let Some(cached) = self.project_members.get(&key) {
            return Arc::clone(cached);
        }
        let computed = Arc::new(collect_merged_project_members(
            fqn,
            rk,
            symbol_index,
            classpath,
        ));
        self.project_members.insert(key, Arc::clone(&computed));
        computed
    }

    fn get_classpath_members(
        &mut self,
        fqn: &str,
        rk: ReceiverKind,
        classpath: &ClasspathIndex,
    ) -> Arc<(Vec<ClassFieldInfo>, Vec<ClassMethodInfo>)> {
        let key = (fqn.to_string(), rk);
        if let Some(cached) = self.classpath_members.get(&key) {
            return Arc::clone(cached);
        }
        let computed = Arc::new(classpath.collect_inherited_members(fqn, rk));
        self.classpath_members.insert(key, Arc::clone(&computed));
        computed
    }

    #[allow(clippy::too_many_arguments)]
    fn get_local_members(
        &mut self,
        decl_start: usize,
        decl_end: usize,
        rk: ReceiverKind,
        tree: Option<&Tree>,
        source: &str,
        model: &FileSymbolModel,
        symbol_index: &SymbolIndex,
        classpath: &ClasspathIndex,
    ) -> Arc<Vec<MergedMember>> {
        let key = (decl_start, decl_end, rk);
        if let Some(cached) = self.local_members.get(&key) {
            return Arc::clone(cached);
        }
        let computed = Arc::new(collect_local_ast_members(
            decl_start,
            decl_end,
            rk,
            tree,
            source,
            model,
            symbol_index,
            classpath,
        ));
        self.local_members.insert(key, Arc::clone(&computed));
        computed
    }
}

/// Collects project-source members for `fqn` and merges inherited external JDK/JAR members.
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
            param_types: m.symbol.param_types,
            is_varargs: m.symbol.is_varargs,
            local_decl_pos: None,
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
                        param_types: Vec::new(),
                        is_varargs: false,
                        local_decl_pos: None,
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
                        param_types: m.param_types,
                        is_varargs: m.is_varargs,
                        local_decl_pos: None,
                        declaring_package: None,
                        declaring_imports: Vec::new(),
                    });
                }
            }
        }
    }

    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArgHint {
    Null,
    StringLit,
    CharLit,
    BoolLit,
    IntLit,
    LongLit,
    FloatLit,
    DoubleLit,
    ResolvedType(String),
    LocalAst { decl_start: usize, decl_end: usize },
    Unknown,
}

fn is_primitive_type_name(s: &str) -> bool {
    matches!(
        s,
        "byte" | "short" | "int" | "long" | "float" | "double" | "boolean" | "char" | "void"
    )
}

fn canonicalize_type_for_compare(
    raw: &str,
    pkg: Option<&str>,
    imports: &[ImportSpec],
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
) -> String {
    let clean = raw.split('<').next().unwrap_or(raw).trim();
    if is_primitive_type_name(clean) || clean.ends_with("[]") {
        return clean.to_string();
    }
    match resolve_type_cross_index(
        clean,
        pkg,
        imports,
        symbol_index,
        classpath,
        ReceiverKind::Instance,
    ) {
        Some(ResolvedType::Project(fqn, _)) | Some(ResolvedType::Classpath(fqn, _)) => fqn,
        Some(ResolvedType::LocalAst { .. }) | None => clean.to_string(),
    }
}

fn valid_digits_with_underscores(s: &str, pred: fn(char) -> bool) -> bool {
    if s.is_empty() {
        return false;
    }
    let Some(first) = s.chars().next() else {
        return false;
    };
    let Some(last) = s.chars().next_back() else {
        return false;
    };
    if !pred(first) || !pred(last) {
        return false;
    }
    s.chars().all(|c| pred(c) || c == '_')
}

fn is_single_string_literal(t: &str) -> bool {
    if t.starts_with("\"\"\"") {
        let Some(mut pos) = text_block_opening_len(t) else {
            return false;
        };
        while pos < t.len() {
            let rest = &t[pos..];
            let ch = rest.chars().next().unwrap();
            if ch == '\\' {
                pos += ch.len_utf8();
                let Some(esc) = t[pos..].chars().next() else {
                    return false;
                };
                pos += esc.len_utf8();
            } else if rest.starts_with("\"\"\"") {
                return pos + 3 == t.len();
            } else {
                pos += ch.len_utf8();
            }
        }
        return false;
    }
    if !t.starts_with('"') || t.len() < 2 {
        return false;
    }
    let mut pos = 1usize;
    while pos < t.len() {
        let ch = t[pos..].chars().next().unwrap();
        pos += ch.len_utf8();
        if ch == '\\' {
            let Some(esc) = t[pos..].chars().next() else {
                return false;
            };
            pos += esc.len_utf8();
        } else if ch == '\n' || ch == '\r' {
            return false;
        } else if ch == '"' {
            return pos == t.len();
        }
    }
    false
}

/// Translates JLS Â§3.3 Unicode escapes (`\uXXXX`, with one or more `u` markers when preceded by
/// an even number of backslashes) within a single character-literal candidate.
fn translate_char_unicode_escapes(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut pos = 0usize;
    let mut backslashes = 0usize;

    while pos < raw.len() {
        let rest = &raw[pos..];
        let ch = rest.chars().next()?;
        if ch == '\\' && backslashes.is_multiple_of(2) && rest[1..].starts_with('u') {
            let mut u_pos = pos + 1;
            while u_pos < raw.len() && raw.as_bytes()[u_pos] == b'u' {
                u_pos += 1;
            }
            let hex = raw.get(u_pos..u_pos + 4)?;
            if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            let code = u32::from_str_radix(hex, 16).ok()?;
            let translated = char::from_u32(code)?;
            out.push(translated);
            pos = u_pos + 4;
            backslashes = 0;
        } else {
            out.push(ch);
            pos += ch.len_utf8();
            if ch == '\\' {
                backslashes += 1;
            } else {
                backslashes = 0;
            }
        }
    }
    Some(out)
}

fn is_single_char_literal(t: &str) -> bool {
    if !t.starts_with('\'') || !t.ends_with('\'') || t.len() < 3 {
        return false;
    }
    let Some(translated) = translate_char_unicode_escapes(t) else {
        return false;
    };
    if !translated.starts_with('\'') || !translated.ends_with('\'') || translated.len() < 3 {
        return false;
    }
    let inner = &translated[1..translated.len() - 1];
    let mut chars = inner.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first == '\\' {
        let Some(esc) = chars.next() else {
            return false;
        };
        if matches!(esc, '0'..='7') {
            let rest = chars.as_str();
            return match rest.len() {
                0 => true,
                1 => rest.chars().all(|c| matches!(c, '0'..='7')),
                2 => matches!(esc, '0'..='3') && rest.chars().all(|c| matches!(c, '0'..='7')),
                _ => false,
            };
        }
        matches!(esc, 'b' | 't' | 'n' | 'f' | 'r' | 's' | '"' | '\'' | '\\')
            && chars.next().is_none()
    } else {
        first != '\'' && first != '\n' && first != '\r' && chars.next().is_none()
    }
}

fn parse_numeric_literal_hint(raw: &str) -> Option<ArgHint> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unsigned = if let Some(rest) = trimmed.strip_prefix(['+', '-']) {
        rest.trim_start()
    } else {
        trimmed
    };
    if unsigned.is_empty() {
        return None;
    }

    if let Some(hex_raw) = unsigned.strip_prefix("0x").or_else(|| unsigned.strip_prefix("0X")) {
        if let Some(p_idx) = hex_raw.find(['p', 'P']) {
            let (body_no_suf, suffix) = if let Some(b) = hex_raw.strip_suffix(['f', 'F']) {
                (b, Some('f'))
            } else if let Some(b) = hex_raw.strip_suffix(['d', 'D']) {
                (b, Some('d'))
            } else if hex_raw.ends_with(['l', 'L']) {
                return None;
            } else {
                (hex_raw, None)
            };
            if p_idx >= body_no_suf.len() {
                return None;
            }
            let sig = &body_no_suf[..p_idx];
            let exp = &body_no_suf[p_idx + 1..];
            let exp_digits = exp.strip_prefix(['+', '-']).unwrap_or(exp);
            if !valid_digits_with_underscores(exp_digits, |c| c.is_ascii_digit()) {
                return None;
            }
            if let Some(dot_idx) = sig.find('.') {
                let int_part = &sig[..dot_idx];
                let frac_part = &sig[dot_idx + 1..];
                if frac_part.contains('.') || (int_part.is_empty() && frac_part.is_empty()) {
                    return None;
                }
                if !int_part.is_empty()
                    && !valid_digits_with_underscores(int_part, |c| c.is_ascii_hexdigit())
                {
                    return None;
                }
                if !frac_part.is_empty()
                    && !valid_digits_with_underscores(frac_part, |c| c.is_ascii_hexdigit())
                {
                    return None;
                }
            } else if !valid_digits_with_underscores(sig, |c| c.is_ascii_hexdigit()) {
                return None;
            }
            return Some(if suffix == Some('f') {
                ArgHint::FloatLit
            } else {
                ArgHint::DoubleLit
            });
        }

        if hex_raw.contains('.') {
            return None;
        }
        let (digits, is_long) = if let Some(d) = hex_raw.strip_suffix(['l', 'L']) {
            (d, true)
        } else {
            (hex_raw, false)
        };
        if valid_digits_with_underscores(digits, |c| c.is_ascii_hexdigit()) {
            return Some(if is_long {
                ArgHint::LongLit
            } else {
                ArgHint::IntLit
            });
        }
        return None;
    }

    if let Some(bin_raw) = unsigned.strip_prefix("0b").or_else(|| unsigned.strip_prefix("0B")) {
        let (digits, is_long) = if let Some(d) = bin_raw.strip_suffix(['l', 'L']) {
            (d, true)
        } else {
            (bin_raw, false)
        };
        if valid_digits_with_underscores(digits, |c| c == '0' || c == '1') {
            return Some(if is_long {
                ArgHint::LongLit
            } else {
                ArgHint::IntLit
            });
        }
        return None;
    }

    let (body, suffix) = if let Some(b) = unsigned.strip_suffix(['l', 'L']) {
        (b, Some('l'))
    } else if let Some(b) = unsigned.strip_suffix(['f', 'F']) {
        (b, Some('f'))
    } else if let Some(b) = unsigned.strip_suffix(['d', 'D']) {
        (b, Some('d'))
    } else {
        (unsigned, None)
    };
    if body.is_empty() {
        return None;
    }

    let is_float_syntax =
        matches!(suffix, Some('f' | 'd')) || body.contains('.') || body.contains(['e', 'E']);

    if is_float_syntax {
        if suffix == Some('l') {
            return None;
        }
        let (mantissa, exp_opt) = match body.find(['e', 'E']) {
            Some(idx) => (&body[..idx], Some(&body[idx + 1..])),
            None => (body, None),
        };
        if let Some(exp) = exp_opt {
            let exp_digits = exp.strip_prefix(['+', '-']).unwrap_or(exp);
            if !valid_digits_with_underscores(exp_digits, |c| c.is_ascii_digit()) {
                return None;
            }
        }
        if let Some(dot_idx) = mantissa.find('.') {
            let int_part = &mantissa[..dot_idx];
            let frac_part = &mantissa[dot_idx + 1..];
            if frac_part.contains('.') || (int_part.is_empty() && frac_part.is_empty()) {
                return None;
            }
            if !int_part.is_empty()
                && !valid_digits_with_underscores(int_part, |c| c.is_ascii_digit())
            {
                return None;
            }
            if !frac_part.is_empty()
                && !valid_digits_with_underscores(frac_part, |c| c.is_ascii_digit())
            {
                return None;
            }
        } else if !valid_digits_with_underscores(mantissa, |c| c.is_ascii_digit()) {
            return None;
        }
        return Some(if suffix == Some('f') {
            ArgHint::FloatLit
        } else {
            ArgHint::DoubleLit
        });
    }

    if body.starts_with('0') && body.len() > 1 {
        if !valid_digits_with_underscores(&body[1..], |c| matches!(c, '0'..='7')) {
            return None;
        }
    } else if !valid_digits_with_underscores(body, |c| c.is_ascii_digit()) {
        return None;
    }
    Some(if suffix == Some('l') {
        ArgHint::LongLit
    } else {
        ArgHint::IntLit
    })
}

#[allow(clippy::too_many_arguments)]
fn infer_arg_hint(
    arg: &str,
    byte_offset: usize,
    tree: Option<&Tree>,
    source: &str,
    model: &FileSymbolModel,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
    cache: &mut RequestMemberCache,
    depth: usize,
) -> ArgHint {
    let t = arg.trim();
    if t.is_empty() {
        return ArgHint::Unknown;
    }
    if t == "null" {
        return ArgHint::Null;
    }
    if t == "true" || t == "false" {
        return ArgHint::BoolLit;
    }
    if is_single_string_literal(t) {
        return ArgHint::StringLit;
    }
    if is_single_char_literal(t) {
        return ArgHint::CharLit;
    }
    if let Some(num_hint) = parse_numeric_literal_hint(t) {
        return num_hint;
    }
    if depth < MAX_ARG_EXPR_DEPTH {
        if let Some(segs) = extract_full_expr_chain(t) {
            if let Some(step) = resolve_chain_to_step(
                &segs,
                byte_offset,
                tree,
                source,
                model,
                symbol_index,
                classpath,
                cache,
                depth + 1,
            ) {
                match step {
                    StepResult::Type(ResolvedType::Project(fqn, _))
                    | StepResult::Type(ResolvedType::Classpath(fqn, _))
                    | StepResult::PrimitiveOrVoid(fqn) => return ArgHint::ResolvedType(fqn),
                    StepResult::Type(ResolvedType::LocalAst {
                        decl_start,
                        decl_end,
                        ..
                    }) => {
                        return ArgHint::LocalAst {
                            decl_start,
                            decl_end,
                        };
                    }
                }
            }
        }
    }

    ArgHint::Unknown
}

/// Scores compatibility of a single argument hint against an expected parameter type.
/// Returns `None` if definitively incompatible, or `Some(specificity)` (3 = exact, 2 = boxing/widening/supertype, 1 = Object/null/unknown).
fn score_param_match(
    arg: &ArgHint,
    expected_raw: &str,
    cand_decl_pos: Option<usize>,
    tree: Option<&Tree>,
    source: &str,
) -> Option<u8> {
    let expected = expected_raw.split('<').next().unwrap_or(expected_raw).trim();
    let short = expected.rsplit('.').next().unwrap_or(expected);

    match arg {
        ArgHint::Unknown => Some(1),
        ArgHint::Null => {
            if is_primitive_type_name(expected) {
                None
            } else {
                Some(1)
            }
        }
        ArgHint::StringLit => match expected {
            "java.lang.String" | "String" => Some(3),
            "java.lang.CharSequence" | "CharSequence" => Some(2),
            "java.lang.Object" | "Object" | "java.io.Serializable" | "Serializable"
            | "java.lang.Comparable" | "Comparable" => Some(1),
            _ => None,
        },
        ArgHint::BoolLit => match expected {
            "boolean" => Some(3),
            "java.lang.Boolean" | "Boolean" => Some(2),
            "java.lang.Object" | "Object" => Some(1),
            _ => None,
        },
        ArgHint::CharLit => match expected {
            "char" => Some(3),
            "int" | "long" | "float" | "double" | "java.lang.Character" | "Character" => Some(2),
            "java.lang.Object" | "Object" => Some(1),
            _ => None,
        },
        ArgHint::IntLit => match expected {
            "int" => Some(3),
            "long" | "float" | "double" | "byte" | "short" | "char"
            | "java.lang.Integer" | "Integer" | "java.lang.Number" | "Number" => Some(2),
            "java.lang.Object" | "Object" => Some(1),
            _ => None,
        },
        ArgHint::LongLit => match expected {
            "long" => Some(3),
            "float" | "double" | "java.lang.Long" | "Long" | "java.lang.Number" | "Number" => {
                Some(2)
            }
            "java.lang.Object" | "Object" => Some(1),
            _ => None,
        },
        ArgHint::FloatLit => match expected {
            "float" => Some(3),
            "double" | "java.lang.Float" | "Float" | "java.lang.Number" | "Number" => Some(2),
            "java.lang.Object" | "Object" => Some(1),
            _ => None,
        },
        ArgHint::DoubleLit => match expected {
            "double" => Some(3),
            "java.lang.Double" | "Double" | "java.lang.Number" | "Number" => Some(2),
            "java.lang.Object" | "Object" => Some(1),
            _ => None,
        },
        ArgHint::ResolvedType(actual) => {
            let actual_clean = actual.split('<').next().unwrap_or(actual).trim();
            let actual_short = actual_clean.rsplit('.').next().unwrap_or(actual_clean);
            if actual_clean == expected || actual_short == short {
                return Some(3);
            }
            if expected == "java.lang.Object" || expected == "Object" {
                return Some(1);
            }
            if is_primitive_type_name(expected) && is_primitive_type_name(actual_clean) {
                return match (actual_clean, expected) {
                    ("byte", "short" | "int" | "long" | "float" | "double")
                    | ("short" | "char", "int" | "long" | "float" | "double")
                    | ("int", "long" | "float" | "double")
                    | ("long", "float" | "double")
                    | ("float", "double") => Some(2),
                    _ => None,
                };
            }
            if is_primitive_type_name(expected) != is_primitive_type_name(actual_clean) {
                // Allow primitive <-> boxed match
                let boxed = matches!(
                    (actual_clean, short),
                    ("int", "Integer" | "Number")
                        | ("long", "Long" | "Number")
                        | ("double", "Double" | "Number")
                        | ("float", "Float" | "Number")
                        | ("boolean", "Boolean")
                        | ("char", "Character")
                        | ("byte", "Byte" | "Number")
                        | ("short", "Short" | "Number")
                        | ("Integer" | "java.lang.Integer", "int")
                        | ("Long" | "java.lang.Long", "long")
                        | ("Double" | "java.lang.Double", "double")
                        | ("Float" | "java.lang.Float", "float")
                        | ("Boolean" | "java.lang.Boolean", "boolean")
                        | ("Character" | "java.lang.Character", "char")
                        | ("Byte" | "java.lang.Byte", "byte")
                        | ("Short" | "java.lang.Short", "short")
                );
                return if boxed { Some(2) } else { None };
            }
            // Both are reference types with different names: could be subtype or unrelated.
            // Give low score 1 only if not clearly mismatched primitive/String vs Integer.
            if (actual_short == "String" && matches!(short, "Integer" | "Long" | "Double" | "Boolean" | "Number"))
                || (short == "String" && matches!(actual_short, "Integer" | "Long" | "Double" | "Boolean" | "Number"))
            {
                return None;
            }
            Some(1)
        }
        ArgHint::LocalAst {
            decl_start: arg_start,
            decl_end: arg_end,
        } => {
            if expected == "java.lang.Object" || expected == "Object" {
                return Some(1);
            }
            if !expected.contains('.') {
                if let Some(pos) = cand_decl_pos {
                    if let Some((exp_start, exp_end)) =
                        find_visible_local_class(expected, pos, tree, source)
                    {
                        return if (exp_start, exp_end) == (*arg_start, *arg_end) {
                            Some(3)
                        } else {
                            None
                        };
                    }
                }
            }
            None
        }
    }
}

struct OverloadCandidate<'a> {
    param_types: &'a [String],
    is_varargs: bool,
    decl_pos: Option<usize>,
    return_type: Option<&'a str>,
    decl_pkg: Option<&'a str>,
    decl_imports: &'a [ImportSpec],
}

fn select_overload_return_type(
    candidates: &[OverloadCandidate<'_>],
    arg_hints: &[ArgHint],
    tree: Option<&Tree>,
    source: &str,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
) -> Option<(String, Option<String>, Vec<ImportSpec>)> {
    let argc = arg_hints.len();

    let eval_group = |want_varargs: bool| -> Vec<(u32, u32, &OverloadCandidate<'_>)> {
        let mut matched = Vec::new();
        for cand in candidates {
            if cand.is_varargs != want_varargs {
                continue;
            }
            if !want_varargs {
                if cand.param_types.len() != argc {
                    continue;
                }
            } else if cand.param_types.is_empty() || argc < cand.param_types.len() - 1 {
                continue;
            }

            let mut exact_score = 0u32;
            let mut total_score = 0u32;
            let mut ok = true;

            for (i, hint) in arg_hints.iter().enumerate() {
                let expected = if !want_varargs || i < cand.param_types.len() - 1 {
                    cand.param_types[i].as_str()
                } else {
                    let last = cand.param_types.last().map(String::as_str).unwrap_or("");
                    if i == cand.param_types.len() - 1 && argc == cand.param_types.len() {
                        if let ArgHint::ResolvedType(act) = hint {
                            if act.ends_with("[]") {
                                last
                            } else {
                                last.strip_suffix("[]").unwrap_or(last)
                            }
                        } else {
                            last.strip_suffix("[]").unwrap_or(last)
                        }
                    } else {
                        last.strip_suffix("[]").unwrap_or(last)
                    }
                };

                let Some(s) = score_param_match(hint, expected, cand.decl_pos, tree, source) else {
                    ok = false;
                    break;
                };
                if s == 3 {
                    exact_score += 1;
                }
                total_score += u32::from(s);
            }

            if ok {
                matched.push((exact_score, total_score, cand));
            }
        }
        matched
    };

    // Fixed-arity overloads take precedence over varargs (JLS Â§15.12.2)
    let mut pool = eval_group(false);
    if pool.is_empty() {
        pool = eval_group(true);
    }
    if pool.is_empty() {
        return None;
    }

    let best_key = pool.iter().map(|(e, t, _)| (*e, *t)).max()?;
    let winners: Vec<&OverloadCandidate<'_>> = pool
        .into_iter()
        .filter(|(e, t, _)| (*e, *t) == best_key)
        .map(|(_, _, c)| c)
        .collect();

    let first = winners.first()?;
    let first_ret = first.return_type?;
    let first_canon = canonicalize_type_for_compare(
        first_ret,
        first.decl_pkg,
        first.decl_imports,
        symbol_index,
        classpath,
    );

    // Mandatory ambiguity rule: if multiple top-scoring overloads remain with DIFFERENT return types,
    // suppress unsafe inference.
    for w in winners.iter().skip(1) {
        let ret = w.return_type?;
        let canon = canonicalize_type_for_compare(
            ret,
            w.decl_pkg,
            w.decl_imports,
            symbol_index,
            classpath,
        );
        if canon != first_canon {
            return None;
        }
    }

    Some((
        first_ret.to_string(),
        first.decl_pkg.map(ToString::to_string),
        first.decl_imports.to_vec(),
    ))
}

enum EnclosingScope {
    NamedType {
        fqn: String,
        allow_instance: bool,
    },
    LocalAst {
        decl_start: usize,
        decl_end: usize,
        allow_instance: bool,
    },
}

#[derive(Clone)]
enum StepResult {
    Type(ResolvedType),
    PrimitiveOrVoid(String),
}

fn node_has_static_modifier(n: Node) -> bool {
    let mut c = n.walk();
    for child in n.children(&mut c) {
        if child.kind() == "modifiers" {
            let mut mc = child.walk();
            if child.children(&mut mc).any(|m| m.kind() == "static") {
                return true;
            }
        }
    }
    false
}

fn node_has_private_modifier(n: Node) -> bool {
    let mut c = n.walk();
    for child in n.children(&mut c) {
        if child.kind() == "modifiers" {
            let mut mc = child.walk();
            if child.children(&mut mc).any(|m| m.kind() == "private") {
                return true;
            }
        }
    }
    false
}

fn is_top_level_or_member_type(n: Node) -> bool {
    let mut cur = n.parent();
    while let Some(p) = cur {
        match p.kind() {
            "program" => return true,
            "class_body"
            | "interface_body"
            | "enum_body"
            | "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration" => cur = p.parent(),
            _ => return false,
        }
    }
    false
}

fn find_ast_node_by_range<'a>(
    root: Node<'a>,
    start: usize,
    end: usize,
) -> Option<Node<'a>> {
    let mut cur = root.descendant_for_byte_range(start, end)?;
    loop {
        if cur.start_byte() == start && cur.end_byte() == end {
            return Some(cur);
        }
        cur = cur.parent()?;
    }
}

fn find_visible_local_class(
    name: &str,
    pos: usize,
    tree: Option<&Tree>,
    source: &str,
) -> Option<(usize, usize)> {
    let tree = tree?;
    let root = tree.root_node();
    let clamped = pos.min(source.len());
    let start_node = root.descendant_for_byte_range(clamped, clamped).or_else(|| {
        if clamped > 0 {
            root.descendant_for_byte_range(clamped - 1, clamped - 1)
        } else {
            None
        }
    })?;

    let mut cur = Some(start_node);
    while let Some(n) = cur {
        if matches!(
            n.kind(),
            "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
        ) && !is_top_level_or_member_type(n)
        {
            if let Some(name_node) = n.child_by_field_name("name") {
                if name_node.utf8_text(source.as_bytes()).ok().map(str::trim) == Some(name) {
                    return Some((n.start_byte(), n.end_byte()));
                }
            }
        }

        if matches!(n.kind(), "block" | "constructor_body" | "class_body" | "program" | "ERROR") {
            let mut c = n.walk();
            for child in n.children(&mut c) {
                if child.start_byte() > clamped {
                    continue;
                }
                if matches!(
                    child.kind(),
                    "class_declaration"
                        | "interface_declaration"
                        | "enum_declaration"
                        | "record_declaration"
                ) && !is_top_level_or_member_type(child)
                {
                    if let Some(name_node) = child.child_by_field_name("name") {
                        if name_node
                            .utf8_text(source.as_bytes())
                            .ok()
                            .map(str::trim)
                            == Some(name)
                        {
                            return Some((child.start_byte(), child.end_byte()));
                        }
                    }
                }
            }
            if n.kind() == "program" {
                break;
            }
        }
        cur = n.parent();
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn resolve_type_in_lexical_scope(
    name: &str,
    pos: usize,
    tree: Option<&Tree>,
    source: &str,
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
    if !clean.contains('.') {
        if let Some((decl_start, decl_end)) = find_visible_local_class(clean, pos, tree, source) {
            return Some(ResolvedType::LocalAst {
                decl_start,
                decl_end,
                rk,
            });
        }
    }
    resolve_type_cross_index(clean, package, imports, symbol_index, classpath, rk)
}

fn extract_ast_type_names(node: Node, source: &str, out: &mut Vec<String>) {
    match node.kind() {
        "type_identifier" | "scoped_type_identifier" => {
            if let Ok(raw) = node.utf8_text(source.as_bytes()) {
                let clean = raw.split('<').next().unwrap_or(raw).trim();
                if !clean.is_empty() && !out.iter().any(|x| x == clean) {
                    out.push(clean.to_string());
                }
            }
        }
        "generic_type" => {
            if let Some(first) = node.named_child(0) {
                extract_ast_type_names(first, source, out);
            }
        }
        _ => {
            let mut c = node.walk();
            for child in node.children(&mut c) {
                extract_ast_type_names(child, source, out);
            }
        }
    }
}

fn extract_ast_param_types(params_node: Node, source: &str) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut is_varargs = false;
    let mut cursor = params_node.walk();
    for child in params_node.children(&mut cursor) {
        match child.kind() {
            "formal_parameter" => {
                if let Some(ty_node) = child.child_by_field_name("type") {
                    if let Ok(raw) = ty_node.utf8_text(source.as_bytes()) {
                        let mut ty = raw.split('<').next().unwrap_or(raw).replace(' ', "");
                        if let Some(dims) = child.child_by_field_name("dimensions") {
                            if let Ok(d) = dims.utf8_text(source.as_bytes()) {
                                ty.push_str(&d.replace(' ', ""));
                            }
                        }
                        out.push(ty);
                    }
                }
            }
            "spread_parameter" => {
                is_varargs = true;
                let mut sc = child.walk();
                for sub in child.children(&mut sc) {
                    if sub.kind().ends_with("type")
                        || matches!(
                            sub.kind(),
                            "type_identifier"
                                | "scoped_type_identifier"
                                | "integral_type"
                                | "floating_point_type"
                                | "boolean_type"
                                | "array_type"
                                | "generic_type"
                        )
                    {
                        if let Ok(raw) = sub.utf8_text(source.as_bytes()) {
                            let mut ty = raw.split('<').next().unwrap_or(raw).replace(' ', "");
                            ty.push_str("[]");
                            out.push(ty);
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    (out, is_varargs)
}

#[allow(clippy::too_many_arguments)]
fn collect_local_ast_members(
    decl_start: usize,
    decl_end: usize,
    rk: ReceiverKind,
    tree: Option<&Tree>,
    source: &str,
    model: &FileSymbolModel,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
) -> Vec<MergedMember> {
    let Some(tree) = tree else {
        return Vec::new();
    };
    let mut visited_local = HashSet::new();
    let mut seen_fields = HashSet::new();
    let mut seen_methods = HashSet::new();
    let mut out = Vec::new();
    collect_local_ast_members_rec(
        decl_start,
        decl_end,
        true,
        rk,
        tree,
        source,
        model,
        symbol_index,
        classpath,
        &mut visited_local,
        &mut seen_fields,
        &mut seen_methods,
        &mut out,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn collect_local_ast_members_rec(
    decl_start: usize,
    decl_end: usize,
    is_direct: bool,
    rk: ReceiverKind,
    tree: &Tree,
    source: &str,
    model: &FileSymbolModel,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
    visited_local: &mut HashSet<(usize, usize)>,
    seen_fields: &mut HashSet<String>,
    seen_methods: &mut HashSet<(String, Vec<String>)>,
    out: &mut Vec<MergedMember>,
) {
    if !visited_local.insert((decl_start, decl_end)) {
        return;
    }
    let Some(decl_node) = find_ast_node_by_range(tree.root_node(), decl_start, decl_end) else {
        return;
    };

    let mut supertypes = Vec::new();
    let body_node = if decl_node.kind() == "class_body" {
        if let Some(parent) = decl_node.parent() {
            if parent.kind() == "object_creation_expression" {
                if let Some(ty_node) = parent.child_by_field_name("type") {
                    extract_ast_type_names(ty_node, source, &mut supertypes);
                }
            }
        }
        Some(decl_node)
    } else if decl_node.kind() == "ERROR" {
        let mut c = decl_node.walk();
        let mut saw_extends = false;
        for child in decl_node.children(&mut c) {
            if matches!(
                child.kind(),
                "superclass" | "super_interfaces" | "extends_interfaces"
            ) {
                extract_ast_type_names(child, source, &mut supertypes);
                saw_extends = false;
            } else if matches!(child.kind(), "extends" | "implements") {
                saw_extends = true;
            } else if saw_extends {
                if matches!(
                    child.kind(),
                    "type_identifier" | "scoped_type_identifier" | "generic_type" | "type_list"
                ) {
                    extract_ast_type_names(child, source, &mut supertypes);
                } else if child.kind() != "," {
                    saw_extends = false;
                }
            }
        }
        Some(decl_node)
    } else {
        let mut c = decl_node.walk();
        for child in decl_node.children(&mut c) {
            if matches!(
                child.kind(),
                "superclass" | "super_interfaces" | "extends_interfaces"
            ) {
                extract_ast_type_names(child, source, &mut supertypes);
            }
        }
        decl_node.child_by_field_name("body")
    };

    if let Some(body) = body_node {
        let mut cursor = body.walk();
        for child in body.children(&mut cursor) {
            match child.kind() {
                "field_declaration" => {
                    let is_static = node_has_static_modifier(child);
                    let is_private = node_has_private_modifier(child);
                    if (!is_direct && is_private)
                        || match rk {
                            ReceiverKind::StaticType => !is_static,
                            ReceiverKind::Instance => is_static,
                        }
                    {
                        continue;
                    }
                    let ty = child
                        .child_by_field_name("type")
                        .and_then(|n| n.utf8_text(source.as_bytes()).ok())
                        .map(|s| s.trim().to_string());
                    let mut vc = child.walk();
                    for sub in child.children(&mut vc) {
                        if sub.kind() == "variable_declarator" {
                            if let Some(id) = sub.child_by_field_name("name") {
                                if let Ok(name) = id.utf8_text(source.as_bytes()) {
                                    let name = name.trim().to_string();
                                    if seen_fields.insert(name.clone()) {
                                        let sig = match &ty {
                                            Some(t) => format!("{t} {name}"),
                                            None => name.clone(),
                                        };
                                        out.push(MergedMember {
                                            name,
                                            kind: CompletionItemKind::FIELD,
                                            detail: sig,
                                            value_type: ty.clone(),
                                            param_types: Vec::new(),
                                            is_varargs: false,
                                            local_decl_pos: Some(decl_start),
                                            declaring_package: model.package.clone(),
                                            declaring_imports: model.import_specs.clone(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                "method_declaration" => {
                    let is_static = node_has_static_modifier(child);
                    let is_private = node_has_private_modifier(child);
                    if (!is_direct && is_private)
                        || match rk {
                            ReceiverKind::StaticType => !is_static,
                            ReceiverKind::Instance => is_static,
                        }
                    {
                        continue;
                    }
                    let Some(name_node) = child.child_by_field_name("name") else {
                        continue;
                    };
                    let Ok(name_raw) = name_node.utf8_text(source.as_bytes()) else {
                        continue;
                    };
                    let name = name_raw.trim().to_string();
                    let ret_type = child
                        .child_by_field_name("type")
                        .and_then(|n| n.utf8_text(source.as_bytes()).ok())
                        .map(|s| s.trim().to_string());
                    let params_node = child.child_by_field_name("parameters");
                    let params_text = params_node
                        .and_then(|n| n.utf8_text(source.as_bytes()).ok())
                        .map(|s| s.trim().to_string())
                        .unwrap_or_else(|| "()".to_string());
                    let (param_types, is_varargs) = params_node
                        .map(|n| extract_ast_param_types(n, source))
                        .unwrap_or_default();
                    let norm_params: Vec<String> = param_types
                        .iter()
                        .map(|p| p.rsplit('.').next().unwrap_or(p).to_string())
                        .collect();
                    if seen_methods.insert((name.clone(), norm_params)) {
                        let sig = match &ret_type {
                            Some(rt) => format!("{rt} {name}{params_text}"),
                            None => format!("{name}{params_text}"),
                        };
                        out.push(MergedMember {
                            name,
                            kind: CompletionItemKind::METHOD,
                            detail: sig,
                            value_type: ret_type,
                            param_types,
                            is_varargs,
                            local_decl_pos: Some(decl_start),
                            declaring_package: model.package.clone(),
                            declaring_imports: model.import_specs.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    for sup in supertypes {
        if let Some(rt) = resolve_type_in_lexical_scope(
            &sup,
            decl_start,
            Some(tree),
            source,
            model.package.as_deref(),
            &model.import_specs,
            symbol_index,
            classpath,
            rk,
        ) {
            match rt {
                ResolvedType::LocalAst {
                    decl_start: s_start,
                    decl_end: s_end,
                    ..
                } => {
                    collect_local_ast_members_rec(
                        s_start,
                        s_end,
                        false,
                        rk,
                        tree,
                        source,
                        model,
                        symbol_index,
                        classpath,
                        visited_local,
                        seen_fields,
                        seen_methods,
                        out,
                    );
                }
                ResolvedType::Project(fqn, _) => {
                    for m in collect_merged_project_members(&fqn, rk, symbol_index, classpath) {
                        if m.kind == CompletionItemKind::METHOD {
                            let norm: Vec<String> = m
                                .param_types
                                .iter()
                                .map(|p| p.rsplit('.').next().unwrap_or(p).to_string())
                                .collect();
                            if seen_methods.insert((m.name.clone(), norm)) {
                                out.push(m);
                            }
                        } else if seen_fields.insert(m.name.clone()) {
                            out.push(m);
                        }
                    }
                }
                ResolvedType::Classpath(fqn, _) => {
                    let (ext_fields, ext_methods) = classpath.collect_inherited_members(&fqn, rk);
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
                                param_types: Vec::new(),
                                is_varargs: false,
                                local_decl_pos: None,
                                declaring_package: None,
                                declaring_imports: Vec::new(),
                            });
                        }
                    }
                    for m in ext_methods {
                        let norm: Vec<String> = m
                            .param_types
                            .iter()
                            .map(|p| p.rsplit('.').next().unwrap_or(p.as_str()).to_string())
                            .collect();
                        if seen_methods.insert((m.name.clone(), norm.clone())) {
                            let display_params: Vec<String> = if m.generic_param_types.len()
                                == m.param_types.len()
                                && !m.generic_param_types.is_empty()
                            {
                                m.generic_param_types
                                    .iter()
                                    .map(GenericType::short_name)
                                    .collect()
                            } else {
                                norm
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
                                param_types: m.param_types,
                                is_varargs: m.is_varargs,
                                local_decl_pos: None,
                                declaring_package: None,
                                declaring_imports: Vec::new(),
                            });
                        }
                    }
                }
            }
        }
    }
}

/// Builds the chain of enclosing scopes from innermost to outermost at `byte_offset`,
/// respecting Java static nested, inner, local, and anonymous class boundaries.
fn enclosing_scopes_at_offset(
    tree: Option<&Tree>,
    source: &str,
    byte_offset: usize,
    model: &FileSymbolModel,
    symbol_index: &SymbolIndex,
) -> Vec<EnclosingScope> {
    let Some(tree) = tree else {
        return Vec::new();
    };
    let root = tree.root_node();
    let clamped = byte_offset.min(source.len());
    let Some(start_node) = root.descendant_for_byte_range(clamped, clamped).or_else(|| {
        if clamped > 0 {
            root.descendant_for_byte_range(clamped - 1, clamped - 1)
        } else {
            None
        }
    }) else {
        return Vec::new();
    };

    let mut scopes = Vec::new();
    let mut member_is_static = false;
    let mut outer_must_be_static = false;
    let mut cur = Some(start_node);

    while let Some(n) = cur {
        match n.kind() {
            "static_initializer" => {
                member_is_static = true;
            }
            "method_declaration"
            | "compact_constructor_declaration"
            | "constructor_declaration"
            | "field_declaration" => {
                if node_has_static_modifier(n) {
                    member_is_static = true;
                }
            }
            "class_body" => {
                if let Some(parent) = n.parent() {
                    if parent.kind() == "object_creation_expression" {
                        scopes.push(EnclosingScope::LocalAst {
                            decl_start: n.start_byte(),
                            decl_end: n.end_byte(),
                            allow_instance: !member_is_static && !outer_must_be_static,
                        });
                        member_is_static = false;
                    }
                }
            }
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration" => {
                let is_static_decl = n.kind() != "class_declaration" || node_has_static_modifier(n);
                if is_top_level_or_member_type(n) {
                    let mut names_rev = Vec::new();
                    let mut tc = Some(n);
                    while let Some(tn) = tc {
                        if matches!(
                            tn.kind(),
                            "class_declaration"
                                | "interface_declaration"
                                | "enum_declaration"
                                | "record_declaration"
                        ) {
                            if let Some(name_node) = tn.child_by_field_name("name") {
                                if let Ok(t) = name_node.utf8_text(source.as_bytes()) {
                                    let trimmed = t.trim();
                                    if !trimmed.is_empty() {
                                        names_rev.push(trimmed.to_string());
                                    }
                                }
                            }
                            tc = tn.parent().and_then(|p| {
                                if matches!(p.kind(), "class_body" | "interface_body" | "enum_body")
                                {
                                    p.parent()
                                } else {
                                    None
                                }
                            });
                        } else {
                            break;
                        }
                    }
                    if !names_rev.is_empty() {
                        names_rev.reverse();
                        let nested_name = names_rev.join(".");
                        let fqn = symbol_index
                            .resolve_project_type_fqn(
                                &nested_name,
                                model.package.as_deref(),
                                &model.import_specs,
                            )
                            .unwrap_or_else(|| match &model.package {
                                Some(pkg) => format!("{pkg}.{nested_name}"),
                                None => nested_name,
                            });
                        if symbol_index.has_project_type_fqn(&fqn) {
                            scopes.push(EnclosingScope::NamedType {
                                fqn,
                                allow_instance: !member_is_static && !outer_must_be_static,
                            });
                        } else {
                            scopes.push(EnclosingScope::LocalAst {
                                decl_start: n.start_byte(),
                                decl_end: n.end_byte(),
                                allow_instance: !member_is_static && !outer_must_be_static,
                            });
                        }
                    }
                } else {
                    scopes.push(EnclosingScope::LocalAst {
                        decl_start: n.start_byte(),
                        decl_end: n.end_byte(),
                        allow_instance: !member_is_static && !outer_must_be_static,
                    });
                }
                if is_static_decl || member_is_static {
                    outer_must_be_static = true;
                }
                member_is_static = false;
            }
            "ERROR" => {
                let mut has_type_members = false;
                let mut has_static_class_mod = false;
                let mut last_member_static = false;
                let mut saw_type_ident = false;
                let mut c = n.walk();
                for ch in n.children(&mut c) {
                    if matches!(
                        ch.kind(),
                        "method_declaration"
                            | "field_declaration"
                            | "constructor_declaration"
                            | "compact_constructor_declaration"
                            | "superclass"
                            | "super_interfaces"
                            | "extends_interfaces"
                    ) {
                        has_type_members = true;
                        saw_type_ident = true;
                        if ch.start_byte() <= clamped && clamped <= ch.end_byte() {
                            if node_has_static_modifier(ch) {
                                member_is_static = true;
                            }
                        } else if ch.end_byte() <= clamped {
                            last_member_static = false;
                        }
                    } else if ch.kind() == "identifier" {
                        saw_type_ident = true;
                    } else if ch.kind() == "modifiers" {
                        let is_stat = {
                            let mut mc = ch.walk();
                            let x = ch.children(&mut mc).any(|m| m.kind() == "static");
                            x
                        };
                        if !saw_type_ident {
                            if is_stat {
                                has_static_class_mod = true;
                            }
                        } else if ch.start_byte() <= clamped {
                            last_member_static = is_stat;
                        }
                    } else if ch.kind() == "static_initializer" && ch.start_byte() <= clamped {
                        last_member_static = true;
                    } else if ch.kind() == "block" && ch.end_byte() <= clamped {
                        last_member_static = false;
                    }
                }
                if last_member_static {
                    member_is_static = true;
                }
                if has_type_members {
                    scopes.push(EnclosingScope::LocalAst {
                        decl_start: n.start_byte(),
                        decl_end: n.end_byte(),
                        allow_instance: !member_is_static && !outer_must_be_static,
                    });
                    if has_static_class_mod || member_is_static {
                        outer_must_be_static = true;
                    }
                    member_is_static = false;
                }
            }
            _ => {}
        }
        cur = n.parent();
    }

    scopes
}

#[allow(clippy::too_many_arguments)]
fn resolve_chain_to_step(
    chain: &[ChainSegment],
    byte_offset: usize,
    tree: Option<&Tree>,
    source: &str,
    model: &FileSymbolModel,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
    cache: &mut RequestMemberCache,
    depth: usize,
) -> Option<StepResult> {
    let first_seg = chain.first()?;
    let pkg = model.package.as_deref();
    let mut next_idx = 1usize;

    let resolve_or_prim = |raw_ty: &str,
                           pos: usize,
                           d_pkg: Option<&str>,
                           d_imports: &[ImportSpec],
                           rk: ReceiverKind|
     -> Option<StepResult> {
        let clean = raw_ty.split('<').next().unwrap_or(raw_ty).trim();
        if is_primitive_type_name(clean) || clean.ends_with("[]") {
            return Some(StepResult::PrimitiveOrVoid(clean.to_string()));
        }
        resolve_type_in_lexical_scope(
            clean,
            pos,
            tree,
            source,
            d_pkg,
            d_imports,
            symbol_index,
            classpath,
            rk,
        )
        .map(StepResult::Type)
    };

    let mut current = match first_seg {
        ChainSegment::StringLiteral => StepResult::Type(ResolvedType::Classpath(
            "java.lang.String".to_string(),
            ReceiverKind::Instance,
        )),
        ChainSegment::NewObject(type_name) => StepResult::Type(resolve_type_in_lexical_scope(
            type_name,
            byte_offset,
            tree,
            source,
            pkg,
            &model.import_specs,
            symbol_index,
            classpath,
            ReceiverKind::Instance,
        )?),
        ChainSegment::MethodCall { name, args } => {
            let arg_hints: Vec<ArgHint> = args
                .iter()
                .map(|a| {
                    infer_arg_hint(
                        a,
                        byte_offset,
                        tree,
                        source,
                        model,
                        symbol_index,
                        classpath,
                        cache,
                        depth,
                    )
                })
                .collect();

            let mut resolved_step = None;
            let scopes = enclosing_scopes_at_offset(tree, source, byte_offset, model, symbol_index);
            if !scopes.is_empty() {
                let mut batches: Vec<Arc<Vec<MergedMember>>> = Vec::new();
                for sc in &scopes {
                    match sc {
                        EnclosingScope::NamedType {
                            fqn,
                            allow_instance,
                        } => {
                            if *allow_instance {
                                batches.push(cache.get_project_members(
                                    fqn,
                                    ReceiverKind::Instance,
                                    symbol_index,
                                    classpath,
                                ));
                            }
                            batches.push(cache.get_project_members(
                                fqn,
                                ReceiverKind::StaticType,
                                symbol_index,
                                classpath,
                            ));
                        }
                        EnclosingScope::LocalAst {
                            decl_start,
                            decl_end,
                            allow_instance,
                        } => {
                            if *allow_instance {
                                batches.push(cache.get_local_members(
                                    *decl_start,
                                    *decl_end,
                                    ReceiverKind::Instance,
                                    tree,
                                    source,
                                    model,
                                    symbol_index,
                                    classpath,
                                ));
                            }
                            batches.push(cache.get_local_members(
                                *decl_start,
                                *decl_end,
                                ReceiverKind::StaticType,
                                tree,
                                source,
                                model,
                                symbol_index,
                                classpath,
                            ));
                        }
                    }
                }

                let mut seen_sig: HashSet<(String, Vec<String>, bool)> = HashSet::new();
                let mut cands: Vec<OverloadCandidate<'_>> = Vec::new();
                for batch in &batches {
                    for m in batch.iter() {
                        if m.kind == CompletionItemKind::METHOD && m.name == *name {
                            let norm: Vec<String> = m
                                .param_types
                                .iter()
                                .map(|p| p.rsplit('.').next().unwrap_or(p).to_string())
                                .collect();
                            if seen_sig.insert((m.name.clone(), norm, m.is_varargs)) {
                                cands.push(OverloadCandidate {
                                    param_types: &m.param_types,
                                    is_varargs: m.is_varargs,
                                    decl_pos: m.local_decl_pos,
                                    return_type: m.value_type.as_deref(),
                                    decl_pkg: m.declaring_package.as_deref(),
                                    decl_imports: &m.declaring_imports,
                                });
                            }
                        }
                    }
                }

                if let Some((ret, d_pkg, d_imp)) =
                    select_overload_return_type(&cands, &arg_hints, tree, source, symbol_index, classpath)
                {
                    resolved_step = resolve_or_prim(
                        &ret,
                        byte_offset,
                        d_pkg.as_deref(),
                        &d_imp,
                        ReceiverKind::Instance,
                    );
                }
            }

            if resolved_step.is_none() {
                for want_wildcard in [false, true] {
                    let mut proj_batches: Vec<Arc<Vec<MergedMember>>> = Vec::new();
                    let mut cp_batches: Vec<
                        Arc<(Vec<ClassFieldInfo>, Vec<ClassMethodInfo>)>,
                    > = Vec::new();

                    for imp in &model.import_specs {
                        if !imp.is_static || imp.is_wildcard != want_wildcard {
                            continue;
                        }
                        let target_type = if imp.is_wildcard {
                            imp.path.strip_suffix(".*")
                        } else if imp.path.rsplit('.').next() == Some(name.as_str()) {
                            imp.path.rsplit_once('.').map(|(t, _)| t)
                        } else {
                            None
                        };
                        if let Some(ty_fqn) = target_type {
                            if let Some(rt) = resolve_type_cross_index(
                                ty_fqn,
                                pkg,
                                &model.import_specs,
                                symbol_index,
                                classpath,
                                ReceiverKind::StaticType,
                            ) {
                                match rt {
                                    ResolvedType::Project(fqn, rk) => {
                                        proj_batches.push(cache.get_project_members(
                                            &fqn,
                                            rk,
                                            symbol_index,
                                            classpath,
                                        ));
                                    }
                                    ResolvedType::Classpath(fqn, rk) => {
                                        cp_batches.push(
                                            cache.get_classpath_members(&fqn, rk, classpath),
                                        );
                                    }
                                    ResolvedType::LocalAst { .. } => {}
                                }
                            }
                        }
                    }

                    let mut cands: Vec<OverloadCandidate<'_>> = Vec::new();
                    for batch in &proj_batches {
                        for m in batch.iter() {
                            if m.kind == CompletionItemKind::METHOD && m.name == *name {
                                cands.push(OverloadCandidate {
                                    param_types: &m.param_types,
                                    is_varargs: m.is_varargs,
                                    decl_pos: m.local_decl_pos,
                                    return_type: m.value_type.as_deref(),
                                    decl_pkg: m.declaring_package.as_deref(),
                                    decl_imports: &m.declaring_imports,
                                });
                            }
                        }
                    }
                    for batch in &cp_batches {
                        for m in &batch.1 {
                            if m.name == *name {
                                cands.push(OverloadCandidate {
                                    param_types: &m.param_types,
                                    is_varargs: m.is_varargs,
                                    decl_pos: None,
                                    return_type: Some(m.return_type.as_str()),
                                    decl_pkg: None,
                                    decl_imports: &[],
                                });
                            }
                        }
                    }

                    if !cands.is_empty() {
                        if let Some((ret, dp, di)) =
                            select_overload_return_type(&cands, &arg_hints, tree, source, symbol_index, classpath)
                        {
                            resolved_step = resolve_or_prim(
                                &ret,
                                byte_offset,
                                dp.as_deref(),
                                &di,
                                ReceiverKind::Instance,
                            );
                        }
                        break;
                    }
                }
            }
            resolved_step?
        }
        ChainSegment::Ident(first) => {
            if let Some(sym) = model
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
                    if let Some((decl_start, decl_end)) =
                        find_visible_local_class(first, byte_offset, tree, source)
                    {
                        StepResult::Type(ResolvedType::LocalAst {
                            decl_start,
                            decl_end,
                            rk: ReceiverKind::StaticType,
                        })
                    } else {
                        let fqn = symbol_index
                            .resolve_project_type_fqn(&sym.name, pkg, &model.import_specs)
                            .unwrap_or_else(|| sym.name.clone());
                        StepResult::Type(ResolvedType::Project(fqn, ReceiverKind::StaticType))
                    }
                } else {
                    let raw_ty = sym.type_name.as_deref()?;
                    resolve_or_prim(
                        raw_ty,
                        sym.selection_start_byte,
                        pkg,
                        &model.import_specs,
                        ReceiverKind::Instance,
                    )?
                }
            } else if let Some(rt) = resolve_type_in_lexical_scope(
                first,
                byte_offset,
                tree,
                source,
                pkg,
                &model.import_specs,
                symbol_index,
                classpath,
                ReceiverKind::StaticType,
            ) {
                StepResult::Type(rt)
            } else {
                let mut qualified = first.clone();
                let mut resolved_pkg_type = None;
                for (i, seg) in chain.iter().enumerate().skip(1) {
                    let ChainSegment::Ident(part) = seg else {
                        break;
                    };
                    qualified.push('.');
                    qualified.push_str(part);
                    if let Some(rt) = resolve_type_cross_index(
                        &qualified,
                        pkg,
                        &model.import_specs,
                        symbol_index,
                        classpath,
                        ReceiverKind::StaticType,
                    ) {
                        next_idx = i + 1;
                        resolved_pkg_type = Some(StepResult::Type(rt));
                        break;
                    }
                }
                resolved_pkg_type?
            }
        }
    };

    for seg in &chain[next_idx..] {
        let rt = match &current {
            StepResult::Type(t) => t.clone(),
            StepResult::PrimitiveOrVoid(_) => return None,
        };

        let (next_raw_ty, step_pos, decl_pkg, decl_imports) = match seg {
            ChainSegment::Ident(member) => match &rt {
                ResolvedType::Project(fqn, rk) => {
                    let members = cache.get_project_members(fqn, *rk, symbol_index, classpath);
                    let found = members.iter().find(|m| {
                        m.name == *member
                            && (m.kind == CompletionItemKind::FIELD
                                || m.kind == CompletionItemKind::ENUM_MEMBER)
                    })?;
                    let ty = found.value_type.clone()?;
                    (
                        ty,
                        byte_offset,
                        found.declaring_package.clone(),
                        found.declaring_imports.clone(),
                    )
                }
                ResolvedType::LocalAst {
                    decl_start,
                    decl_end,
                    rk,
                } => {
                    let members = cache.get_local_members(
                        *decl_start,
                        *decl_end,
                        *rk,
                        tree,
                        source,
                        model,
                        symbol_index,
                        classpath,
                    );
                    let found = members.iter().find(|m| {
                        m.name == *member
                            && (m.kind == CompletionItemKind::FIELD
                                || m.kind == CompletionItemKind::ENUM_MEMBER)
                    })?;
                    let ty = found.value_type.clone()?;
                    (
                        ty,
                        *decl_start,
                        found.declaring_package.clone(),
                        found.declaring_imports.clone(),
                    )
                }
                ResolvedType::Classpath(fqn, rk) => {
                    let members = cache.get_classpath_members(fqn, *rk, classpath);
                    let f = members.0.iter().find(|f| f.name == *member)?;
                    (f.type_name.clone(), byte_offset, None, Vec::new())
                }
            },
            ChainSegment::MethodCall { name, args } => {
                let arg_hints: Vec<ArgHint> = args
                    .iter()
                    .map(|a| {
                        infer_arg_hint(
                            a,
                            byte_offset,
                            tree,
                            source,
                            model,
                            symbol_index,
                            classpath,
                            cache,
                            depth,
                        )
                    })
                    .collect();
                match &rt {
                    ResolvedType::Project(fqn, rk) => {
                        let members =
                            cache.get_project_members(fqn, *rk, symbol_index, classpath);
                        let cands: Vec<OverloadCandidate<'_>> = members
                            .iter()
                            .filter(|m| m.kind == CompletionItemKind::METHOD && m.name == *name)
                            .map(|m| OverloadCandidate {
                                param_types: &m.param_types,
                                is_varargs: m.is_varargs,
                                decl_pos: m.local_decl_pos,
                                return_type: m.value_type.as_deref(),
                                decl_pkg: m.declaring_package.as_deref(),
                                decl_imports: &m.declaring_imports,
                            })
                            .collect();
                        let (ret, dp, di) =
                            select_overload_return_type(&cands, &arg_hints, tree, source, symbol_index, classpath)?;
                        (ret, byte_offset, dp, di)
                    }
                    ResolvedType::LocalAst {
                        decl_start,
                        decl_end,
                        rk,
                    } => {
                        let members = cache.get_local_members(
                            *decl_start,
                            *decl_end,
                            *rk,
                            tree,
                            source,
                            model,
                            symbol_index,
                            classpath,
                        );
                        let cands: Vec<OverloadCandidate<'_>> = members
                            .iter()
                            .filter(|m| m.kind == CompletionItemKind::METHOD && m.name == *name)
                            .map(|m| OverloadCandidate {
                                param_types: &m.param_types,
                                is_varargs: m.is_varargs,
                                decl_pos: m.local_decl_pos,
                                return_type: m.value_type.as_deref(),
                                decl_pkg: m.declaring_package.as_deref(),
                                decl_imports: &m.declaring_imports,
                            })
                            .collect();
                        let (ret, dp, di) =
                            select_overload_return_type(&cands, &arg_hints, tree, source, symbol_index, classpath)?;
                        (ret, *decl_start, dp, di)
                    }
                    ResolvedType::Classpath(fqn, rk) => {
                        let members = cache.get_classpath_members(fqn, *rk, classpath);
                        let cands: Vec<OverloadCandidate<'_>> = members
                            .1
                            .iter()
                            .filter(|m| m.name == *name)
                            .map(|m| OverloadCandidate {
                                param_types: &m.param_types,
                                is_varargs: m.is_varargs,
                                decl_pos: None,
                                return_type: Some(m.return_type.as_str()),
                                decl_pkg: None,
                                decl_imports: &[],
                            })
                            .collect();
                        let (ret, dp, di) =
                            select_overload_return_type(&cands, &arg_hints, tree, source, symbol_index, classpath)?;
                        (ret, byte_offset, dp, di)
                    }
                }
            }
            ChainSegment::NewObject(_) | ChainSegment::StringLiteral => return None,
        };

        current = resolve_or_prim(
            &next_raw_ty,
            step_pos,
            decl_pkg.as_deref(),
            &decl_imports,
            ReceiverKind::Instance,
        )?;
    }

    Some(current)
}

#[allow(clippy::too_many_arguments)]
fn resolve_chain_completions(
    chain: &[ChainSegment],
    byte_offset: usize,
    tree: Option<&Tree>,
    source: &str,
    model: &FileSymbolModel,
    symbol_index: &SymbolIndex,
    classpath: &ClasspathIndex,
    cache: &mut RequestMemberCache,
) -> Option<Vec<CompletionItem>> {
    let StepResult::Type(current) = resolve_chain_to_step(
        chain,
        byte_offset,
        tree,
        source,
        model,
        symbol_index,
        classpath,
        cache,
        0,
    )?
    else {
        return None;
    };

    match current {
        ResolvedType::Project(fqn, rk) => {
            let members = cache.get_project_members(&fqn, rk, symbol_index, classpath);
            Some(
                members
                    .iter()
                    .map(|m| CompletionItem {
                        label: m.name.clone(),
                        kind: Some(m.kind),
                        detail: Some(m.detail.clone()),
                        ..Default::default()
                    })
                    .collect(),
            )
        }
        ResolvedType::LocalAst {
            decl_start,
            decl_end,
            rk,
        } => {
            let members = cache.get_local_members(
                decl_start,
                decl_end,
                rk,
                tree,
                source,
                model,
                symbol_index,
                classpath,
            );
            Some(
                members
                    .iter()
                    .map(|m| CompletionItem {
                        label: m.name.clone(),
                        kind: Some(m.kind),
                        detail: Some(m.detail.clone()),
                        ..Default::default()
                    })
                    .collect(),
            )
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
