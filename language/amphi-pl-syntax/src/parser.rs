//! Recursive descent for statements, Pratt for expressions (`docs/spec/plamphi-plano.md`, section 4).
//!
//! Why: the body is mostly a list of statements, and the only open-ended part is the
//! expression. Binding powers live in one table ([`infix`]) instead of a ladder of functions.
//!
//! Impact: recursion is bounded by a depth counter (default 1000, ADR-043). The counter
//! covers nested blocks and parentheses, and also left-associative chains such as `1+1+1`,
//! because the printer walks those recursively. A lexical error is kept and wins if the
//! parser would otherwise complain about the placeholder token.

use crate::ast::*;
use crate::error::{self, Error, ErrorKind};
use crate::keywords::Keyword as Kw;
use crate::lexer::{Lexer, Token, TokenKind as T};

/// Limits applied before and while parsing (ADR-043 defaults, same numbers as SQL).
#[derive(Clone, Debug)]
pub struct ParseOptions {
    /// Maximum body size in bytes.
    pub max_len: usize,
    /// Maximum nesting depth.
    pub max_depth: u32,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            max_len: 16 * 1024 * 1024,
            max_depth: 1000,
        }
    }
}

/// A parsed body. [`Parsed::body`] is the top-level block (no braces).
#[derive(Clone, Debug)]
pub struct Parsed {
    pub ast: Ast,
    pub body: BlockId,
}

pub fn parse(src: &str) -> Result<Parsed, Error> {
    parse_with(src, &ParseOptions::default())
}

pub fn parse_with(src: &str, opts: &ParseOptions) -> Result<Parsed, Error> {
    if src.len() > opts.max_len || u32::try_from(src.len()).is_err() {
        return Err(Error::new(
            ErrorKind::TooLong,
            format!(
                "program is too long ({} bytes, limit {})",
                src.len(),
                opts.max_len
            ),
            Span::default(),
        ));
    }
    let (toks, lex_err) = tokenize(src);
    let eof_span = Span {
        start: len32(src),
        end: len32(src),
    };
    let mut p = Parser {
        src,
        toks,
        lex_err,
        pos: 0,
        last_end: 0,
        depth: 0,
        max_depth: opts.max_depth,
        ast: Ast::default(),
        eof: Token {
            kind: T::Eof,
            span: eof_span,
        },
    };
    let body = p.parse_program().map_err(|e| *e)?;
    Ok(Parsed { ast: p.ast, body })
}

fn len32(s: &str) -> u32 {
    u32::try_from(s.len()).unwrap_or(u32::MAX)
}

fn fresh(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

fn tokenize(src: &str) -> (Vec<Token>, Option<Error>) {
    let mut lx = Lexer::new(src);
    let mut toks = Vec::with_capacity((src.len() / 4).min(1 << 16) + 8);
    let mut err = None;
    loop {
        match lx.next_token() {
            Ok(t) => {
                let eof = t.kind == T::Eof;
                toks.push(t);
                if eof {
                    break;
                }
            }
            Err(e) => {
                toks.push(Token {
                    kind: T::Error,
                    span: e.span,
                });
                let end = len32(src);
                toks.push(Token {
                    kind: T::Eof,
                    span: Span { start: end, end },
                });
                err = Some(e);
                break;
            }
        }
    }
    (toks, err)
}

const BP_NULLISH: u8 = 10;
const BP_OR: u8 = 20;
const BP_AND: u8 = 30;
const BP_CMP: u8 = 40;
const BP_ADD: u8 = 50;
const BP_MUL: u8 = 60;
/// Looser than unary, tighter than `+`, so `a + b as int` groups as `a + (b as int)`
/// and `!a as int` groups as `(!a) as int`.
const BP_AS: u8 = 70;

#[derive(Clone, Copy)]
struct Forbid {
    nullish: bool,
    logical: bool,
}

impl Forbid {
    fn none() -> Self {
        Self {
            nullish: false,
            logical: false,
        }
    }
}

#[derive(Clone, Copy)]
enum Stop {
    Eof,
    Brace,
}

enum Item {
    Stmt(StmtId),
    Tail(ExprId),
}

type PResult<T> = Result<T, Box<Error>>;

struct Parser<'a> {
    src: &'a str,
    toks: Vec<Token>,
    lex_err: Option<Error>,
    pos: usize,
    last_end: u32,
    depth: u32,
    max_depth: u32,
    ast: Ast,
    eof: Token,
}

impl<'a> Parser<'a> {
    fn parse_program(&mut self) -> PResult<BlockId> {
        self.enter()?;
        let start = self.peek().span.start;
        let id = self.block_contents(Stop::Eof, start)?;
        self.depth -= 1;
        if !self.at(T::Eof) {
            return Err(self.unexpected());
        }
        Ok(id)
    }

    fn parse_braced(&mut self) -> PResult<BlockId> {
        let open = self.expect(T::LBrace)?;
        self.enter()?;
        let id = self.block_contents(Stop::Brace, open.span.start)?;
        let close = self.expect(T::RBrace)?;
        self.depth -= 1;
        if let Some(b) = self.ast.blocks.get_mut(id.0 as usize) {
            b.span.end = close.span.end;
        }
        Ok(id)
    }

