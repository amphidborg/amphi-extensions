//! The syntax tree, stored in an arena (the same reason as `amphi-sql`: one drop for the whole
//! tree, and a deep body cannot overflow the stack while the tree is freed). The depth limit
//! then only has to protect the parser and the printer.
//!
//! The tree knows no catalog. `int?[]` is a shape of names and suffixes. `db.orders.insert(...)`
//! is a member and a call. Resolution is a later crate.

/// Byte range into the source. Line and column are computed only when an error is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

macro_rules! id {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name(pub u32);
    };
}

id!(
    /// Index into [`Ast::exprs`].
    ExprId
);
id!(
    /// Index into [`Ast::stmts`].
    StmtId
);
id!(
    /// Index into [`Ast::blocks`].
    BlockId
);
id!(
    /// Index into [`Ast::types`].
    TypeId
);

/// A name as written. Case is significant; there is no quoting form (a name that is not an
/// identifier is an index: `db["meu-recurso"]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ident {
    pub text: Box<str>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Literal {
    Null,
    Bool(bool),
    /// Digits as written (`1`, `1.5`, `1e10`). The checker picks `int` or `decimal`.
    Number(Box<str>),
    String(Box<str>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    /// `!`
    Not,
    /// Prefix `-`
    Neg,
    /// Prefix `+`
    Pos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    NotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    And,
    Or,
    /// `??`
    Nullish,
}

impl BinaryOp {
    pub fn text(self) -> &'static str {
        match self {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Rem => "%",
            BinaryOp::Eq => "==",
            BinaryOp::NotEq => "!=",
            BinaryOp::Lt => "<",
            BinaryOp::Gt => ">",
            BinaryOp::LtEq => "<=",
            BinaryOp::GtEq => ">=",
            BinaryOp::And => "&&",
            BinaryOp::Or => "||",
            BinaryOp::Nullish => "??",
        }
    }

    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::Gt
                | BinaryOp::LtEq
                | BinaryOp::GtEq
        )
    }

    pub fn is_logical(self) -> bool {
        matches!(self, BinaryOp::And | BinaryOp::Or)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expr {
    pub span: Span,
    pub kind: ExprKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectField {
    pub name: Ident,
    /// `true` when the source wrote `{ name }` rather than `{ name: expr }`.
    pub shorthand: bool,
    pub value: ExprId,
}

/// One piece of a tagged template, in order. A template always starts and ends with a
/// [`TemplatePart::Text`], which may be empty (`${a}${b}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplatePart {
    Text(Box<str>),
    Expr(ExprId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExprKind {
    Literal(Literal),
    Name(Ident),
    Unary {
        op: UnaryOp,
        arg: ExprId,
    },
    Binary {
        op: BinaryOp,
        left: ExprId,
        right: ExprId,
    },
    /// Parentheses the source actually wrote. Kept so `(a || b) ?? c` is not the same tree as
    /// the mix the parser rejects.
    Paren {
        inner: ExprId,
    },
    Call {
        callee: ExprId,
        args: Vec<ExprId>,
    },
    Member {
        object: ExprId,
        name: Ident,
    },
    Index {
        object: ExprId,
        index: ExprId,
    },
    /// `expr as Type`. The type is still a name.
    Cast {
        arg: ExprId,
        ty: TypeId,
    },
    Object {
        fields: Vec<ObjectField>,
    },
    Array {
        elems: Vec<ExprId>,
    },
    /// `sql<orders[]>`select ${id}``. `ty` is the `<...>` argument, absent for `` tag`...` ``.
    Template {
        tag: ExprId,
        ty: Option<TypeId>,
        parts: Vec<TemplatePart>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stmt {
    pub span: Span,
    pub kind: StmtKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Else {
    /// `else if`
    If(StmtId),
    Block(BlockId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catch {
    pub name: Ident,
    pub body: BlockId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StmtKind {
    /// `let` (`mutable`) or `const`.
    Decl {
        mutable: bool,
        name: Ident,
        ty: Option<TypeId>,
        init: Option<ExprId>,
    },
    Assign {
        target: ExprId,
        value: ExprId,
    },
    /// A direct SQL command statement. The SQL parser/binder runs in the checker/host.
    SqlCommand {
        sql: Box<str>,
    },
    /// A scalar SELECT whose one-column result is assigned to a mutable local.
    SqlInto {
        sql: Box<str>,
        source_sql: Box<str>,
        target: Ident,
    },
    If {
        cond: ExprId,
        then_body: BlockId,
        else_branch: Option<Else>,
    },
    While {
        cond: ExprId,
        body: BlockId,
    },
    /// `for (const name of expr)`
    For {
        name: Ident,
        iter: ExprId,
        body: BlockId,
    },
    Try {
        body: BlockId,
        catch: Option<Catch>,
        finally: Option<BlockId>,
    },
    Transaction {
        body: BlockId,
    },
    AfterCommit {
        body: BlockId,
    },
    Return {
        value: Option<ExprId>,
    },
    /// `RETURN QUERY <select>` in a set-returning function.
    ReturnQuery {
        sql: Box<str>,
    },
    Throw {
        value: ExprId,
    },
    Break,
    Continue,
    /// An expression followed by `;`. The value is discarded. A block's final expression
    /// without `;` is [`Block::tail`], not this.
    Expr {
        expr: ExprId,
    },
    /// `type Name = ...;`
    Type {
        name: Ident,
        ty: TypeId,
    },
}

/// `{ ... }` or the top-level body, which has no braces. `tail` is the final expression
/// without a semicolon; it is the value of the block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub span: Span,
    pub stmts: Vec<StmtId>,
    pub tail: Option<ExprId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeField {
    pub name: Ident,
    pub ty: TypeId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeExpr {
    pub span: Span,
    pub kind: TypeKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeKind {
    /// `schema.name`, before suffixes.
    Named {
        name: Vec<Ident>,
    },
    /// `T?`
    Nullable {
        inner: TypeId,
    },
    /// `T[]`
    Array {
        elem: TypeId,
    },
    Object {
        fields: Vec<TypeField>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ast {
    pub exprs: Vec<Expr>,
    pub stmts: Vec<Stmt>,
    pub blocks: Vec<Block>,
    pub types: Vec<TypeExpr>,
}

impl Ast {
    pub fn expr(&self, id: ExprId) -> Option<&Expr> {
        self.exprs.get(id.0 as usize)
    }

    pub fn stmt(&self, id: StmtId) -> Option<&Stmt> {
        self.stmts.get(id.0 as usize)
    }

    pub fn block(&self, id: BlockId) -> Option<&Block> {
        self.blocks.get(id.0 as usize)
    }

    pub fn ty(&self, id: TypeId) -> Option<&TypeExpr> {
        self.types.get(id.0 as usize)
    }
}
