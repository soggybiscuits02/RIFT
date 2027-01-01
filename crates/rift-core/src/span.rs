//! Byte spans (docs/rust-port.md §3.1): UTF-8 byte offsets everywhere.
//!
//! `start`/`end` are byte offsets into the UTF-8 source, `line` is
//! 1-based, and `col` is a *byte* column (bytes from line start + 1) —
//! exactly matching Python's lexer, where spans accumulate encoded
//! lengths. Never index `&str` by char position; slice by these bytes.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub start: u32,
    pub end: u32,
    pub line: u32,
    pub col: u32,
}

impl Span {
    pub const ZERO: Span = Span {
        start: 0,
        end: 0,
        line: 0,
        col: 0,
    };

    pub fn new(start: u32, end: u32, line: u32, col: u32) -> Self {
        Span {
            start,
            end,
            line,
            col,
        }
    }

    /// `[start, end, line, col]` projection shape (ast_projection).
    pub fn to_array(self) -> [u32; 4] {
        [self.start, self.end, self.line, self.col]
    }
}

impl std::fmt::Display for Span {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.line, self.col)
    }
}