    fn block_contents(&mut self, stop: Stop, start: u32) -> PResult<BlockId> {
        let mut stmts = Vec::new();
        let mut tail = None;
        loop {
            while self.eat(T::Semicolon) {}
            if self.at_stop(stop) || (matches!(stop, Stop::Brace) && self.at(T::Eof)) {
                break;
            }
            if matches!(stop, Stop::Eof) && self.at(T::Eof) {
                break;
            }
            match self.parse_item(stop)? {
                Item::Stmt(s) => stmts.push(s),
                Item::Tail(e) => {
                    tail = Some(e);
                    break;
                }
            }
        }
        let end = self.last_end.max(start);
        Ok(self.push_block(Span { start, end }, stmts, tail))
    }

    fn at_stop(&self, stop: Stop) -> bool {
        match stop {
            Stop::Eof => self.at(T::Eof),
            Stop::Brace => self.at(T::RBrace),
        }
    }

    fn parse_item(&mut self, stop: Stop) -> PResult<Item> {
        if self.is_direct_sql_start() {
            return Ok(Item::Stmt(self.parse_sql_command()?));
        }
        match self.peek().kind {
            T::Keyword(Kw::Let) => Ok(Item::Stmt(self.parse_decl(true)?)),
            T::Keyword(Kw::Const) => Ok(Item::Stmt(self.parse_decl(false)?)),
            T::Keyword(Kw::If) => Ok(Item::Stmt(self.parse_if()?)),
            T::Keyword(Kw::While) => Ok(Item::Stmt(self.parse_while()?)),
            T::Keyword(Kw::For) => Ok(Item::Stmt(self.parse_for()?)),
            T::Keyword(Kw::Try) => Ok(Item::Stmt(self.parse_try()?)),
            T::Keyword(Kw::Transaction) => Ok(Item::Stmt(self.parse_transaction()?)),
            T::Keyword(Kw::AfterCommit) => Ok(Item::Stmt(self.parse_after_commit()?)),
            T::Keyword(Kw::Return) => Ok(Item::Stmt(self.parse_return()?)),
            T::Keyword(Kw::Throw) => Ok(Item::Stmt(self.parse_throw()?)),
            T::Keyword(Kw::Break) => Ok(Item::Stmt(self.parse_jump(true)?)),
            T::Keyword(Kw::Continue) => Ok(Item::Stmt(self.parse_jump(false)?)),
            T::Keyword(Kw::Type) => Ok(Item::Stmt(self.parse_type_decl()?)),
            _ => self.parse_expr_item(stop),
        }
    }

    fn is_direct_sql_start(&self) -> bool {
        if self.peek().kind != T::Ident {
            return false;
        }
        ["select", "insert", "update", "delete"]
            .iter()
            .any(|keyword| self.text(self.peek()).eq_ignore_ascii_case(keyword))
    }

