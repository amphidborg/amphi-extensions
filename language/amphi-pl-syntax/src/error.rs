//! Errors with a byte span (`docs/spec/plamphi-plano.md`, section 4).
//!
//! Why: the wire protocol wants a character position, and a client prints a `LINE n: ... ^`
//! excerpt. The span stays in bytes while parsing; the conversion happens here, only when an
//! error is reported. The rendering is the same shape as `amphi-sql`, so a body and a query
//! fail in the same way on the screen.

use crate::ast::Span;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The tokens are well formed and do not match the grammar.
    Syntax,
    /// A token itself is broken (unterminated string, bad escape, stray `$`).
    Lexical,
    /// Body above the size limit (ADR-043).
    TooLong,
    /// Nesting above the depth limit (ADR-043).
    TooDeep,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    pub span: Span,
    pub hint: Option<String>,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>, span: Span) -> Self {
        Self {
            kind,
            message: message.into(),
            span,
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// 42601 syntax_error, 54000 program_limit_exceeded, 54001 statement_too_complex.
    pub fn sqlstate(&self) -> &'static str {
        match self.kind {
            ErrorKind::Syntax | ErrorKind::Lexical => "42601",
            ErrorKind::TooLong => "54000",
            ErrorKind::TooDeep => "54001",
        }
    }

    /// 1-based character position (the protocol's `P` field).
    pub fn position(&self, src: &str) -> usize {
        char_count(src.as_bytes(), 0, self.span.start as usize) + 1
    }

    /// 1-based `(line, column)`, the column counted in characters.
    pub fn line_col(&self, src: &str) -> (usize, usize) {
        let (line, col, _) = locate(src, self.span.start as usize);
        (line, col)
    }

    pub fn render(&self, src: &str) -> String {
        let mut out = format!("ERROR:  {}\n", self.message);
        if self.kind != ErrorKind::TooLong {
            out.push_str(&self.excerpt(src));
            out.push('\n');
        }
        if let Some(h) = &self.hint {
            out.push_str("HINT:  ");
            out.push_str(h);
            out.push('\n');
        }
        out
    }

    /// The `LINE n: ... ^` pair, with no trailing newline.
    pub fn excerpt(&self, src: &str) -> String {
        const BEFORE: usize = 30;
        const AFTER: usize = 40;
        let pos = (self.span.start as usize).min(src.len());
        let (line, col, line_start) = locate(src, pos);
        let rest = src.get(line_start..).unwrap_or("");
        let text: &str = rest.split('\n').next().unwrap_or("");
        let col0 = col - 1;
        let from = col0.saturating_sub(BEFORE);
        let shown: String = text
            .chars()
            .skip(from)
            .take(col0 - from + AFTER)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let cut_right = text.chars().nth(col0 + AFTER).is_some();
        let prefix = format!("LINE {line}: ");
        let lead = if from > 0 { "..." } else { "" };
        let trail = if cut_right { "..." } else { "" };
        let caret_at = prefix.chars().count() + lead.len() + (col0 - from);
        format!("{prefix}{lead}{shown}{trail}\n{}^", " ".repeat(caret_at))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

fn char_count(bytes: &[u8], from: usize, to: usize) -> usize {
    bytes
        .get(from..to.min(bytes.len()))
        .map_or(0, |s| s.iter().filter(|b| (**b & 0xC0) != 0x80).count())
}

/// `(line, column, byte offset of the line start)`, line and column 1-based.
fn locate(src: &str, pos: usize) -> (usize, usize, usize) {
    let bytes = src.as_bytes();
    let pos = pos.min(bytes.len());
    let head = bytes.get(..pos).unwrap_or(&[]);
    let line = head.iter().filter(|b| **b == b'\n').count() + 1;
    let line_start = head.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let col = char_count(bytes, line_start, pos) + 1;
    (line, col, line_start)
}

pub(crate) fn snippet(src: &[u8], span: Span) -> String {
    const MAX: usize = 32;
    let s = (span.start as usize).min(src.len());
    let e = (span.end as usize).clamp(s, src.len()).min(s + MAX);
    String::from_utf8_lossy(src.get(s..e).unwrap_or(&[])).into_owned()
}

pub(crate) fn syntax_near(src: &[u8], span: Span) -> Error {
    Error::new(
        ErrorKind::Syntax,
        format!("syntax error at or near \"{}\"", snippet(src, span)),
        span,
    )
}

pub(crate) fn lexical(message: impl Into<String>, span: Span) -> Error {
    Error::new(ErrorKind::Lexical, message, span)
}
