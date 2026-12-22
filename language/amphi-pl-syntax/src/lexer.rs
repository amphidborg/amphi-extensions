//! Bytes in, tokens out, one token at a time, with no allocation per token.
//!
//! Why: a tagged template (`` sql<T>`... ${expr} ...` ``) is the one place the grammar is not
//! a flat token soup. The lexer keeps a stack: a backtick starts a template, `${` opens a
//! hole in which ordinary tokens are produced, and the `}` that closes the hole is swallowed
//! so the parser sees the next chunk instead of a brace. Braces inside the hole still count,
//! so `${ { a: 1 } }` is an object, not the end of the hole.
//!
//! Impact: identifiers are not folded. `$` outside a template is an error, because a body has
//! no `$n` parameters (those belong to the SQL signature). After the first lexical error the
//! lexer only returns `Eof`.

use crate::ast::Span;
use crate::error::{self, Error};
use crate::keywords::{self, Keyword, MAX_KEYWORD_LEN};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Ident,
    Keyword(Keyword),
    Number,
    /// A positional SQL parameter preserved inside raw `RETURN QUERY` text. It is not a PL value.
    SqlParam,
    /// A `'...'` or `"..."` literal, quotes included in the span.
    String,
    /// One piece of a template between backticks, `${` or the end. The span is the raw text,
    /// not including the backtick. `continues` means a `${ ... }` hole follows. `opening` is
    /// the chunk that begins the template; a later chunk is the text after a hole, and must
    /// not be read as a new template stuck to the hole's expression.
    TemplateChunk {
        continues: bool,
        opening: bool,
    },
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semicolon,
    Colon,
    Dot,
    /// A single `?`, the nullable suffix. `??` is [`TokenKind::QuestionQuestion`].
    Question,
    Eq,
    EqEq,
    NotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Bang,
    AndAnd,
    OrOr,
    QuestionQuestion,
    Eof,
    /// Stand-in left in the token stream where the lexer failed.
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

impl Token {
    pub fn text<'a>(&self, src: &'a str) -> &'a str {
        src.get(self.span.start as usize..self.span.end as usize)
            .unwrap_or("")
    }
}

#[derive(Clone, Copy)]
enum Frame {
    /// Inside `` `...` ``, scanning the next chunk.
    Template,
    /// Inside `${ ... }`. `braces` counts `{` `}` that belong to the expression.
    Hole { braces: i32 },
}

pub struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    failed: bool,
    /// Empty means ordinary code. The top decides what the next byte means.
    frames: Vec<Frame>,
}

impl fmt::Debug for Lexer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lexer")
            .field("pos", &self.pos)
            .field("failed", &self.failed)
            .field("frames", &self.frames.len())
            .finish()
    }
}