    fn parse_sql_command(&mut self) -> PResult<StmtId> {
        let first_token = self.pos;
        let start = self.peek().span.start;
        let first = self.bump();
        let mut end = first.span.end;
        while !self.at(T::Semicolon) {
            if self.at(T::Eof) || self.at(T::RBrace) {
                return Err(Box::new(Error::new(
                    ErrorKind::Syntax,
                    "direct SQL command must end with a semicolon",
                    self.peek().span,
                )));
            }
            end = self.bump().span.end;
        }
        let semicolon_index = self.pos;
        let semicolon = self.bump();
        let sql = self
            .src
            .get(start as usize..end as usize)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let source_sql = self
            .src
            .get(start as usize..end as usize)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if self.text(first).eq_ignore_ascii_case("select") {
            let tokens = &self.toks[first_token..semicolon_index];
            let mut depth = 0i32;
            let mut into = None;
            for (index, token) in tokens.iter().enumerate().skip(1) {
                match token.kind {
                    T::LParen => depth += 1,
                    T::RParen => depth -= 1,
                    _ if depth == 0
                        && token.kind == T::Ident
                        && token.text(self.src).eq_ignore_ascii_case("into") =>
                    {
                        into = Some(index);
                        break;
                    }
                    _ => {}
                }
            }
            let Some(into_index) = into else {
                return Err(Box::new(Error::new(
                    ErrorKind::Syntax,
                    "direct SELECT requires INTO and one scalar target",
                    Span {
                        start,
                        end: semicolon.span.end,
                    },
                )));
            };
            let target_token = tokens.get(into_index + 1).copied().ok_or_else(|| {
                Box::new(Error::new(
                    ErrorKind::Syntax,
                    "expected a target after INTO",
                    tokens[into_index].span,
                ))
            })?;
            if target_token.kind != T::Ident {
                return Err(Box::new(Error::new(
                    ErrorKind::Syntax,
                    "SELECT INTO currently requires one local variable target",
                    target_token.span,
                )));
            }
            let target = Ident {
                text: self.text(target_token).into(),
                span: target_token.span,
            };
            let after_target = tokens.get(into_index + 2).copied();
            let from = after_target.filter(|token| {
                token.kind == T::Ident && token.text(self.src).eq_ignore_ascii_case("from")
            });
            if after_target.is_some() && from.is_none() {
                return Err(Box::new(Error::new(
                    ErrorKind::Syntax,
                    "SELECT INTO currently accepts one target before FROM",
                    after_target.expect("checked as some").span,
                )));
            }
            let mut sql = self
                .src
                .get(start as usize..tokens[into_index].span.start as usize)
                .unwrap_or_default()
                .to_owned();
            if let Some(from) = from {
                sql.push(' ');
                sql.push_str(self.text(from));
                sql.push_str(
                    self.src
                        .get(from.span.end as usize..end as usize)
                        .unwrap_or_default(),
                );
            }
            return Ok(self.push_stmt(
                Span {
                    start,
                    end: semicolon.span.end,
                },
                StmtKind::SqlInto {
                    sql: sql.trim().into(),
                    source_sql: source_sql.into(),
                    target,
                },
            ));
        }
        if ["insert", "update", "delete"]
            .iter()
            .any(|keyword| self.text(first).eq_ignore_ascii_case(keyword))
        {
            let tokens = &self.toks[first_token..semicolon_index];
            let mut depth = 0i32;
            let mut returning = None;
            let mut into = None;
            for (index, token) in tokens.iter().enumerate().skip(1) {
                match token.kind {
                    T::LParen => depth += 1,
                    T::RParen => depth -= 1,
                    _ if depth == 0 && token.kind == T::Ident => {
                        let word = token.text(self.src);
                        if word.eq_ignore_ascii_case("returning") {
                            returning = Some(index);
                        } else if word.eq_ignore_ascii_case("into") && returning.is_some() {
                            into = Some(index);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(into_index) = into {
                let target_token = tokens.get(into_index + 1).copied().ok_or_else(|| {
                    Box::new(Error::new(
                        ErrorKind::Syntax,
                        "expected a target after INTO",
                        tokens[into_index].span,
                    ))
                })?;
                if target_token.kind != T::Ident || into_index + 2 != tokens.len() {
                    return Err(Box::new(Error::new(
                        ErrorKind::Syntax,
                        "RETURNING INTO currently requires one local variable at the end of the statement",
                        target_token.span,
                    )));
                }
                let target = Ident {
                    text: self.text(target_token).into(),
                    span: target_token.span,
                };
                let sql = self
                    .src
                    .get(start as usize..tokens[into_index].span.start as usize)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                return Ok(self.push_stmt(
                    Span {
                        start,
                        end: semicolon.span.end,
                    },
                    StmtKind::SqlInto {
                        sql: sql.into(),
                        source_sql: source_sql.into(),
                        target,
                    },
                ));
            }
        }
        Ok(self.push_stmt(
            Span {
                start,
                end: semicolon.span.end,
            },
            StmtKind::SqlCommand { sql: sql.into() },
        ))
    }

    fn parse_decl(&mut self, mutable: bool) -> PResult<StmtId> {
        let start = self.bump().span.start;
        let name = self.ident()?;
        let ty = if self.eat(T::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };
        let init = if self.eat(T::Eq) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.expect_semi()?;
        Ok(self.push_stmt(
            self.span_from(start),
            StmtKind::Decl {
                mutable,
                name,
                ty,
                init,
            },
        ))
    }

    fn parse_if(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        self.expect(T::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(T::RParen)?;
        let then_body = self.parse_braced()?;
        let else_branch = if self.eat_kw(Kw::Else) {
            if self.at_kw(Kw::If) {
                Some(Else::If(self.parse_if()?))
            } else {
                Some(Else::Block(self.parse_braced()?))
            }
        } else {
            None
        };
        Ok(self.push_stmt(
            self.span_from(start),
            StmtKind::If {
                cond,
                then_body,
                else_branch,
            },
        ))
    }

    fn parse_while(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        self.expect(T::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(T::RParen)?;
        let body = self.parse_braced()?;
        Ok(self.push_stmt(self.span_from(start), StmtKind::While { cond, body }))
    }

    fn parse_for(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        self.expect(T::LParen)?;
        self.expect_kw(Kw::Const)?;
        let name = self.ident()?;
        self.expect_kw(Kw::Of)?;
        let iter = self.parse_expr()?;
        self.expect(T::RParen)?;
        let body = self.parse_braced()?;
        Ok(self.push_stmt(self.span_from(start), StmtKind::For { name, iter, body }))
    }

    fn parse_try(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        let body = self.parse_braced()?;
        let catch = if self.eat_kw(Kw::Catch) {
            self.expect(T::LParen)?;
            let name = self.ident()?;
            self.expect(T::RParen)?;
            let catch_body = self.parse_braced()?;
            Some(Catch {
                name,
                body: catch_body,
            })
        } else {
            None
        };
        let finally = if self.eat_kw(Kw::Finally) {
            Some(self.parse_braced()?)
        } else {
            None
        };
        if catch.is_none() && finally.is_none() {
            return Err(Box::new(Error::new(
                ErrorKind::Syntax,
                "try needs a catch or a finally",
                self.span_from(start),
            )));
        }
        Ok(self.push_stmt(
            self.span_from(start),
            StmtKind::Try {
                body,
                catch,
                finally,
            },
        ))
    }

    fn parse_transaction(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        let body = self.parse_braced()?;
        Ok(self.push_stmt(self.span_from(start), StmtKind::Transaction { body }))
    }

    fn parse_after_commit(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        let body = self.parse_braced()?;
        Ok(self.push_stmt(self.span_from(start), StmtKind::AfterCommit { body }))
    }

    fn parse_return(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        if self.peek().kind == T::Ident && self.text(self.peek()).eq_ignore_ascii_case("query") {
            self.bump();
            let sql_start = self.peek().span.start;
            let mut sql_end = sql_start;
            while !self.at(T::Semicolon) {
                if self.at(T::Eof) || self.at(T::RBrace) {
                    return Err(Box::new(Error::new(
                        ErrorKind::Syntax,
                        "RETURN QUERY must end with a semicolon",
                        self.peek().span,
                    )));
                }
                sql_end = self.bump().span.end;
            }
            let semicolon = self.bump();
            let sql = self
                .src
                .get(sql_start as usize..sql_end as usize)
                .unwrap_or_default()
                .trim();
            if sql.is_empty() {
                return Err(Box::new(Error::new(
                    ErrorKind::Syntax,
                    "RETURN QUERY requires a query",
                    Span {
                        start,
                        end: semicolon.span.end,
                    },
                )));
            }
            return Ok(self.push_stmt(
                Span {
                    start,
                    end: semicolon.span.end,
                },
                StmtKind::ReturnQuery { sql: sql.into() },
            ));
        }
        let value = if self.at(T::Semicolon) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect_semi()?;
        Ok(self.push_stmt(self.span_from(start), StmtKind::Return { value }))
    }

    fn parse_throw(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        let value = self.parse_expr()?;
        self.expect_semi()?;
        Ok(self.push_stmt(self.span_from(start), StmtKind::Throw { value }))
    }

    fn parse_jump(&mut self, is_break: bool) -> PResult<StmtId> {
        let start = self.bump().span.start;
        self.expect_semi()?;
        let kind = if is_break {
            StmtKind::Break
        } else {
            StmtKind::Continue
        };
        Ok(self.push_stmt(self.span_from(start), kind))
    }

    fn parse_type_decl(&mut self) -> PResult<StmtId> {
        let start = self.bump().span.start;
        let name = self.ident()?;
        self.expect(T::Eq)?;
        let ty = self.parse_type()?;
        self.expect_semi()?;
        Ok(self.push_stmt(self.span_from(start), StmtKind::Type { name, ty }))
    }

    fn parse_expr_item(&mut self, stop: Stop) -> PResult<Item> {
        let expr = self.parse_expr()?;
        if self.eat(T::Eq) {
            if !self.is_lvalue(expr) {
                return Err(Box::new(Error::new(
                    ErrorKind::Syntax,
                    "invalid assignment target",
                    self.expr_span(expr),
                )));
            }
            let value = self.parse_expr()?;
            self.expect_semi()?;
            let span = Span {
                start: self.expr_span(expr).start,
                end: self.last_end,
            };
            return Ok(Item::Stmt(self.push_stmt(
                span,
                StmtKind::Assign {
                    target: expr,
                    value,
                },
            )));
        }
        if self.eat(T::Semicolon) {
            let span = self.expr_span(expr);
            return Ok(Item::Stmt(self.push_stmt(span, StmtKind::Expr { expr })));
        }
        if self.at_stop(stop) {
            return Ok(Item::Tail(expr));
        }
        Err(self.unexpected())
    }

    // -- expressions ------------------------------------------------------------------------

    fn parse_expr(&mut self) -> PResult<ExprId> {
        self.enter()?;
        let id = self.expr_bp(0, Forbid::none())?;
        self.depth -= 1;
        Ok(id)
    }

    fn expr_bp(&mut self, min_bp: u8, forbid: Forbid) -> PResult<ExprId> {
        // The loop lives in `expr_tail` so a stack of parentheses does not keep that frame
        // alive. A fat frame here is what used to overflow a 2 MiB thread before the depth
        // counter could fire.
        let left = self.atom()?;
        self.expr_tail(left, min_bp, forbid)
    }

    fn expr_tail(&mut self, mut left: ExprId, min_bp: u8, forbid: Forbid) -> PResult<ExprId> {
        let mut chain = 0u32;
        loop {
            if self.at_kw(Kw::As) {
                if BP_AS < min_bp {
                    break;
                }
                self.bump();
                chain += 1;
                self.check_chain(chain)?;
                let ty = self.parse_type()?;
                let span = Span {
                    start: self.expr_span(left).start,
                    end: self.last_end,
                };
                left = self.push_expr(span, ExprKind::Cast { arg: left, ty });
                continue;
            }
            let Some((op, lbp)) = self.infix() else {
                break;
            };
            if lbp < min_bp {
                break;
            }
            if (forbid.nullish && op == BinaryOp::Nullish) || (forbid.logical && op.is_logical()) {
                return Err(self.mix_error());
            }
            if (op == BinaryOp::Nullish && self.expr_is_logical(left))
                || (op.is_logical() && self.expr_is_nullish(left))
            {
                return Err(self.mix_error());
            }
            if op.is_comparison() && self.expr_is_comparison(left) {
                return Err(Box::new(Error::new(
                    ErrorKind::Syntax,
                    "chained comparison requires parentheses",
                    self.peek().span,
                )));
            }
            self.bump();
            chain += 1;
            self.check_chain(chain)?;
            let child = match op {
                BinaryOp::Nullish => Forbid {
                    nullish: false,
                    logical: true,
                },
                BinaryOp::And | BinaryOp::Or => Forbid {
                    nullish: true,
                    logical: false,
                },
                _ => Forbid::none(),
            };
            let right = self.expr_bp(lbp + 1, child)?;
            let span = Span {
                start: self.expr_span(left).start,
                end: self.expr_span(right).end,
            };
            left = self.push_expr(span, ExprKind::Binary { op, left, right });
        }
        Ok(left)
    }

    fn atom(&mut self) -> PResult<ExprId> {
        match self.peek().kind {
            T::Bang | T::Minus | T::Plus => {
                self.enter()?;
                let tok = self.bump();
                let op = match tok.kind {
                    T::Bang => UnaryOp::Not,
                    T::Minus => UnaryOp::Neg,
                    _ => UnaryOp::Pos,
                };
                let arg = self.atom()?;
                self.depth -= 1;
                let span = Span {
                    start: tok.span.start,
                    end: self.expr_span(arg).end,
                };
                Ok(self.push_expr(span, ExprKind::Unary { op, arg }))
            }
            _ => {
                let primary = self.primary()?;
                self.postfix(primary)
            }
        }
    }

    fn primary(&mut self) -> PResult<ExprId> {
        let tok = self.peek();
        match tok.kind {
            T::Keyword(Kw::Null) => {
                self.bump();
                Ok(self.push_expr(tok.span, ExprKind::Literal(Literal::Null)))
            }
            T::Keyword(Kw::True) => {
                self.bump();
                Ok(self.push_expr(tok.span, ExprKind::Literal(Literal::Bool(true))))
            }
            T::Keyword(Kw::False) => {
                self.bump();
                Ok(self.push_expr(tok.span, ExprKind::Literal(Literal::Bool(false))))
            }
            T::Keyword(Kw::InTransaction) | T::Keyword(Kw::TransactionLevel) => {
                self.bump();
                let name = Ident {
                    text: match tok.kind {
                        T::Keyword(k) => k.text().into(),
                        _ => "".into(),
                    },
                    span: tok.span,
                };
                if !self.at(T::LParen) {
                    return Err(Box::new(
                        Error::new(
                            ErrorKind::Syntax,
                            format!("{} is a call", name.text),
                            tok.span,
                        )
                        .with_hint(format!("write {}()", name.text)),
                    ));
                }
                Ok(self.push_expr(tok.span, ExprKind::Name(name)))
            }
            T::Ident => {
                let name = self.ident()?;
                let span = name.span;
                Ok(self.push_expr(span, ExprKind::Name(name)))
            }
            T::Number => {
                self.bump();
                let text = self.text(tok).into();
                Ok(self.push_expr(tok.span, ExprKind::Literal(Literal::Number(text))))
            }
            T::String => {
                self.bump();
                let text = self.unescape_string(tok)?;
                Ok(self.push_expr(tok.span, ExprKind::Literal(Literal::String(text))))
            }
            T::LParen => {
                self.bump();
                let inner = self.parse_expr()?;
                let close = self.expect(T::RParen)?;
                let span = Span {
                    start: tok.span.start,
                    end: close.span.end,
                };
                Ok(self.push_expr(span, ExprKind::Paren { inner }))
            }
            T::LBracket => self.parse_array(tok.span.start),
            T::LBrace => self.parse_object(tok.span.start),
            _ => Err(self.unexpected()),
        }
    }

    fn postfix(&mut self, mut left: ExprId) -> PResult<ExprId> {
        loop {
            if self.at(T::LParen) {
                let args = self.parse_args()?;
                let span = Span {
                    start: self.expr_span(left).start,
                    end: self.last_end,
                };
                left = self.push_expr(span, ExprKind::Call { callee: left, args });
            } else if self.eat(T::Dot) {
                let name = self.ident()?;
                let span = Span {
                    start: self.expr_span(left).start,
                    end: name.span.end,
                };
                left = self.push_expr(span, ExprKind::Member { object: left, name });
            } else if self.at(T::LBracket) {
                self.bump();
                let index = self.parse_expr()?;
                let close = self.expect(T::RBracket)?;
                let span = Span {
                    start: self.expr_span(left).start,
                    end: close.span.end,
                };
                left = self.push_expr(
                    span,
                    ExprKind::Index {
                        object: left,
                        index,
                    },
                );
            } else if let Some(done) = self.try_template(left)? {
                left = done;
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_args(&mut self) -> PResult<Vec<ExprId>> {
        self.expect(T::LParen)?;
        let mut args = Vec::new();
        if !self.at(T::RParen) {
            loop {
                args.push(self.parse_expr()?);
                if !self.eat(T::Comma) {
                    break;
                }
                if self.at(T::RParen) {
                    break;
                }
            }
        }
        self.expect(T::RParen)?;
        Ok(args)
    }

    fn parse_array(&mut self, start: u32) -> PResult<ExprId> {
        self.enter()?;
        self.bump();
        let mut elems = Vec::new();
        if !self.at(T::RBracket) {
            loop {
                elems.push(self.parse_expr()?);
                if !self.eat(T::Comma) {
                    break;
                }
                if self.at(T::RBracket) {
                    break;
                }
            }
        }
        let close = self.expect(T::RBracket)?;
        self.depth -= 1;
        Ok(self.push_expr(
            Span {
                start,
                end: close.span.end,
            },
            ExprKind::Array { elems },
        ))
    }

    fn parse_object(&mut self, start: u32) -> PResult<ExprId> {
        self.enter()?;
        self.bump();
        let mut fields = Vec::new();
        while !self.at(T::RBrace) && !self.at(T::Eof) {
            let name = self.ident()?;
            let (shorthand, value) = if self.eat(T::Colon) {
                (false, self.parse_expr()?)
            } else {
                let value = self.push_expr(
                    name.span,
                    ExprKind::Name(Ident {
                        text: name.text.clone(),
                        span: name.span,
                    }),
                );
                (true, value)
            };
            fields.push(ObjectField {
                name,
                shorthand,
                value,
            });
            if !self.eat(T::Comma) {
                break;
            }
        }
        let close = self.expect(T::RBrace)?;
        self.depth -= 1;
        Ok(self.push_expr(
            Span {
                start,
                end: close.span.end,
            },
            ExprKind::Object { fields },
        ))
    }

    /// `tag<Type>`...`` or `` tag`...` ``. A bare `<` that is not a template is left for the
    /// comparison operator: the position and the depth are restored.
    fn try_template(&mut self, tag: ExprId) -> PResult<Option<ExprId>> {
        if matches!(self.peek().kind, T::TemplateChunk { opening: true, .. }) {
            return Ok(Some(self.finish_template(tag, None)?));
        }
        if !self.at(T::Lt) {
            return Ok(None);
        }
        let saved_pos = self.pos;
        let saved_depth = self.depth;
        self.bump();
        let ty = match self.parse_type() {
            Ok(t) => t,
            Err(_) => {
                self.pos = saved_pos;
                self.depth = saved_depth;
                return Ok(None);
            }
        };
        if !self.eat(T::Gt) || !matches!(self.peek().kind, T::TemplateChunk { opening: true, .. }) {
            self.pos = saved_pos;
            self.depth = saved_depth;
            return Ok(None);
        }
        Ok(Some(self.finish_template(tag, Some(ty))?))
    }

    fn finish_template(&mut self, tag: ExprId, ty: Option<TypeId>) -> PResult<ExprId> {
        let start = self.expr_span(tag).start;
        let mut parts = Vec::new();
        loop {
            let tok = self.peek();
            let continues = match tok.kind {
                T::TemplateChunk { continues, .. } => continues,
                _ => return Err(self.unexpected()),
            };
            self.bump();
            parts.push(TemplatePart::Text(self.unescape_template(tok)?));
            if !continues {
                break;
            }
            parts.push(TemplatePart::Expr(self.parse_expr()?));
        }
        let end = self.peek().span.start.max(self.last_end);
        Ok(self.push_expr(Span { start, end }, ExprKind::Template { tag, ty, parts }))
    }

    fn infix(&self) -> Option<(BinaryOp, u8)> {
        Some(match self.peek().kind {
            T::QuestionQuestion => (BinaryOp::Nullish, BP_NULLISH),
            T::OrOr => (BinaryOp::Or, BP_OR),
            T::AndAnd => (BinaryOp::And, BP_AND),
            T::EqEq => (BinaryOp::Eq, BP_CMP),
            T::NotEq => (BinaryOp::NotEq, BP_CMP),
            T::Lt => (BinaryOp::Lt, BP_CMP),
            T::Gt => (BinaryOp::Gt, BP_CMP),
            T::LtEq => (BinaryOp::LtEq, BP_CMP),
            T::GtEq => (BinaryOp::GtEq, BP_CMP),
            T::Plus => (BinaryOp::Add, BP_ADD),
            T::Minus => (BinaryOp::Sub, BP_ADD),
            T::Star => (BinaryOp::Mul, BP_MUL),
            T::Slash => (BinaryOp::Div, BP_MUL),
            T::Percent => (BinaryOp::Rem, BP_MUL),
            _ => return None,
        })
    }

    // -- types ------------------------------------------------------------------------------

    fn parse_type(&mut self) -> PResult<TypeId> {
        self.enter()?;
        let id = self.type_inner()?;
        self.depth -= 1;
        Ok(id)
    }

    fn type_inner(&mut self) -> PResult<TypeId> {
        let start = self.peek().span.start;
        let mut id = if self.at(T::LBrace) {
            self.object_type()?
        } else {
            self.named_type()?
        };
        loop {
            if self.eat(T::Question) {
                let span = Span {
                    start,
                    end: self.last_end,
                };
                id = self.push_type(span, TypeKind::Nullable { inner: id });
            } else if self.at(T::LBracket) {
                self.bump();
                let close = self.expect(T::RBracket)?;
                let span = Span {
                    start,
                    end: close.span.end,
                };
                id = self.push_type(span, TypeKind::Array { elem: id });
            } else {
                break;
            }
        }
        Ok(id)
    }

    fn named_type(&mut self) -> PResult<TypeId> {
        let first = self.ident()?;
        let start = first.span.start;
        let mut name = vec![first];
        while self.eat(T::Dot) {
            name.push(self.ident()?);
        }
        let end = self.last_end;
        Ok(self.push_type(Span { start, end }, TypeKind::Named { name }))
    }

    fn object_type(&mut self) -> PResult<TypeId> {
        let open = self.expect(T::LBrace)?;
        let mut fields = Vec::new();
        while !self.at(T::RBrace) && !self.at(T::Eof) {
            let name = self.ident()?;
            self.expect(T::Colon)?;
            let ty = self.parse_type()?;
            fields.push(TypeField { name, ty });
            if !self.eat(T::Comma) {
                break;
            }
        }
        let close = self.expect(T::RBrace)?;
        Ok(self.push_type(
            Span {
                start: open.span.start,
                end: close.span.end,
            },
            TypeKind::Object { fields },
        ))
    }

    // -- tokens -----------------------------------------------------------------------------

    fn enter(&mut self) -> PResult<()> {
        self.depth += 1;
        if self.depth > self.max_depth {
            Err(self.too_deep())
        } else {
            Ok(())
        }
    }

    fn check_chain(&self, chain: u32) -> PResult<()> {
        if self.depth.saturating_add(chain) > self.max_depth {
            Err(self.too_deep())
        } else {
            Ok(())
        }
    }

    fn too_deep(&self) -> Box<Error> {
        Box::new(Error::new(
            ErrorKind::TooDeep,
            format!("program is nested too deeply (limit {})", self.max_depth),
            self.peek().span,
        ))
    }

    fn mix_error(&self) -> Box<Error> {
        Box::new(Error::new(
            ErrorKind::Syntax,
            "parentheses are required to mix \"??\" with \"&&\" or \"||\"",
            self.peek().span,
        ))
    }

    fn peek(&self) -> Token {
        self.toks.get(self.pos).copied().unwrap_or(self.eof)
    }

    fn at(&self, kind: T) -> bool {
        self.peek().kind == kind
    }

    fn at_kw(&self, kw: Kw) -> bool {
        matches!(self.peek().kind, T::Keyword(k) if k == kw)
    }

    fn eat(&mut self, kind: T) -> bool {
        if self.at(kind) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn eat_kw(&mut self, kw: Kw) -> bool {
        if self.at_kw(kw) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn bump(&mut self) -> Token {
        let t = self.peek();
        if self.pos < self.toks.len() {
            self.pos += 1;
        }
        self.last_end = t.span.end;
        t
    }

    fn expect(&mut self, kind: T) -> PResult<Token> {
        if self.at(kind) {
            Ok(self.bump())
        } else {
            Err(self.unexpected())
        }
    }

    fn expect_kw(&mut self, kw: Kw) -> PResult<Token> {
        if self.at_kw(kw) {
            Ok(self.bump())
        } else {
            Err(self.unexpected())
        }
    }

    fn expect_semi(&mut self) -> PResult<()> {
        if self.eat(T::Semicolon) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn ident(&mut self) -> PResult<Ident> {
        let t = self.peek();
        if t.kind != T::Ident {
            return Err(self.unexpected());
        }
        self.bump();
        Ok(Ident {
            text: self.text(t).into(),
            span: t.span,
        })
    }

    fn text(&self, t: Token) -> &'a str {
        t.text(self.src)
    }

    fn span_from(&self, start: u32) -> Span {
        Span {
            start,
            end: self.last_end.max(start),
        }
    }

    fn unexpected(&self) -> Box<Error> {
        let t = self.peek();
        Box::new(match t.kind {
            T::Error => self
                .lex_err
                .clone()
                .unwrap_or_else(|| error::syntax_near(self.src.as_bytes(), t.span)),
            T::Eof => Error::new(ErrorKind::Syntax, "syntax error at end of input", t.span),
            _ => {
                let mut e = error::syntax_near(self.src.as_bytes(), t.span);
                if let Some(hint) = self.did_you_mean() {
                    e = e.with_hint(format!("Did you mean \"{hint}\"?"));
                }
                e
            }
        })
    }

    fn did_you_mean(&self) -> Option<&'static str> {
        let prev = self
            .pos
            .checked_sub(1)
            .and_then(|i| self.toks.get(i))
            .copied();
        [Some(self.peek()), prev]
            .into_iter()
            .flatten()
            .filter(|t| t.kind == T::Ident)
            .find_map(|t| suggest(self.text(t)))
    }

    // -- arena ------------------------------------------------------------------------------

    fn push_expr(&mut self, span: Span, kind: ExprKind) -> ExprId {
        let id = ExprId(fresh(self.ast.exprs.len()));
        self.ast.exprs.push(Expr { span, kind });
        id
    }

    fn push_stmt(&mut self, span: Span, kind: StmtKind) -> StmtId {
        let id = StmtId(fresh(self.ast.stmts.len()));
        self.ast.stmts.push(Stmt { span, kind });
        id
    }

    fn push_block(&mut self, span: Span, stmts: Vec<StmtId>, tail: Option<ExprId>) -> BlockId {
        let id = BlockId(fresh(self.ast.blocks.len()));
        self.ast.blocks.push(Block { span, stmts, tail });
        id
    }

    fn push_type(&mut self, span: Span, kind: TypeKind) -> TypeId {
        let id = TypeId(fresh(self.ast.types.len()));
        self.ast.types.push(TypeExpr { span, kind });
        id
    }

    fn expr_span(&self, id: ExprId) -> Span {
        self.ast.expr(id).map(|e| e.span).unwrap_or_default()
    }

    fn expr_is_logical(&self, id: ExprId) -> bool {
        matches!(
            self.ast.expr(id).map(|e| &e.kind),
            Some(ExprKind::Binary { op, .. }) if op.is_logical()
        )
    }

    fn expr_is_nullish(&self, id: ExprId) -> bool {
        matches!(
            self.ast.expr(id).map(|e| &e.kind),
            Some(ExprKind::Binary {
                op: BinaryOp::Nullish,
                ..
            })
        )
    }

    fn expr_is_comparison(&self, id: ExprId) -> bool {
        matches!(
            self.ast.expr(id).map(|e| &e.kind),
            Some(ExprKind::Binary { op, .. }) if op.is_comparison()
        )
    }

    fn is_lvalue(&self, id: ExprId) -> bool {
        matches!(
            self.ast.expr(id).map(|e| &e.kind),
            Some(ExprKind::Name(_) | ExprKind::Member { .. } | ExprKind::Index { .. })
        )
    }

    fn unescape_string(&self, tok: Token) -> PResult<Box<str>> {
        let raw = self.text(tok).as_bytes();
        if raw.len() < 2 {
            return Err(Box::new(error::lexical("unterminated string", tok.span)));
        }
        let inner = raw.get(1..raw.len() - 1).unwrap_or(&[]);
        unescape(inner, tok.span.start + 1, false)
    }

    fn unescape_template(&self, tok: Token) -> PResult<Box<str>> {
        unescape(self.text(tok).as_bytes(), tok.span.start, true)
    }
}

fn unescape(inner: &[u8], base: u32, template: bool) -> PResult<Box<str>> {
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        let b = inner[i];
        if b != b'\\' {
            let w = utf8_width(b).min(inner.len() - i);
            out.extend_from_slice(inner.get(i..i + w).unwrap_or(&[]));
            i += w;
            continue;
        }
        let esc_at = base + u32::try_from(i).unwrap_or(0);
        i += 1;
        let Some(n) = inner.get(i).copied() else {
            return Err(Box::new(error::lexical(
                "unterminated escape",
                Span {
                    start: esc_at,
                    end: esc_at + 1,
                },
            )));
        };
        i += 1;
        let ch = match n {
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'\\' => b'\\',
            b'\'' | b'"' => n,
            b'`' | b'$' if template => n,
            _ => {
                return Err(Box::new(error::lexical(
                    "invalid escape",
                    Span {
                        start: esc_at,
                        end: esc_at + 2,
                    },
                )));
            }
        };
        out.push(ch);
    }
    match String::from_utf8(out) {
        Ok(s) => Ok(s.into_boxed_str()),
        Err(_) => Err(Box::new(error::lexical(
            "invalid string",
            Span {
                start: base,
                end: base,
            },
        ))),
    }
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

fn suggest(word: &str) -> Option<&'static str> {
    if word.len() < 3 {
        return None;
    }
    let limit = if word.len() <= 4 { 1 } else { 2 };
    crate::keywords::KEYWORDS
        .iter()
        .map(|(text, _)| (edit_distance(word.as_bytes(), text.as_bytes()), *text))
        .filter(|(d, _)| *d > 0 && *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, text)| text)
}

/// Optimal string alignment (insert, delete, substitute, adjacent swap).
fn edit_distance(a: &[u8], b: &[u8]) -> usize {
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    let Some(first) = d.first_mut() else {
        return a.len();
    };
    for (j, cell) in first.iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
        }
    }
    d[a.len()][b.len()]
}
