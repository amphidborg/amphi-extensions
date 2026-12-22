//! AST back to source text, for the round-trip tests and for diagnostics.
//!
//! Why: every compound expression is wrapped in parentheses, so the text does not depend on
//! the precedence table. Printing, parsing and printing again is then a check of the tree
//! shape: a different grouping would print differently the second time.
//!
//! Impact: the text is accepted by this parser. It is not a format to store. The walk is as
//! deep as the tree, which the parser refuses to build past the depth limit.

use crate::ast::*;

pub fn to_pl(ast: &Ast, body: BlockId) -> String {
    let mut p = Printer {
        ast,
        out: String::new(),
        indent: 0,
    };
    p.block_body(body);
    p.out
}

struct Printer<'a> {
    ast: &'a Ast,
    out: String,
    indent: usize,
}

impl Printer<'_> {
    fn push_indent(&mut self) {
        for _ in 0..self.indent {
            self.out.push_str("    ");
        }
    }

    fn block_body(&mut self, id: BlockId) {
        let Some(block) = self.ast.block(id) else {
            return;
        };
        let stmts = block.stmts.clone();
        let tail = block.tail;
        for stmt in stmts {
            self.push_indent();
            self.stmt(stmt);
            self.out.push('\n');
        }
        if let Some(expr) = tail {
            self.push_indent();
            self.expr(expr);
            self.out.push('\n');
        }
    }

    fn braced(&mut self, id: BlockId) {
        let empty = self
            .ast
            .block(id)
            .is_some_and(|b| b.stmts.is_empty() && b.tail.is_none());
        if empty {
            self.out.push_str("{}");
            return;
        }
        self.out.push_str("{\n");
        self.indent += 1;
        self.block_body(id);
        self.indent -= 1;
        self.push_indent();
        self.out.push('}');
    }

    fn stmt(&mut self, id: StmtId) {
        let Some(kind) = self.ast.stmt(id).map(|s| s.kind.clone()) else {
            self.out.push('?');
            return;
        };
        match kind {
            StmtKind::Decl {
                mutable,
                name,
                ty,
                init,
            } => {
                self.out.push_str(if mutable { "let " } else { "const " });
                self.out.push_str(&name.text);
                if let Some(ty) = ty {
                    self.out.push_str(": ");
                    self.ty(ty);
                }
                if let Some(init) = init {
                    self.out.push_str(" = ");
                    self.expr(init);
                }
                self.out.push(';');
            }
            StmtKind::Assign { target, value } => {
                self.expr(target);
                self.out.push_str(" = ");
                self.expr(value);
                self.out.push(';');
            }
            StmtKind::SqlCommand { sql } => {
                self.out.push_str(&sql);
                self.out.push(';');
            }
            StmtKind::SqlInto { source_sql, .. } => {
                self.out.push_str(&source_sql);
                self.out.push(';');
            }
            StmtKind::If {
                cond,
                then_body,
                else_branch,
            } => {
                self.out.push_str("if (");
                self.expr(cond);
                self.out.push_str(") ");
                self.braced(then_body);
                if let Some(branch) = else_branch {
                    self.out.push_str(" else ");
                    match branch {
                        Else::If(stmt) => self.stmt(stmt),
                        Else::Block(block) => self.braced(block),
                    }
                }
            }
            StmtKind::While { cond, body } => {
                self.out.push_str("while (");
                self.expr(cond);
                self.out.push_str(") ");
                self.braced(body);
            }
            StmtKind::For { name, iter, body } => {
                self.out.push_str("for (const ");
                self.out.push_str(&name.text);
                self.out.push_str(" of ");
                self.expr(iter);
                self.out.push_str(") ");
                self.braced(body);
            }
            StmtKind::Try {
                body,
                catch,
                finally,
            } => {
                self.out.push_str("try ");
                self.braced(body);
                if let Some(catch) = catch {
                    self.out.push_str(" catch (");
                    self.out.push_str(&catch.name.text);
                    self.out.push_str(") ");
                    self.braced(catch.body);
                }
                if let Some(finally) = finally {
                    self.out.push_str(" finally ");
                    self.braced(finally);
                }
            }
            StmtKind::Transaction { body } => {
                self.out.push_str("transaction ");
                self.braced(body);
            }
            StmtKind::AfterCommit { body } => {
                self.out.push_str("afterCommit ");
                self.braced(body);
            }
            StmtKind::Return { value } => {
                self.out.push_str("return");
                if let Some(value) = value {
                    self.out.push(' ');
                    self.expr(value);
                }
                self.out.push(';');
            }
            StmtKind::ReturnQuery { sql } => {
                self.out.push_str("return query ");
                self.out.push_str(&sql);
                self.out.push(';');
            }
            StmtKind::Throw { value } => {
                self.out.push_str("throw ");
                self.expr(value);
                self.out.push(';');
            }
            StmtKind::Break => self.out.push_str("break;"),
            StmtKind::Continue => self.out.push_str("continue;"),
            StmtKind::Expr { expr } => {
                self.expr(expr);
                self.out.push(';');
            }
            StmtKind::Type { name, ty } => {
                self.out.push_str("type ");
                self.out.push_str(&name.text);
                self.out.push_str(" = ");
                self.ty(ty);
                self.out.push(';');
            }
        }
    }

    fn expr(&mut self, id: ExprId) {
        let Some(kind) = self.ast.expr(id).map(|e| e.kind.clone()) else {
            self.out.push('?');
            return;
        };
        match kind {
            ExprKind::Literal(lit) => self.literal(&lit),
            ExprKind::Name(name) => self.out.push_str(&name.text),
            ExprKind::Unary { op, arg } => {
                self.out.push('(');
                self.out.push(match op {
                    UnaryOp::Not => '!',
                    UnaryOp::Neg => '-',
                    UnaryOp::Pos => '+',
                });
                self.expr(arg);
                self.out.push(')');
            }
            ExprKind::Binary { op, left, right } => {
                self.out.push('(');
                self.expr(left);
                self.out.push(' ');
                self.out.push_str(op.text());
                self.out.push(' ');
                self.expr(right);
                self.out.push(')');
            }
            ExprKind::Paren { inner } => self.expr(inner),
            ExprKind::Call { callee, args } => {
                self.expr(callee);
                self.out.push('(');
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.expr(*arg);
                }
                self.out.push(')');
            }
            ExprKind::Member { object, name } => {
                self.expr(object);
                self.out.push('.');
                self.out.push_str(&name.text);
            }
            ExprKind::Index { object, index } => {
                self.expr(object);
                self.out.push('[');
                self.expr(index);
                self.out.push(']');
            }
            ExprKind::Cast { arg, ty } => {
                self.out.push('(');
                self.expr(arg);
                self.out.push_str(" as ");
                self.ty(ty);
                self.out.push(')');
            }
            ExprKind::Object { fields } => self.object(&fields),
            ExprKind::Array { elems } => {
                self.out.push('[');
                for (i, elem) in elems.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.expr(*elem);
                }
                self.out.push(']');
            }
            ExprKind::Template { tag, ty, parts } => {
                self.expr(tag);
                if let Some(ty) = ty {
                    self.out.push('<');
                    self.ty(ty);
                    self.out.push('>');
                }
                self.out.push('`');
                for part in parts {
                    match part {
                        TemplatePart::Text(text) => push_template(&mut self.out, &text),
                        TemplatePart::Expr(expr) => {
                            self.out.push_str("${");
                            self.expr(expr);
                            self.out.push('}');
                        }
                    }
                }
                self.out.push('`');
            }
        }
    }

    fn literal(&mut self, lit: &Literal) {
        match lit {
            Literal::Null => self.out.push_str("null"),
            Literal::Bool(true) => self.out.push_str("true"),
            Literal::Bool(false) => self.out.push_str("false"),
            Literal::Number(n) => self.out.push_str(n),
            Literal::String(s) => push_string(&mut self.out, s),
        }
    }

    fn object(&mut self, fields: &[ObjectField]) {
        if fields.is_empty() {
            self.out.push_str("{}");
            return;
        }
        self.out.push_str("{ ");
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            self.out.push_str(&field.name.text);
            if !field.shorthand {
                self.out.push_str(": ");
                self.expr(field.value);
            }
        }
        self.out.push_str(" }");
    }

    fn ty(&mut self, id: TypeId) {
        let Some(kind) = self.ast.ty(id).map(|t| t.kind.clone()) else {
            self.out.push('?');
            return;
        };
        match kind {
            TypeKind::Named { name } => {
                for (i, part) in name.iter().enumerate() {
                    if i > 0 {
                        self.out.push('.');
                    }
                    self.out.push_str(&part.text);
                }
            }
            TypeKind::Nullable { inner } => {
                self.ty(inner);
                self.out.push('?');
            }
            TypeKind::Array { elem } => {
                self.ty(elem);
                self.out.push_str("[]");
            }
            TypeKind::Object { fields } => {
                if fields.is_empty() {
                    self.out.push_str("{}");
                    return;
                }
                self.out.push_str("{ ");
                for (i, field) in fields.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.out.push_str(&field.name.text);
                    self.out.push_str(": ");
                    self.ty(field.ty);
                }
                self.out.push_str(" }");
            }
        }
    }
}

fn push_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_template(out: &mut String, s: &str) {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                out.push_str("\\\\");
                i += 1;
            }
            '`' => {
                out.push_str("\\`");
                i += 1;
            }
            '$' if chars.get(i + 1) == Some(&'{') => {
                out.push_str("\\${");
                i += 2;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
}