fn pos32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn utf8_width(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b & 0xE0 == 0xC0 {
        2
    } else if b & 0xF0 == 0xE0 {
        3
    } else if b & 0xF8 == 0xF0 {
        4
    } else {
        1
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0xC0
}

fn is_ident_cont(b: u8) -> bool {
    is_ident_start(b) || b.is_ascii_digit()
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str) -> Self {
        Self {
            src: src.as_bytes(),
            pos: 0,
            failed: false,
            frames: Vec::new(),
        }
    }

    pub fn next_token(&mut self) -> Result<Token, Error> {
        if self.failed {
            return Ok(self.tok(TokenKind::Eof, self.src.len()));
        }
        match self.scan() {
            Ok(t) => Ok(t),
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }

    fn tok(&self, kind: TokenKind, start: usize) -> Token {
        Token {
            kind,
            span: Span {
                start: pos32(start),
                end: pos32(self.pos),
            },
        }
    }

    fn at(&self, i: usize) -> Option<u8> {
        self.src.get(i).copied()
    }

    fn bump_char(&mut self) {
        let Some(b) = self.at(self.pos) else {
            return;
        };
        self.pos = (self.pos + utf8_width(b)).min(self.src.len());
    }

    fn span_from(&self, start: usize) -> Span {
        Span {
            start: pos32(start),
            end: pos32(self.pos.min(self.src.len())),
        }
    }

    fn scan(&mut self) -> Result<Token, Error> {
        if matches!(self.frames.last(), Some(Frame::Template)) {
            return self.scan_template_chunk(false);
        }
        self.skip_trivia()?;
        let start = self.pos;
        let Some(b) = self.at(start) else {
            return Ok(self.tok(TokenKind::Eof, start));
        };
        let kind = match b {
            _ if is_ident_start(b) => self.scan_ident(start)?,
            b'0'..=b'9' => self.scan_number(start)?,
            b'.' if self.at(start + 1).is_some_and(|c| c.is_ascii_digit()) => {
                self.scan_number(start)?
            }
            b'\'' | b'"' => self.scan_string(start, b)?,
            b'`' => {
                self.pos = start + 1;
                self.frames.push(Frame::Template);
                return self.scan_template_chunk(true);
            }
            b'$' if self.at(start + 1).is_some_and(|c| c.is_ascii_digit()) => {
                self.pos = start + 2;
                while self.at(self.pos).is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
                TokenKind::SqlParam
            }
            b'$' => {
                self.pos = start + 1;
                return Err(error::lexical(
                    "a body has no standalone $ parameter; give the value a name",
                    self.span_from(start),
                ));
            }
            b'(' => self.single(TokenKind::LParen),
            b')' => self.single(TokenKind::RParen),
            b'[' => self.single(TokenKind::LBracket),
            b']' => self.single(TokenKind::RBracket),
            b',' => self.single(TokenKind::Comma),
            b';' => self.single(TokenKind::Semicolon),
            b':' => self.single(TokenKind::Colon),
            b'.' => self.single(TokenKind::Dot),
            b'{' => self.open_brace(),
            b'}' => return self.close_brace(start),
            b'=' if self.at(start + 1) == Some(b'=') => self.two(TokenKind::EqEq),
            b'=' => self.single(TokenKind::Eq),
            b'!' if self.at(start + 1) == Some(b'=') => self.two(TokenKind::NotEq),
            b'!' => self.single(TokenKind::Bang),
            b'<' if self.at(start + 1) == Some(b'=') => self.two(TokenKind::LtEq),
            b'<' => self.single(TokenKind::Lt),
            b'>' if self.at(start + 1) == Some(b'=') => self.two(TokenKind::GtEq),
            b'>' => self.single(TokenKind::Gt),
            b'&' if self.at(start + 1) == Some(b'&') => self.two(TokenKind::AndAnd),
            b'&' => {
                self.pos = start + 1;
                return Err(error::lexical("expected \"&&\"", self.span_from(start)));
            }
            b'|' if self.at(start + 1) == Some(b'|') => self.two(TokenKind::OrOr),
            b'|' => {
                self.pos = start + 1;
                return Err(error::lexical("expected \"||\"", self.span_from(start)));
            }
            b'?' if self.at(start + 1) == Some(b'?') => self.two(TokenKind::QuestionQuestion),
            b'?' => self.single(TokenKind::Question),
            b'+' => self.single(TokenKind::Plus),
            b'-' => self.single(TokenKind::Minus),
            b'*' => self.single(TokenKind::Star),
            b'/' => self.single(TokenKind::Slash),
            b'%' => self.single(TokenKind::Percent),
            _ => {
                self.pos = start + 1;
                return Err(error::lexical(
                    format!(
                        "unexpected character {}",
                        String::from_utf8_lossy(&self.src[start..self.pos])
                    ),
                    self.span_from(start),
                ));
            }
        };
        Ok(self.tok(kind, start))
    }

    fn single(&mut self, kind: TokenKind) -> TokenKind {
        self.pos += 1;
        kind
    }

    fn two(&mut self, kind: TokenKind) -> TokenKind {
        self.pos += 2;
        kind
    }

    fn open_brace(&mut self) -> TokenKind {
        if let Some(Frame::Hole { braces }) = self.frames.last_mut() {
            *braces += 1;
        }
        self.pos += 1;
        TokenKind::LBrace
    }

    fn close_brace(&mut self, start: usize) -> Result<Token, Error> {
        let close_hole = match self.frames.last_mut() {
            Some(Frame::Hole { braces }) if *braces == 0 => true,
            Some(Frame::Hole { braces }) => {
                *braces -= 1;
                false
            }
            _ => false,
        };
        if close_hole {
            self.frames.pop();
            self.pos = start + 1;
            return self.scan_template_chunk(false);
        }
        self.pos = start + 1;
        Ok(self.tok(TokenKind::RBrace, start))
    }

    fn scan_ident(&mut self, start: usize) -> Result<TokenKind, Error> {
        self.pos = start;
        self.bump_char();
        while self.at(self.pos).is_some_and(is_ident_cont) {
            self.bump_char();
        }
        let word = self.src.get(start..self.pos).unwrap_or(&[]);
        if word.len() <= MAX_KEYWORD_LEN
            && let Some(k) = keywords::lookup(word)
        {
            return Ok(TokenKind::Keyword(k));
        }
        Ok(TokenKind::Ident)
    }

    fn scan_number(&mut self, start: usize) -> Result<TokenKind, Error> {
        self.pos = start;
        if self.at(self.pos) == Some(b'.') {
            self.pos += 1;
            self.eat_digits();
        } else {
            self.eat_digits();
            if self.at(self.pos) == Some(b'.')
                && self.at(self.pos + 1).is_some_and(|c| c.is_ascii_digit())
            {
                self.pos += 1;
                self.eat_digits();
            }
        }
        if matches!(self.at(self.pos), Some(b'e' | b'E')) {
            let mark = self.pos;
            let mut i = self.pos + 1;
            if matches!(self.at(i), Some(b'+' | b'-')) {
                i += 1;
            }
            if self.at(i).is_some_and(|c| c.is_ascii_digit()) {
                self.pos = i;
                self.eat_digits();
            } else {
                self.pos = mark;
            }
        }
        if self.at(self.pos).is_some_and(is_ident_start) {
            let end = self.pos;
            return Err(error::lexical(
                "invalid number",
                Span {
                    start: pos32(start),
                    end: pos32(end),
                },
            ));
        }
        Ok(TokenKind::Number)
    }

    fn eat_digits(&mut self) {
        while self.at(self.pos).is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
    }

    fn scan_string(&mut self, start: usize, quote: u8) -> Result<TokenKind, Error> {
        self.pos = start + 1;
        loop {
            match self.at(self.pos) {
                None => {
                    return Err(error::lexical("unterminated string", self.span_from(start)));
                }
                Some(b) if b == quote => {
                    self.pos += 1;
                    break;
                }
                Some(b'\\') => {
                    self.pos += 1;
                    if self.at(self.pos).is_none() {
                        return Err(error::lexical("unterminated string", self.span_from(start)));
                    }
                    self.bump_char();
                }
                _ => self.bump_char(),
            }
        }
        Ok(TokenKind::String)
    }

    fn scan_template_chunk(&mut self, opening: bool) -> Result<Token, Error> {
        let start = self.pos;
        while let Some(b) = self.at(self.pos) {
            if b == b'\\' {
                self.pos += 1;
                if self.at(self.pos).is_none() {
                    return Err(error::lexical(
                        "unterminated template",
                        self.span_from(start),
                    ));
                }
                self.bump_char();
                continue;
            }
            if b == b'$' && self.at(self.pos + 1) == Some(b'{') {
                let end = self.pos;
                self.pos += 2;
                self.frames.push(Frame::Hole { braces: 0 });
                return Ok(Token {
                    kind: TokenKind::TemplateChunk {
                        continues: true,
                        opening,
                    },
                    span: Span {
                        start: pos32(start),
                        end: pos32(end),
                    },
                });
            }
            if b == b'`' {
                let end = self.pos;
                self.pos += 1;
                self.frames.pop();
                return Ok(Token {
                    kind: TokenKind::TemplateChunk {
                        continues: false,
                        opening,
                    },
                    span: Span {
                        start: pos32(start),
                        end: pos32(end),
                    },
                });
            }
            self.bump_char();
        }
        Err(error::lexical(
            "unterminated template",
            self.span_from(start),
        ))
    }

    fn skip_trivia(&mut self) -> Result<(), Error> {
        loop {
            match self.at(self.pos) {
                Some(b' ' | b'\t' | b'\n' | b'\r') => self.pos += 1,
                Some(b'/') if self.at(self.pos + 1) == Some(b'/') => {
                    self.pos += 2;
                    while let Some(b) = self.at(self.pos) {
                        self.pos += 1;
                        if b == b'\n' {
                            break;
                        }
                    }
                }
                Some(b'/') if self.at(self.pos + 1) == Some(b'*') => {
                    let start = self.pos;
                    self.pos += 2;
                    loop {
                        match self.at(self.pos) {
                            None => {
                                return Err(error::lexical(
                                    "unterminated comment",
                                    self.span_from(start),
                                ));
                            }
                            Some(b'*') if self.at(self.pos + 1) == Some(b'/') => {
                                self.pos += 2;
                                break;
                            }
                            _ => self.bump_char(),
                        }
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }
}
