use tower_lsp::lsp_types::{Position, Range};
use tree_sitter::Point;

/// Precomputed line-start byte offsets with incremental edit updates
/// and clamped UTF-16 <-> byte conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    line_starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut line_starts = Vec::with_capacity(text.len() / 32 + 1);
        line_starts.push(0);
        for (idx, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self { line_starts }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// Incrementally updates `line_starts` for an edit replacing `start_byte..old_end_byte`
    /// with `replacement`, avoiding a full-file rescan on multi-edit batches.
    pub fn apply_edit(&mut self, start_byte: usize, old_end_byte: usize, replacement: &str) {
        let first_after_start = self.line_starts.partition_point(|&s| s <= start_byte);
        let first_after_old_end = self.line_starts.partition_point(|&s| s <= old_end_byte);

        let old_len = old_end_byte - start_byte;
        let new_len = replacement.len();
        let delta = new_len as isize - old_len as isize;

        let mut inserted_starts = Vec::new();
        for (i, byte) in replacement.bytes().enumerate() {
            if byte == b'\n' {
                inserted_starts.push(start_byte + i + 1);
            }
        }

        // Shift all line starts strictly after `old_end_byte`
        for s in &mut self.line_starts[first_after_old_end..] {
            *s = (*s as isize + delta) as usize;
        }

        self.line_starts
            .splice(first_after_start..first_after_old_end, inserted_starts);
    }

    fn line_slice<'a>(&self, text: &'a str, row: usize) -> &'a str {
        if row >= self.line_starts.len() {
            return "";
        }
        let start = self.line_starts[row];
        let raw_end = if row + 1 < self.line_starts.len() {
            self.line_starts[row + 1]
        } else {
            text.len()
        };
        let raw = &text[start..raw_end];
        raw.strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .or_else(|| raw.strip_suffix('\r'))
            .unwrap_or(raw)
    }

    /// Converts a Tree-sitter Point to an LSP Position, clamping out-of-bounds rows and columns.
    pub fn point_to_lsp_position(&self, text: &str, point: Point) -> Position {
        let clamped_row = point.row.min(self.line_starts.len().saturating_sub(1));
        let line_str = self.line_slice(text, clamped_row);
        let mut byte_col = if point.row > clamped_row {
            line_str.len()
        } else {
            point.column.min(line_str.len())
        };
        while byte_col > 0 && !line_str.is_char_boundary(byte_col) {
            byte_col -= 1;
        }
        let utf16_col = line_str[..byte_col].encode_utf16().count() as u32;
        Position {
            line: clamped_row as u32,
            character: utf16_col,
        }
    }

    pub fn node_to_lsp_range(&self, text: &str, start: Point, end: Point) -> Range {
        Range {
            start: self.point_to_lsp_position(text, start),
            end: self.point_to_lsp_position(text, end),
        }
    }

    /// Strict conversion for edit validation: returns None if `pos` is out of valid line/column bounds.
    pub fn try_lsp_position_to_offset_and_point(
        &self,
        text: &str,
        pos: Position,
    ) -> Option<(usize, Point)> {
        let row = pos.line as usize;
        if row >= self.line_starts.len() {
            return None;
        }

        let line_start = self.line_starts[row];
        let content = self.line_slice(text, row);
        let target_utf16 = pos.character as usize;
        let mut utf16_count = 0usize;

        for (byte_idx, ch) in content.char_indices() {
            if utf16_count == target_utf16 {
                return Some((
                    line_start + byte_idx,
                    Point {
                        row,
                        column: byte_idx,
                    },
                ));
            }
            utf16_count += ch.len_utf16();
            if utf16_count > target_utf16 {
                return None;
            }
        }

        if utf16_count == target_utf16 {
            Some((
                line_start + content.len(),
                Point {
                    row,
                    column: content.len(),
                },
            ))
        } else {
            None
        }
    }

    /// Clamping conversion for read queries (hover/definition) or tolerance tests.
    pub fn lsp_position_to_offset_and_point(&self, text: &str, pos: Position) -> (usize, Point) {
        let row = pos.line as usize;
        if row >= self.line_starts.len() {
            let last_row = self.line_starts.len().saturating_sub(1);
            let last_line = self.line_slice(text, last_row);
            return (
                text.len(),
                Point {
                    row: last_row,
                    column: last_line.len(),
                },
            );
        }

        let line_start = self.line_starts[row];
        let content = self.line_slice(text, row);
        let target_utf16 = pos.character as usize;
        let mut utf16_count = 0usize;

        for (byte_idx, ch) in content.char_indices() {
            if utf16_count >= target_utf16 {
                return (
                    line_start + byte_idx,
                    Point {
                        row,
                        column: byte_idx,
                    },
                );
            }
            utf16_count += ch.len_utf16();
        }

        (
            line_start + content.len(),
            Point {
                row,
                column: content.len(),
            },
        )
    }
}
