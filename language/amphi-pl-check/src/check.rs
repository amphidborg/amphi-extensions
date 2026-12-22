//! Walk a parsed body and resolve it (`docs/spec/plamphi-plano.md`, L1).
//!
//! Why: scopes, `T` / `T?`, and `db.*` have to be decided before any interpreter runs. Doing
//! it here, against the catalog trait and a [`SqlBind`] fake, keeps the language testable while
//! the SQL engine is still being built.
//!
//! A `let` keeps the type it was declared with, nullability included. A new value must be
//! assignable to that type (`int` flows into `bigint`, `int?` does not flow into `int`).
//! Narrowing from `if (x != null)` lasts until the end of that branch.

use crate::caps::{Effect, OpKind, capabilities};
use crate::facts::{Action, Facts};
use crate::ir::SlotId;
use crate::sql::{SqlBind, SqlParameter, SqlRequest};
use crate::ty::{Dependency, Ty, TyKind};
use crate::{Oid, PlCatalog, Span};
use crate::{Relation, TypeInfo};
use amphi_pl_syntax::{
    Ast, BinaryOp, BlockId, Else, ExprId, ExprKind, Literal, ObjectField, StmtId, StmtKind,
    TemplatePart, TypeId, TypeKind, UnaryOp,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// What [`check`] needs. `search_path` is the session's, because the catalog trait has no
/// session of its own. `result` is the signature's return type; `None` means "whatever the
/// body ends with".
pub struct Env<'a> {
    pub catalog: &'a dyn PlCatalog,
    pub search_path: &'a [Oid],
    pub sql: &'a mut dyn SqlBind,
    pub params: Vec<(String, Ty)>,
    pub result: Option<Ty>,
}

impl fmt::Debug for Env<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Env")
            .field("params", &self.params)
            .field("result", &self.result)
            .finish_non_exhaustive()
    }
}

/// A body that type-checked. `deps` is sorted and has no duplicates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub deps: Vec<Dependency>,
    pub result: Ty,
    pub warnings: Vec<Warning>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warning {
    pub message: String,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckError {
    pub message: String,
    pub span: Span,
}

impl CheckError {
    pub fn new(message: impl Into<String>, span: Span) -> Self {
        Self {
            message: message.into(),
            span,
        }
    }
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CheckError {}

type Out<T> = Result<T, CheckError>;

/// Parse `src` and resolve it. A syntax error comes back as a [`CheckError`] with the same span.
pub fn check(src: &str, env: &mut Env<'_>) -> Result<Checked, CheckError> {
    Ok(analyze(src, env)?.checked)
}

/// What [`check`] returns, plus the facts [`crate::lower`] reads. Not part of the L1 result:
/// a caller of [`check`] never sees the slots.
#[derive(Debug)]
pub(crate) struct Analysis {
    pub ast: Ast,
    pub body: BlockId,
    pub facts: Facts,
    pub checked: Checked,
}

/// Parse and resolve `src`. The lowerer calls this so it does not check the body a second time.
pub(crate) fn analyze(src: &str, env: &mut Env<'_>) -> Result<Analysis, CheckError> {
    let parsed = amphi_pl_syntax::parse(src).map_err(|e| CheckError::new(e.message, e.span))?;
    let mut checker = Checker {
        ast: &parsed.ast,
        catalog: env.catalog,
        search_path: env.search_path,
        sql: &mut *env.sql,
        scopes: Vec::new(),
        aliases: Vec::new(),
        deps: BTreeSet::new(),
        warnings: Vec::new(),
        loops: 0,
        in_finally: false,
        in_after_commit: false,
        params: env.params.clone(),
        expected: env.result.clone(),
        facts: Facts::default(),
        last_slot: SlotId(0),
    };
    if let Some(result) = checker.expected.clone() {
        checker.depend_ty(&result);
    }
    let result = checker.finish(parsed.body)?;
    let Checker {
        facts,
        deps,
        warnings,
        ..
    } = checker;
    Ok(Analysis {
        ast: parsed.ast,
        body: parsed.body,
        facts,
        checked: Checked {
            deps: deps.into_iter().collect(),
            result,
            warnings,
        },
    })
}

struct Binding {
    ty: Ty,
    mutable: bool,
    slot: SlotId,
}

struct Typed {
    ty: Ty,
    /// Set only for a non-null `int` or `bigint` whose value is known.
    int: Option<i128>,
}

enum Sem {
    Value(Typed),
    /// The bare name `db`, when nothing local shadows it.
    Root,
    Schema(Oid),
    Resource(Oid),
    /// `db.orders.get`, still waiting for the call.
    Op {
        rel: Oid,
        name: String,
    },
}

enum Found {
    None,
    Schema(Oid),
    Relation(Oid),
}

struct KeyCol {
    attno: u16,
    type_oid: Oid,
}

struct Checker<'a> {
    ast: &'a Ast,
    catalog: &'a dyn PlCatalog,
    search_path: &'a [Oid],
    sql: &'a mut dyn SqlBind,
    scopes: Vec<BTreeMap<String, Binding>>,
    aliases: Vec<BTreeMap<String, Ty>>,
    deps: BTreeSet<Dependency>,
    warnings: Vec<Warning>,
    loops: u32,
    in_finally: bool,
    in_after_commit: bool,
    params: Vec<(String, Ty)>,
    expected: Option<Ty>,
    facts: Facts,
    /// The slot [`declare`](Self::declare) just allocated.
    last_slot: SlotId,
}

impl<'a> Checker<'a> {
    fn finish(&mut self, body: BlockId) -> Out<Ty> {
        self.with_scope(|c| {
            c.bind_params()?;
            let found_ty = c.require_scalar(&["bool"], Span::default())?;
            c.declare("FOUND", Span::default(), found_ty, false)?;
            c.facts.found_slot = Some(c.last_slot);
            let row_count_ty = c.require_scalar(&["int8", "bigint"], Span::default())?;
            c.declare("ROW_COUNT", Span::default(), row_count_ty, false)?;
            c.facts.row_count_slot = Some(c.last_slot);
            c.check_block(body, true)
        })
    }

    fn bind_params(&mut self) -> Out<()> {
        let params = std::mem::take(&mut self.params);
        for (name, ty) in params {
            if is_status_name(&name) {
                return Err(self.error(
                    Span::default(),
                    format!("{name} is a reserved PLAmphi status name"),
                ));
            }
            self.depend_ty(&ty);
            // A BEFORE ROW trigger edits the row it returns, so `NEW` is the one parameter
            // that can be assigned.
            let assignable = name == "NEW";
            self.declare(&name, Span::default(), ty, assignable)?;
        }
        Ok(())
    }

    // -- statements ----------------------------------------------------------------------

    fn check_block(&mut self, id: BlockId, root: bool) -> Out<Ty> {
        let block = self.ast.block(id).cloned().ok_or_else(|| self.broken())?;
        self.with_scope(|c| {
            for stmt in &block.stmts {
                c.check_stmt(*stmt)?;
            }
            let terminates = c.block_terminates(id);
            c.block_result(block.tail, root, terminates)
        })
    }

    fn block_result(&mut self, tail: Option<ExprId>, root: bool, terminates: bool) -> Out<Ty> {
        let Some(tail) = tail else {
            return self.missing_tail(root, terminates);
        };
        let span = self.span_of(tail);
        let expected = if root { self.expected.clone() } else { None };
        let value = self.eval_value(tail, expected.clone())?;
        if root && let Some(exp) = &expected {
            return self.require_result(&value.ty, exp, span);
        }
        Ok(value.ty)
    }

    /// Whether the last statement guarantees that control cannot fall through the block.
    /// This deliberately stays conservative: loops and try/finally need path-sensitive flow
    /// analysis before they can prove a function result complete.
    fn block_terminates(&self, id: BlockId) -> bool {
        let Some(block) = self.ast.block(id) else {
            return false;
        };
        if block.tail.is_some() {
            return false;
        }
        block
            .stmts
            .last()
            .is_some_and(|stmt| self.stmt_terminates(*stmt))
    }

    fn stmt_terminates(&self, id: StmtId) -> bool {
        let Some(stmt) = self.ast.stmt(id) else {
            return false;
        };
        match &stmt.kind {
            StmtKind::Return { .. } | StmtKind::Throw { .. } => true,
            StmtKind::If {
                then_body,
                else_branch: Some(else_branch),
                ..
            } => {
                self.block_terminates(*then_body)
                    && match else_branch {
                        Else::If(stmt) => self.stmt_terminates(*stmt),
                        Else::Block(block) => self.block_terminates(*block),
                    }
            }
            StmtKind::Transaction { body } => self.block_terminates(*body),
            _ => false,
        }
    }

    fn missing_tail(&self, root: bool, terminates: bool) -> Out<Ty> {
        if root
            && let Some(exp) = &self.expected
            && exp.kind != TyKind::Void
        {
            if terminates {
                return Ok(exp.clone());
            }
            return Err(self.error(Span::default(), "missing result"));
        }
        Ok(self.expected.clone().unwrap_or_else(Ty::void))
    }

    fn require_result(&mut self, got: &Ty, exp: &Ty, span: Span) -> Out<Ty> {
        let void_ok = exp.kind == TyKind::Void && got.kind == TyKind::Void;
        let value_ok = exp.kind != TyKind::Void && self.assignable(got, exp);
        if void_ok || value_ok {
            Ok(exp.clone())
        } else {
            Err(self.mismatch(span, got, exp))
        }
    }

    fn check_stmt(&mut self, id: StmtId) -> Out<()> {
        let stmt = self.ast.stmt(id).cloned().ok_or_else(|| self.broken())?;
        let span = stmt.span;
        match stmt.kind {
            StmtKind::Decl {
                mutable,
                name,
                ty,
                init,
            } => {
                if is_status_name(&name.text) {
                    return Err(self.error(
                        name.span,
                        format!("{} is a reserved PLAmphi status name", name.text),
                    ));
                }
                let Some(init) = init else {
                    return Err(self.error(span, "a declaration needs a value"));
                };
                let annotated = match ty {
                    Some(t) => Some(self.resolve_type(t)?),
                    None => None,
                };
                let value = self.eval_value(init, annotated.clone())?;
                if value.ty.kind == TyKind::Void {
                    return Err(self.error(span, "void value cannot be used here"));
                }
                let bound = if let Some(ann) = annotated {
                    if !self.assignable(&value.ty, &ann) {
                        return Err(self.mismatch(span, &value.ty, &ann));
                    }
                    ann
                } else {
                    value.ty
                };
                self.declare(&name.text, name.span, bound, mutable)?;
                self.facts.decl_slot.insert(id.0, self.last_slot);
                Ok(())
            }
            StmtKind::Assign { target, value } => self.check_assign(target, value, span),
            StmtKind::SqlCommand { sql } => {
                let mut visible = BTreeMap::new();
                for scope in &self.scopes {
                    for (name, binding) in scope {
                        if matches!(&binding.ty.kind, TyKind::Scalar(_)) {
                            visible.insert(name.clone(), (binding.ty.clone(), binding.slot));
                        }
                    }
                }
                let parameters = visible
                    .iter()
                    .map(|(name, (ty, _))| SqlParameter {
                        name: name.clone(),
                        ty: ty.clone(),
                    })
                    .collect::<Vec<_>>();
                let bound = self
                    .sql
                    .bind_command(&sql, &parameters, false)
                    .map_err(|message| self.error(span, message))?;
                if !bound.result_columns.is_empty() {
                    return Err(self.error(span, "SQL command result requires INTO"));
                }
                let slots = bound
                    .params
                    .iter()
                    .map(|name| {
                        visible
                            .get(name)
                            .map(|(_, slot)| *slot)
                            .ok_or_else(|| self.broken())
                    })
                    .collect::<Out<Vec<_>>>()?;
                let found_slot = self.facts.found_slot.ok_or_else(|| self.broken())?;
                let row_count_slot = self.facts.row_count_slot.ok_or_else(|| self.broken())?;
                self.deps.extend(bound.deps);
                self.facts.sql_command.insert(
                    id.0,
                    (bound.sql, bound.effect, slots, found_slot, row_count_slot),
                );
                Ok(())
            }
            StmtKind::SqlInto { sql, target, .. } => self.check_sql_into(id, sql, target, span),
            StmtKind::If {
                cond,
                then_body,
                else_branch,
            } => self.check_if(cond, then_body, else_branch),
            StmtKind::While { cond, body } => self.check_while(cond, body),
            StmtKind::For { name, iter, body } => self.check_for(id, name, iter, body),
            StmtKind::Try {
                body,
                catch,
                finally,
            } => self.check_try(body, catch, finally),
            StmtKind::Transaction { body } => self.check_block(body, false).map(|_| ()),
            StmtKind::AfterCommit { body } => {
                let prev = self.in_after_commit;
                self.in_after_commit = true;
                let result = self.check_block(body, false).map(|_| ());
                self.in_after_commit = prev;
                result
            }
            StmtKind::Return { value } => self.check_return(value, span),
            StmtKind::ReturnQuery { .. } => Err(self.error(
                span,
                "RETURN QUERY is only valid in a table-returning function",
            )),
            StmtKind::Throw { value } => self.check_throw(value, span),
            StmtKind::Break => self.check_jump(true, span),
            StmtKind::Continue => self.check_jump(false, span),
            StmtKind::Expr { expr } => {
                self.eval_value(expr, None)?;
                Ok(())
            }
            StmtKind::Type { name, ty } => {
                if self.lookup_alias(&name.text).is_some()
                    || self.lookup_catalog_type(&name.text).is_some()
                    || !matches!(self.classify_name(&name.text, name.span)?, Found::None)
                {
                    return Err(self.error(name.span, format!("type {} already exists", name.text)));
                }
                let resolved = self.resolve_type(ty)?;
                let Some(scope) = self.aliases.last_mut() else {
                    return Err(self.broken());
                };
                if scope.contains_key(name.text.as_ref()) {
                    return Err(self.error(name.span, format!("type {} already exists", name.text)));
                }
                scope.insert(name.text.to_string(), resolved);
                Ok(())
            }
        }
    }

    fn check_assign(&mut self, target: ExprId, value: ExprId, span: Span) -> Out<()> {
        let target = self.peel(target);
        let expr = self.expr(target)?;
        if let ExprKind::Member {
            object,
            name: field_name,
        } = expr.kind
        {
            return self.check_assign_field(object, &field_name.text, value, span);
        }
        let ExprKind::Name(name) = expr.kind else {
            return Err(self.error(span, "only a local can be assigned"));
        };
        let Some((ty, mutable, slot)) = self
            .binding(&name.text)
            .map(|b| (b.ty.clone(), b.mutable, b.slot))
        else {
            return Err(self.error(name.span, format!("name {} is not declared", name.text)));
        };
        if !mutable {
            return Err(self.error(name.span, format!("const {} cannot be assigned", name.text)));
        }
        self.facts.fill(target, ty.clone(), Some(slot));
        let got = self.eval_value(value, Some(ty.clone()))?;
        if !self.assignable(&got.ty, &ty) {
            return Err(self.mismatch(span, &got.ty, &ty));
        }
        Ok(())
    }

    /// `record.field = value`: the record is a mutable local (or the trigger row `NEW`) and the
    /// field one of its own.
    fn check_assign_field(
        &mut self,
        object: ExprId,
        field: &str,
        value: ExprId,
        span: Span,
    ) -> Out<()> {
        let object = self.peel(object);
        let expr = self.expr(object)?;
        let ExprKind::Name(root) = expr.kind else {
            return Err(self.error(span, "only a local can be assigned"));
        };
        let Some((ty, mutable, slot)) = self
            .binding(&root.text)
            .map(|b| (b.ty.clone(), b.mutable, b.slot))
        else {
            return Err(self.error(root.span, format!("name {} is not declared", root.text)));
        };
        if !mutable {
            return Err(self.error(root.span, format!("const {} cannot be assigned", root.text)));
        }
        if !matches!(ty.kind, TyKind::Object(_)) || ty.nullable {
            return Err(self.error(span, "only a field of a non-null record can be assigned"));
        }
        let Sem::Value(field_ty) = self.field(
            Typed {
                ty: ty.clone(),
                int: None,
            },
            field,
            span,
        )?
        else {
            return Err(self.error(span, "only a field of a record can be assigned"));
        };
        self.facts.fill(object, ty, Some(slot));
        let got = self.eval_value(value, Some(field_ty.ty.clone()))?;
        if !self.assignable(&got.ty, &field_ty.ty) {
            return Err(self.mismatch(span, &got.ty, &field_ty.ty));
        }
        Ok(())
    }

    fn check_sql_into(
        &mut self,
        id: StmtId,
        sql: Box<str>,
        target: amphi_pl_syntax::Ident,
        span: Span,
    ) -> Out<()> {
        let Some((target_ty, mutable, target_slot)) = self
            .binding(&target.text)
            .map(|binding| (binding.ty.clone(), binding.mutable, binding.slot))
        else {
            return Err(self.error(target.span, format!("name {} is not declared", target.text)));
        };
        if !mutable {
            return Err(self.error(
                target.span,
                format!("const {} cannot be assigned by INTO", target.text),
            ));
        }
        if !target_ty.nullable {
            return Err(self.error(
                target.span,
                "INTO target must be nullable because a query can return no rows",
            ));
        }
        let mut visible = BTreeMap::new();
        for scope in &self.scopes {
            for (name, binding) in scope {
                if matches!(&binding.ty.kind, TyKind::Scalar(_)) {
                    visible.insert(name.clone(), (binding.ty.clone(), binding.slot));
                }
            }
        }
        let parameters = visible
            .iter()
            .map(|(name, (ty, _))| SqlParameter {
                name: name.clone(),
                ty: ty.clone(),
            })
            .collect::<Vec<_>>();
        let bound = self
            .sql
            .bind_command(&sql, &parameters, true)
            .map_err(|message| self.error(span, message))?;
        if bound.result_columns.len() != 1 {
            return Err(self.error(
                span,
                format!(
                    "SELECT INTO has one target but SQL returns {} columns",
                    bound.result_columns.len()
                ),
            ));
        }
        let result_ty = bound.result_columns[0].1.clone().nullable();
        if !self.assignable(&result_ty, &target_ty) {
            return Err(self.mismatch(target.span, &result_ty, &target_ty));
        }
        let params = bound
            .params
            .iter()
            .map(|name| {
                visible
                    .get(name)
                    .map(|(_, slot)| *slot)
                    .ok_or_else(|| self.broken())
            })
            .collect::<Out<Vec<_>>>()?;
        let found_slot = self.facts.found_slot.ok_or_else(|| self.broken())?;
        let row_count_slot = self.facts.row_count_slot.ok_or_else(|| self.broken())?;
        self.deps.extend(bound.deps);
        self.facts.sql_into.insert(
            id.0,
            (
                bound.sql,
                bound.effect,
                params,
                target_slot,
                found_slot,
                row_count_slot,
            ),
        );
        Ok(())
    }

    fn check_if(&mut self, cond: ExprId, then_body: BlockId, else_branch: Option<Else>) -> Out<()> {
        self.check_cond(cond)?;
        let narrowed = self.narrows(cond);
        self.with_narrow(narrowed.then_branch, |c| {
            c.check_block(then_body, false).map(|_| ())
        })?;
        if let Some(branch) = else_branch {
            self.with_narrow(narrowed.else_branch, |c| c.check_else(branch))?;
        }
        Ok(())
    }

    fn check_else(&mut self, branch: Else) -> Out<()> {
        match branch {
            Else::Block(body) => self.check_block(body, false).map(|_| ()),
            Else::If(stmt) => self.check_stmt(stmt),
        }
    }

    fn check_while(&mut self, cond: ExprId, body: BlockId) -> Out<()> {
        self.check_cond(cond)?;
        let narrowed = self.narrows(cond);
        self.loops += 1;
        let result = self.with_narrow(narrowed.then_branch, |c| {
            c.check_block(body, false).map(|_| ())
        });
        self.loops -= 1;
        result
    }

    fn check_for(
        &mut self,
        stmt: StmtId,
        name: amphi_pl_syntax::Ident,
        iter: ExprId,
        body: BlockId,
    ) -> Out<()> {
        let span = name.span;
        let iter_ty = self.eval_value(iter, None)?;
        if iter_ty.ty.nullable {
            return Err(self.error(self.span_of(iter), "cannot iterate a nullable array"));
        }
        let TyKind::Array(elem) = iter_ty.ty.kind else {
            return Err(self.error(self.span_of(iter), "for expects an array"));
        };
        self.loops += 1;
        let result = self.with_scope(|c| {
            c.declare(&name.text, span, *elem, false)?;
            c.facts.for_slot.insert(stmt.0, c.last_slot);
            c.check_block(body, false).map(|_| ())
        });
        self.loops -= 1;
        result
    }

    fn check_try(
        &mut self,
        body: BlockId,
        catch: Option<amphi_pl_syntax::Catch>,
        finally: Option<BlockId>,
    ) -> Out<()> {
        self.check_block(body, false)?;
        if let Some(catch) = catch {
            self.with_scope(|c| {
                c.declare(&catch.name.text, catch.name.span, Ty::error(), false)?;
                c.facts.catch_slot.insert(catch.body.0, c.last_slot);
                c.check_block(catch.body, false).map(|_| ())
            })?;
        }
        if let Some(finally) = finally {
            let prev = self.in_finally;
            self.in_finally = true;
            let result = self.check_block(finally, false).map(|_| ());
            self.in_finally = prev;
            result?;
        }
        Ok(())
    }

    fn check_return(&mut self, value: Option<ExprId>, span: Span) -> Out<()> {
        if self.in_finally {
            return Err(self.error(span, "return is not allowed in finally"));
        }
        match value {
            None => {
                if let Some(exp) = &self.expected
                    && exp.kind != TyKind::Void
                {
                    return Err(self.error(span, "missing result"));
                }
                Ok(())
            }
            Some(value) => {
                let expected = self.expected.clone();
                let got = self.eval_value(value, expected.clone())?;
                if got.ty.kind == TyKind::Void {
                    return Err(self.error(span, "void value cannot be used here"));
                }
                if let Some(exp) = expected
                    && (exp.kind == TyKind::Void || !self.assignable(&got.ty, &exp))
                {
                    return Err(self.mismatch(span, &got.ty, &exp));
                }
                Ok(())
            }
        }
    }

    fn check_throw(&mut self, value: ExprId, span: Span) -> Out<()> {
        let got = self.eval_value(value, None)?;
        let throwable = (self.is_named_scalar(&got.ty, "text") || got.ty.kind == TyKind::Error)
            && !got.ty.nullable;
        if throwable {
            Ok(())
        } else {
            Err(self.error(span, "throw expects text or Error"))
        }
    }

    fn check_jump(&self, is_break: bool, span: Span) -> Out<()> {
        let word = if is_break { "break" } else { "continue" };
        if self.in_finally {
            return Err(self.error(span, format!("{word} is not allowed in finally")));
        }
        if self.loops == 0 {
            return Err(self.error(span, format!("{word} is outside a loop")));
        }
        Ok(())
    }

    fn check_cond(&mut self, cond: ExprId) -> Out<()> {
        let span = self.span_of(cond);
        let expected = self.require_scalar(&["bool"], span)?.nullable();
        let got = self.eval_value(cond, Some(expected))?;
        if !self.is_bool(&got.ty) {
            return Err(self.error(
                span,
                format!(
                    "condition must be bool, got {}",
                    got.ty.render(self.catalog)
                ),
            ));
        }
        Ok(())
    }

    /// `name == null` narrows the `else` branch; `name != null` narrows the `then` branch.
    fn narrows(&self, cond: ExprId) -> Narrowing {
        let Some((name, then_is_null)) = self.null_test(cond) else {
            return Narrowing::none();
        };
        let Some(binding) = self.binding(&name) else {
            return Narrowing::none();
        };
        if !binding.ty.nullable {
            return Narrowing::none();
        }
        let non_null = binding.ty.clone().not_null();
        if then_is_null {
            Narrowing {
                then_branch: None,
                else_branch: Some((name, non_null)),
            }
        } else {
            Narrowing {
                then_branch: Some((name, non_null)),
                else_branch: None,
            }
        }
    }

    fn null_test(&self, id: ExprId) -> Option<(String, bool)> {
        let expr = self.ast.expr(self.peel(id))?;
        let ExprKind::Binary { op, left, right } = &expr.kind else {
            return None;
        };
        let then_is_null = match op {
            BinaryOp::Eq => true,
            BinaryOp::NotEq => false,
            _ => return None,
        };
        let name = if self.is_null_lit(*right) {
            self.bare_name(*left)?
        } else if self.is_null_lit(*left) {
            self.bare_name(*right)?
        } else {
            return None;
        };
        Some((name, then_is_null))
    }

    // -- expressions ---------------------------------------------------------------------

    fn eval_value(&mut self, id: ExprId, expected: Option<Ty>) -> Out<Typed> {
        let span = self.span_of(id);
        match self.eval(id, expected)? {
            Sem::Value(value) => Ok(value),
            Sem::Root => Err(self.error(span, "db is not a value")),
            Sem::Schema(_) => Err(self.error(span, "a schema is not a value")),
            Sem::Resource(_) => Err(self.error(span, "a relation is not a value")),
            Sem::Op { .. } => Err(self.error(span, "expected a call")),
        }
    }

    fn eval(&mut self, id: ExprId, expected: Option<Ty>) -> Out<Sem> {
        let sem = self.eval_raw(id, expected)?;
        self.note(id, &sem);
        Ok(sem)
    }

    fn note(&mut self, id: ExprId, sem: &Sem) {
        let Sem::Value(value) = sem else {
            return;
        };
        let local = match self.ast.expr(id).map(|expr| &expr.kind) {
            Some(ExprKind::Name(name)) => self.binding(&name.text).map(|binding| binding.slot),
            _ => None,
        };
        self.facts.fill(id, value.ty.clone(), local);
    }

    fn eval_raw(&mut self, id: ExprId, expected: Option<Ty>) -> Out<Sem> {
        let expr = self.expr(id)?;
        let span = expr.span;
        match expr.kind {
            ExprKind::Literal(lit) => self.eval_literal(lit, expected, span).map(Sem::Value),
            ExprKind::Name(name) => self.eval_name(&name.text, name.span),
            ExprKind::Paren { inner } => self.eval(inner, expected),
            ExprKind::Unary { op, arg } => self.eval_unary(op, arg, span).map(Sem::Value),
            ExprKind::Binary { op, left, right } => self
                .eval_binary(op, left, right, expected, span)
                .map(Sem::Value),
            ExprKind::Call { callee, args } => self.eval_call(id, callee, &args, span),
            ExprKind::Member { object, name } => self.eval_member(object, &name.text, name.span),
            ExprKind::Index { object, index } => self.eval_index(object, index, span),
            ExprKind::Cast { arg, ty } => self.eval_cast(arg, ty, span).map(Sem::Value),
            ExprKind::Object { fields } => self.eval_object(fields, expected, span).map(Sem::Value),
            ExprKind::Array { elems } => self.eval_array(elems, expected, span).map(Sem::Value),
            ExprKind::Template { tag, ty, parts } => {
                self.eval_template(id, tag, ty, parts, span).map(Sem::Value)
            }
        }
    }

    fn eval_literal(&mut self, lit: Literal, expected: Option<Ty>, span: Span) -> Out<Typed> {
        match lit {
            Literal::Null => {
                let Some(expected) = expected else {
                    return Err(self.error(span, "null needs a type"));
                };
                if !expected.nullable {
                    return Err(self.error(
                        span,
                        format!("null is not a {}", expected.render(self.catalog)),
                    ));
                }
                Ok(Typed {
                    ty: expected,
                    int: None,
                })
            }
            Literal::Bool(_) => Ok(Typed {
                ty: self.require_scalar(&["bool"], span)?,
                int: None,
            }),
            Literal::String(_) => Ok(Typed {
                ty: self.require_scalar(&["text"], span)?,
                int: None,
            }),
            Literal::Number(text) => self.eval_number(&text, span),
        }
    }

    fn eval_number(&mut self, text: &str, span: Span) -> Out<Typed> {
        if text.contains(['.', 'e', 'E']) {
            return Ok(Typed {
                ty: self.require_scalar(&["decimal", "numeric"], span)?,
                int: None,
            });
        }
        let Ok(n) = text.parse::<i128>() else {
            return Ok(Typed {
                ty: self.require_scalar(&["decimal", "numeric"], span)?,
                int: None,
            });
        };
        if fits_i32(n)
            && let Some(ty) = self.try_scalar(&["int", "int4", "integer"])
        {
            return Ok(Typed { ty, int: Some(n) });
        }
        if fits_i64(n)
            && let Some(ty) = self.try_scalar(&["bigint", "int8"])
        {
            return Ok(Typed { ty, int: Some(n) });
        }
        Ok(Typed {
            ty: self.require_scalar(&["decimal", "numeric"], span)?,
            int: None,
        })
    }

    fn eval_name(&mut self, name: &str, span: Span) -> Out<Sem> {
        if let Some(binding) = self.binding(name) {
            let ty = binding.ty.clone();
            return Ok(Sem::Value(Typed { ty, int: None }));
        }
        if name == "db" {
            return Ok(Sem::Root);
        }
        Err(self.error(span, format!("name {name} is not declared")))
    }

    fn eval_unary(&mut self, op: UnaryOp, arg: ExprId, span: Span) -> Out<Typed> {
        match op {
            UnaryOp::Not => {
                let value = self.eval_boolish(arg)?;
                Ok(Typed {
                    ty: value.ty,
                    int: None,
                })
            }
            UnaryOp::Neg | UnaryOp::Pos => {
                let value = self.eval_value(arg, None)?;
                if self.rank_of_ty(&value.ty).is_none() {
                    return Err(self.error(
                        span,
                        format!("type mismatch: {}", value.ty.render(self.catalog)),
                    ));
                }
                let int = match (op, value.int) {
                    (UnaryOp::Neg, Some(n)) => {
                        let Some(n) = n.checked_neg() else {
                            return Err(self.error(span, "overflow"));
                        };
                        self.fits(n, &value.ty, span)?;
                        Some(n)
                    }
                    (UnaryOp::Pos, Some(n)) => Some(n),
                    _ => None,
                };
                Ok(Typed { ty: value.ty, int })
            }
        }
    }

    fn eval_binary(
        &mut self,
        op: BinaryOp,
        left: ExprId,
        right: ExprId,
        expected: Option<Ty>,
        span: Span,
    ) -> Out<Typed> {
        if op.is_comparison() && (self.is_null_lit(left) || self.is_null_lit(right)) {
            return self.eval_null_cmp(op, left, right, span);
        }
        if op.is_comparison() {
            return self.eval_cmp(op, left, right, span);
        }
        if op.is_logical() {
            let l = self.eval_boolish(left)?;
            let r = self.eval_boolish(right)?;
            let nullable = l.ty.nullable || r.ty.nullable;
            return Ok(Typed {
                ty: l.ty.with_nullable(nullable),
                int: None,
            });
        }
        if op == BinaryOp::Nullish {
            return self.eval_nullish(left, right, expected, span);
        }
        self.eval_arith(op, left, right, span)
    }

    fn eval_null_cmp(
        &mut self,
        op: BinaryOp,
        left: ExprId,
        right: ExprId,
        span: Span,
    ) -> Out<Typed> {
        if !self.is_null_lit(left) {
            self.require_comparable_side(left)?;
        }
        if !self.is_null_lit(right) {
            self.require_comparable_side(right)?;
        }
        let special = matches!(op, BinaryOp::Eq | BinaryOp::NotEq);
        Ok(Typed {
            ty: self
                .require_scalar(&["bool"], span)?
                .with_nullable(!special),
            int: None,
        })
    }

    fn require_comparable_side(&mut self, id: ExprId) -> Out<()> {
        let value = self.eval_value(id, None)?;
        if value.ty.kind == TyKind::Void {
            return Err(self.error(self.span_of(id), "void value cannot be used here"));
        }
        Ok(())
    }

    fn eval_cmp(&mut self, _op: BinaryOp, left: ExprId, right: ExprId, span: Span) -> Out<Typed> {
        let l = self.eval_value(left, None)?;
        let r = self.eval_value(right, None)?;
        if !self.comparable(&l.ty, &r.ty) {
            return Err(self.type_mismatch(span, &l.ty, &r.ty));
        }
        Ok(Typed {
            ty: self
                .require_scalar(&["bool"], span)?
                .with_nullable(l.ty.nullable || r.ty.nullable),
            int: None,
        })
    }

    fn eval_nullish(
        &mut self,
        left: ExprId,
        right: ExprId,
        expected: Option<Ty>,
        span: Span,
    ) -> Out<Typed> {
        let right = self.eval_value(right, expected)?;
        let left = self.eval_value(left, Some(right.ty.clone().nullable()))?;
        if !left.ty.nullable {
            return Err(self.error(span, "?? expects a nullable value on the left"));
        }
        let base = left.ty.clone().not_null();
        if self.assignable(&base, &right.ty) {
            return Ok(right);
        }
        if self.assignable(&right.ty, &base) {
            return Ok(Typed {
                ty: base.with_nullable(right.ty.nullable),
                int: None,
            });
        }
        Err(self.type_mismatch(span, &left.ty, &right.ty))
    }

    fn eval_arith(&mut self, op: BinaryOp, left: ExprId, right: ExprId, span: Span) -> Out<Typed> {
        let l = self.eval_value(left, None)?;
        let r = self.eval_value(right, None)?;
        // `+` joins two texts; a null on either side makes the result null.
        if op == BinaryOp::Add
            && self.is_named_scalar(&l.ty, "text")
            && self.is_named_scalar(&r.ty, "text")
        {
            let ty = self
                .require_scalar(&["text"], span)?
                .with_nullable(l.ty.nullable || r.ty.nullable);
            return Ok(Typed { ty, int: None });
        }
        let (Some(lr), Some(rr)) = (self.rank_of_ty(&l.ty), self.rank_of_ty(&r.ty)) else {
            return Err(self.type_mismatch(span, &l.ty, &r.ty));
        };
        let result_oid = if rr > lr {
            scalar_oid(&r.ty)
        } else {
            scalar_oid(&l.ty)
        };
        let Some(result_oid) = result_oid else {
            return Err(self.type_mismatch(span, &l.ty, &r.ty));
        };
        let ty = Ty::scalar(result_oid).with_nullable(l.ty.nullable || r.ty.nullable);
        let int = if ty.nullable {
            None
        } else if let (Some(a), Some(b)) = (l.int, r.int) {
            let n = self.fold_int(op, a, b, &ty, span)?;
            match self.rank_of_ty(&ty) {
                Some(rank) if rank <= 2 => Some(n),
                _ => None,
            }
        } else {
            None
        };
        Ok(Typed { ty, int })
    }

    fn eval_boolish(&mut self, id: ExprId) -> Out<Typed> {
        let span = self.span_of(id);
        let expected = self.require_scalar(&["bool"], span)?.nullable();
        let value = self.eval_value(id, Some(expected))?;
        if !self.is_bool(&value.ty) {
            return Err(self.error(
                span,
                format!(
                    "condition must be bool, got {}",
                    value.ty.render(self.catalog)
                ),
            ));
        }
        Ok(value)
    }

    fn eval_call(&mut self, call: ExprId, callee: ExprId, args: &[ExprId], span: Span) -> Out<Sem> {
        let callee_expr = self.expr(callee)?;
        if let ExprKind::Member { object, name } = &callee_expr.kind
            && name.text.as_ref() == "resource"
            && self.is_root(*object)?
        {
            return self.call_resource(args, span);
        }
        if let ExprKind::Name(name) = &callee_expr.kind
            && self.binding(&name.text).is_none()
        {
            match name.text.as_ref() {
                "print" => return self.call_print(call, args, span).map(Sem::Value),
                "in_transaction" => {
                    return self.call_builtin_bool(call, args, span).map(Sem::Value);
                }
                "transaction_level" => {
                    return self.call_builtin_int(call, args, span).map(Sem::Value);
                }
                _ => {}
            }
        }
        match self.eval(callee, None)? {
            Sem::Op { rel, name } => self.call_op(call, rel, &name, args, span).map(Sem::Value),
            Sem::Value(_) => Err(self.error(span, "not a function")),
            Sem::Resource(_) => Err(self.error(span, "a relation is not a function")),
            Sem::Schema(_) => Err(self.error(span, "a schema is not a function")),
            Sem::Root => Err(self.error(span, "db is not a function")),
        }
    }

    fn call_print(&mut self, call: ExprId, args: &[ExprId], span: Span) -> Out<Typed> {
        self.facts.set_action(call, Action::Print);
        self.expect_arity(args, 1, "print", span)?;
        let value = self.eval_value(args[0], None)?;
        if value.ty.kind == TyKind::Void {
            return Err(self.error(span, "void value cannot be used here"));
        }
        Ok(Typed {
            ty: Ty::void(),
            int: None,
        })
    }

    fn call_builtin_bool(&mut self, call: ExprId, args: &[ExprId], span: Span) -> Out<Typed> {
        self.facts.set_action(call, Action::InTransaction);
        self.expect_arity(args, 0, "in_transaction", span)?;
        Ok(Typed {
            ty: self.require_scalar(&["bool"], span)?,
            int: None,
        })
    }

    fn call_builtin_int(&mut self, call: ExprId, args: &[ExprId], span: Span) -> Out<Typed> {
        self.facts.set_action(call, Action::TransactionLevel);
        self.expect_arity(args, 0, "transaction_level", span)?;
        Ok(Typed {
            ty: self.require_scalar(&["int", "int4", "integer"], span)?,
            int: None,
        })
    }

    fn call_resource(&mut self, args: &[ExprId], span: Span) -> Out<Sem> {
        self.expect_arity(args, 1, "resource", span)?;
        let path = self.string_const(args[0])?;
        let oid = self.resolve_dotted(&path, span)?;
        Ok(Sem::Resource(oid))
    }

    fn call_op(
        &mut self,
        call: ExprId,
        rel: Oid,
        op_name: &str,
        args: &[ExprId],
        span: Span,
    ) -> Out<Typed> {
        let info = self
            .catalog
            .relation_by_oid(rel)
            .ok_or_else(|| self.error(span, format!("relation {rel} not found")))?;
        let kind = info.kind;
        let rel_name = info.name;
        let caps = capabilities(kind);
        let Some(cap) = caps.iter().find(|c| c.name == op_name) else {
            if caps.is_empty() {
                return Err(self.error(span, format!("relation {rel_name} has no operations")));
            }
            return Err(self.error(span, format!("unknown operation {op_name}")));
        };
        let effect = cap.effect;
        let op = cap.op;
        let sql = cap.sql.to_owned();
        self.facts.set_action(
            call,
            Action::Spi {
                rel,
                op,
                effect,
                sql,
                args: args.to_vec(),
            },
        );
        if self.in_after_commit && effect == Effect::Transactional {
            self.warnings.push(Warning {
                message: "transactional effect inside afterCommit".to_owned(),
                span,
            });
        }
        match op {
            OpKind::Get => self.op_key(rel, args, span, "get", true),
            OpKind::Delete => self.op_key(rel, args, span, "delete", false),
            OpKind::Insert => self.op_insert(rel, args, span),
            OpKind::Send => self.op_send(rel, args, span),
        }
    }

    fn op_send(&mut self, rel: Oid, args: &[ExprId], span: Span) -> Out<Typed> {
        self.expect_arity(args, 1, "send", span)?;
        let payload = self.eval_value(args[0], None)?;
        let supported = match &payload.ty.kind {
            TyKind::Scalar(oid) => self
                .catalog
                .type_by_oid(*oid)
                .is_some_and(|ty| ty.name == "text"),
            TyKind::Object(fields) => fields
                .iter()
                .all(|(_, ty)| matches!(ty.kind, TyKind::Scalar(_))),
            _ => false,
        };
        if !supported {
            return Err(self.error(
                span,
                "queue.send payload must be text or an object with scalar fields",
            ));
        }
        self.depend_rel(rel);
        Ok(Typed {
            ty: Ty::void(),
            int: None,
        })
    }

    /// `get` returns the row as `T?`. `delete` returns `bool`. Both take the single unique key.
    fn op_key(
        &mut self,
        rel: Oid,
        args: &[ExprId],
        span: Span,
        op: &str,
        returns_row: bool,
    ) -> Out<Typed> {
        self.expect_arity(args, 1, op, span)?;
        let key = self.unique_key(rel, span, op)?;
        let key_ty = Ty::scalar(key.type_oid);
        self.depend_oid(key.type_oid);
        let arg = self.eval_value(args[0], Some(key_ty.clone()))?;
        if !self.assignable(&arg.ty, &key_ty) {
            return Err(self.mismatch(span, &arg.ty, &key_ty));
        }
        self.depend_column(rel, key.attno);
        if returns_row {
            Ok(Typed {
                ty: Ty::row(rel).nullable(),
                int: None,
            })
        } else {
            Ok(Typed {
                ty: self.require_scalar(&["bool"], span)?,
                int: None,
            })
        }
    }

    fn op_insert(&mut self, rel: Oid, args: &[ExprId], span: Span) -> Out<Typed> {
        self.expect_arity(args, 1, "insert", span)?;
        let expected = Ty::row(rel);
        let value = self.eval_value(args[0], Some(expected.clone()))?;
        if !self.assignable(&value.ty, &expected) {
            return Err(self.mismatch(span, &value.ty, &expected));
        }
        self.depend_rel(rel);
        Ok(Typed {
            ty: expected,
            int: None,
        })
    }

    fn eval_member(&mut self, object: ExprId, name: &str, span: Span) -> Out<Sem> {
        match self.eval(object, None)? {
            Sem::Root => self.resolve_one(name, span),
            Sem::Schema(schema) => {
                let Some(rel) = self.catalog.relation_by_name(schema, name) else {
                    let schema_name = self
                        .catalog
                        .schema_by_oid(schema)
                        .map(|s| s.name)
                        .unwrap_or_else(|| schema.to_string());
                    return Err(
                        self.error(span, format!("relation {schema_name}.{name} not found"))
                    );
                };
                self.depend_rel(rel.oid);
                Ok(Sem::Resource(rel.oid))
            }
            Sem::Resource(rel) => Ok(Sem::Op {
                rel,
                name: name.to_owned(),
            }),
            Sem::Op { .. } => Err(self.error(span, "expected a call")),
            Sem::Value(value) => self.field(value, name, span),
        }
    }

    fn field(&mut self, value: Typed, name: &str, span: Span) -> Out<Sem> {
        if value.ty.nullable {
            return Err(self.error(span, "value may be null"));
        }
        if value.ty.kind == TyKind::Error {
            let ty = match name {
                "sqlstate" | "message" => self.require_scalar(&["text"], span)?,
                "retryable" => self.require_scalar(&["bool"], span)?,
                "cause" => Ty::error().nullable(),
                _ => return Err(self.error(span, format!("unknown error field {name}"))),
            };
            return Ok(Sem::Value(Typed { ty, int: None }));
        }
        if name == "length" && self.is_named_scalar(&value.ty, "text") {
            let ty = self.require_scalar(&["int4"], span)?;
            return Ok(Sem::Value(Typed { ty, int: None }));
        }
        match value.ty.kind {
            TyKind::Row(rel) => {
                let cols = self.catalog.attributes(rel);
                let Some(col) = cols.into_iter().find(|c| !c.dropped && c.name == name) else {
                    return Err(self.error(span, format!("unknown field {name}")));
                };
                self.depend_column(rel, col.attno);
                self.depend_oid(col.type_oid);
                Ok(Sem::Value(Typed {
                    ty: Ty::scalar(col.type_oid).with_nullable(!col.not_null),
                    int: None,
                }))
            }
            TyKind::Object(fields) => {
                let Some((_, ty)) = fields.into_iter().find(|(n, _)| n == name) else {
                    return Err(self.error(span, format!("unknown field {name}")));
                };
                Ok(Sem::Value(Typed { ty, int: None }))
            }
            _ => Err(self.error(
                span,
                format!("unknown field {name} on {}", value.ty.render(self.catalog)),
            )),
        }
    }

    fn eval_index(&mut self, object: ExprId, index: ExprId, span: Span) -> Out<Sem> {
        match self.eval(object, None)? {
            Sem::Root => {
                let name = self.string_const(index)?;
                self.resolve_dotted(&name, span).map(Sem::Resource)
            }
            Sem::Value(value) if self.is_named_scalar(&value.ty, "text") => {
                let index_ty = self.eval_value(index, None)?.ty;
                if self.rank_of_ty(&index_ty).is_none() || index_ty.nullable {
                    return Err(self.error(span, "text index must be a non-null integer"));
                }
                let text = self.require_scalar(&["text"], span)?;
                Ok(Sem::Value(Typed {
                    ty: text.with_nullable(value.ty.nullable),
                    int: None,
                }))
            }
            Sem::Value(value) if matches!(value.ty.kind, TyKind::Array(_)) => {
                let index_ty = self.eval_value(index, None)?.ty;
                if self.rank_of_ty(&index_ty).is_none() || index_ty.nullable {
                    return Err(self.error(span, "array index must be a non-null integer"));
                }
                let TyKind::Array(element) = value.ty.kind else {
                    unreachable!();
                };
                Ok(Sem::Value(Typed {
                    ty: (*element).with_nullable(value.ty.nullable),
                    int: None,
                }))
            }
            _ => Err(self.error(
                span,
                "index is only supported for text values and resource names",
            )),
        }
    }

    fn eval_cast(&mut self, arg: ExprId, ty: TypeId, span: Span) -> Out<Typed> {
        let target = self.resolve_type(ty)?;
        let value = self.eval_value(arg, None)?;
        if value.ty.nullable && !target.nullable {
            return Err(self.error(span, "cannot cast away null"));
        }
        if !self.castable(&value.ty, &target) {
            return Err(self.error(
                span,
                format!(
                    "cannot cast {} to {}",
                    value.ty.render(self.catalog),
                    target.render(self.catalog)
                ),
            ));
        }
        let int = match value.int {
            Some(n) if !target.nullable && self.int_bounds(&target).is_some() => {
                self.fits(n, &target, span)?;
                Some(n)
            }
            _ => None,
        };
        Ok(Typed { ty: target, int })
    }

    fn eval_object(
        &mut self,
        fields: Vec<ObjectField>,
        expected: Option<Ty>,
        span: Span,
    ) -> Out<Typed> {
        let row = match &expected {
            Some(Ty {
                kind: TyKind::Row(rel),
                ..
            }) => Some(*rel),
            _ => None,
        };
        if let Some(rel) = row {
            self.fields_match_relation(rel, &fields, span)?;
            return Ok(Typed {
                ty: Ty::row(rel),
                int: None,
            });
        }
        let object_fields = match &expected {
            Some(Ty {
                kind: TyKind::Object(fields),
                ..
            }) => Some(fields.clone()),
            _ => None,
        };
        if let Some(exp) = object_fields {
            self.fields_match_object(&fields, &exp, span)?;
            return Ok(Typed {
                ty: Ty::object(exp),
                int: None,
            });
        }
        let mut out = Vec::new();
        for field in &fields {
            let fname = field.name.text.as_ref();
            if out.iter().any(|(n, _)| n == fname) {
                return Err(self.error(field.name.span, format!("duplicate field {fname}")));
            }
            let value = self.eval_value(field.value, None)?;
            if value.ty.kind == TyKind::Void {
                return Err(self.error(field.name.span, "void value cannot be used here"));
            }
            out.push((fname.to_owned(), value.ty));
        }
        Ok(Typed {
            ty: Ty::object(out),
            int: None,
        })
    }

    fn eval_array(&mut self, elems: Vec<ExprId>, expected: Option<Ty>, span: Span) -> Out<Typed> {
        let elem_expected = match &expected {
            Some(Ty {
                kind: TyKind::Array(inner),
                ..
            }) => Some(inner.as_ref().clone()),
            _ => None,
        };
        if elems.is_empty() {
            let Some(elem) = elem_expected else {
                return Err(self.error(span, "empty array needs a type"));
            };
            return Ok(Typed {
                ty: Ty::array(elem),
                int: None,
            });
        }
        let first = self.eval_value(elems[0], elem_expected.clone())?;
        let elem_ty = elem_expected.unwrap_or(first.ty.clone());
        if !self.assignable(&first.ty, &elem_ty) {
            return Err(self.mismatch(self.span_of(elems[0]), &first.ty, &elem_ty));
        }
        for elem in elems.iter().skip(1) {
            let value = self.eval_value(*elem, Some(elem_ty.clone()))?;
            if !self.assignable(&value.ty, &elem_ty) {
                return Err(self.mismatch(self.span_of(*elem), &value.ty, &elem_ty));
            }
        }
        Ok(Typed {
            ty: Ty::array(elem_ty),
            int: None,
        })
    }

    fn eval_template(
        &mut self,
        id: ExprId,
        tag: ExprId,
        ty: Option<TypeId>,
        parts: Vec<TemplatePart>,
        span: Span,
    ) -> Out<Typed> {
        self.check_sql_tag(tag)?;
        let mut sql = String::new();
        let mut params = Vec::new();
        let mut holes = Vec::new();
        let mut n = 1u32;
        for part in &parts {
            match part {
                TemplatePart::Text(text) => sql.push_str(text),
                TemplatePart::Expr(expr) => {
                    let value = self.eval_value(*expr, None)?;
                    if value.ty.kind == TyKind::Void {
                        return Err(
                            self.error(self.span_of(*expr), "void value cannot be used here")
                        );
                    }
                    holes.push(*expr);
                    params.push(value.ty);
                    sql.push('$');
                    sql.push_str(&n.to_string());
                    n += 1;
                }
            }
        }
        let bound = self
            .sql
            .bind(SqlRequest {
                sql: &sql,
                params: &params,
            })
            .map_err(|message| self.error(span, message))?;
        for dep in bound.deps {
            self.deps.insert(dep);
        }
        let mut result_ty = bound.ty;
        if let Some(ann) = ty {
            let written = self.resolve_type(ann)?;
            let compatible = match (&written.kind, &result_ty.kind) {
                (TyKind::Array(inner), _) if self.same_type(inner, &result_ty) => true,
                (_, TyKind::Scalar(_)) => {
                    self.same_type(&written, &result_ty.clone().with_nullable(written.nullable))
                }
                _ => self.same_type(&written, &result_ty),
            };
            if !compatible {
                return Err(self.error(
                    span,
                    format!(
                        "sql type does not match: wrote {}, binder returned {}",
                        written.render(self.catalog),
                        result_ty.render(self.catalog)
                    ),
                ));
            }
            result_ty = written;
        }
        self.facts.set_action(
            id,
            Action::Query {
                sql,
                effect: bound.effect,
                params: holes,
            },
        );
        Ok(Typed {
            ty: result_ty,
            int: None,
        })
    }

    fn check_sql_tag(&self, tag: ExprId) -> Out<()> {
        let expr = self.expr(self.peel(tag))?;
        match expr.kind {
            ExprKind::Name(name)
                if name.text.as_ref() == "sql" && self.binding("sql").is_none() =>
            {
                Ok(())
            }
            _ => Err(self.error(expr.span, "unknown template tag")),
        }
    }

    // -- relations -----------------------------------------------------------------------

    fn resolve_one(&mut self, name: &str, span: Span) -> Out<Sem> {
        match self.classify_name(name, span)? {
            Found::None => Err(self.error(span, format!("relation {name} not found"))),
            Found::Schema(oid) => Ok(Sem::Schema(oid)),
            Found::Relation(oid) => {
                self.depend_rel(oid);
                Ok(Sem::Resource(oid))
            }
        }
    }

    fn resolve_dotted(&mut self, path: &str, span: Span) -> Out<Oid> {
        let parts: Vec<&str> = path.split('.').collect();
        if parts.is_empty() || parts.len() > 2 || parts.iter().any(|p| p.is_empty()) {
            return Err(self.error(span, "resource path must be a name or schema.name"));
        }
        if parts.len() == 1 {
            return match self.resolve_one(parts[0], span)? {
                Sem::Resource(oid) => Ok(oid),
                _ => Err(self.error(span, format!("relation {} not found", parts[0]))),
            };
        }
        match self.classify_name(parts[0], span)? {
            Found::Schema(schema) => {
                let Some(rel) = self.catalog.relation_by_name(schema, parts[1]) else {
                    return Err(self.error(
                        span,
                        format!("relation {}.{} not found", parts[0], parts[1]),
                    ));
                };
                self.depend_rel(rel.oid);
                Ok(rel.oid)
            }
            Found::None | Found::Relation(_) => {
                Err(self.error(span, format!("schema {} not found", parts[0])))
            }
        }
    }

    /// One visible relation, or a schema, or an error that names every candidate oid.
    fn classify_name(&self, name: &str, span: Span) -> Out<Found> {
        let rels = self.visible(name);
        let schema = self.catalog.schema_by_name(name);
        match (rels.len(), schema.clone()) {
            (0, None) => Ok(Found::None),
            (0, Some(schema)) => Ok(Found::Schema(schema.oid)),
            (1, None) => Ok(Found::Relation(rels[0].oid)),
            (1, Some(schema)) => Err(self.error(
                span,
                format!(
                    "{name} is ambiguous: schema {} and relation {}",
                    schema.oid, rels[0].oid
                ),
            )),
            _ => {
                let list = rels
                    .iter()
                    .map(|r| r.oid.to_string())
                    .collect::<Vec<_>>()
                    .join(" and ");
                let extra = schema.map_or(String::new(), |s| format!(" and schema {}", s.oid));
                Err(self.error(
                    span,
                    format!("{name} is ambiguous: relations {list}{extra}"),
                ))
            }
        }
    }

    fn visible(&self, name: &str) -> Vec<Relation> {
        let mut out = Vec::new();
        for schema in self.search_path {
            if let Some(rel) = self.catalog.relation_by_name(*schema, name) {
                out.push(rel);
            }
        }
        out
    }

    fn unique_key(&self, rel: Oid, span: Span, op: &str) -> Out<KeyCol> {
        let indexes = self.catalog.indexes_of(rel);
        let keys: Vec<_> = indexes
            .iter()
            .filter(|i| i.unique && i.columns.len() == 1)
            .collect();
        match keys.len() {
            1 => {
                let attno = keys[0].columns[0];
                let col = self
                    .catalog
                    .attributes(rel)
                    .into_iter()
                    .find(|a| a.attno == attno && !a.dropped)
                    .ok_or_else(|| self.broken())?;
                Ok(KeyCol {
                    attno,
                    type_oid: col.type_oid,
                })
            }
            0 => Err(self.error(span, format!("{op} needs one single-column unique index"))),
            _ => Err(self.error(
                span,
                format!("{op} has more than one single-column unique index"),
            )),
        }
    }

    fn fields_match_relation(&mut self, rel: Oid, fields: &[ObjectField], span: Span) -> Out<()> {
        let cols = self.live_columns(rel);
        let mut seen = BTreeSet::new();
        for field in fields {
            let fname = field.name.text.as_ref();
            if !seen.insert(fname.to_owned()) {
                return Err(self.error(field.name.span, format!("duplicate field {fname}")));
            }
            let Some(col) = cols.iter().find(|c| c.name == fname) else {
                return Err(self.error(field.name.span, format!("unknown field {fname}")));
            };
            let col_ty = col.ty.clone();
            let value = self.eval_value(field.value, Some(col_ty.clone()))?;
            if !self.assignable(&value.ty, &col_ty) {
                return Err(self.error(
                    field.name.span,
                    format!(
                        "column {fname} is {}, got {}",
                        col_ty.render(self.catalog),
                        value.ty.render(self.catalog)
                    ),
                ));
            }
            self.depend_column(rel, col.attno);
        }
        for col in &cols {
            if col.not_null && !seen.contains(&col.name) {
                return Err(self.error(span, format!("missing column {}", col.name)));
            }
        }
        self.depend_rel(rel);
        Ok(())
    }

    fn fields_match_object(
        &mut self,
        fields: &[ObjectField],
        exp: &[(String, Ty)],
        span: Span,
    ) -> Out<()> {
        let mut seen = BTreeSet::new();
        for field in fields {
            let fname = field.name.text.as_ref();
            if !seen.insert(fname.to_owned()) {
                return Err(self.error(field.name.span, format!("duplicate field {fname}")));
            }
            let Some((_, col_ty)) = exp.iter().find(|(n, _)| n == fname) else {
                return Err(self.error(field.name.span, format!("unknown field {fname}")));
            };
            let value = self.eval_value(field.value, Some(col_ty.clone()))?;
            if !self.assignable(&value.ty, col_ty) {
                return Err(self.mismatch(field.name.span, &value.ty, col_ty));
            }
        }
        for (name, _) in exp {
            if !seen.contains(name) {
                return Err(self.error(span, format!("missing field {name}")));
            }
        }
        Ok(())
    }

    fn live_columns(&mut self, rel: Oid) -> Vec<LiveCol> {
        self.catalog
            .attributes(rel)
            .into_iter()
            .filter(|a| !a.dropped)
            .map(|a| {
                self.depend_oid(a.type_oid);
                LiveCol {
                    name: a.name,
                    attno: a.attno,
                    not_null: a.not_null,
                    ty: Ty::scalar(a.type_oid).with_nullable(!a.not_null),
                }
            })
            .collect()
    }

    fn object_fits_row(&mut self, fields: &[(String, Ty)], rel: Oid) -> bool {
        let cols = self.live_columns(rel);
        if fields
            .iter()
            .any(|(n, _)| !cols.iter().any(|c| c.name == *n))
        {
            return false;
        }
        if cols
            .iter()
            .any(|c| c.not_null && !fields.iter().any(|(n, _)| n == &c.name))
        {
            return false;
        }
        for (name, ty) in fields {
            let Some(col) = cols.iter().find(|c| c.name == *name) else {
                return false;
            };
            if !self.assignable(ty, &col.ty) {
                return false;
            }
        }
        for (name, _) in fields {
            if let Some(col) = cols.iter().find(|c| c.name == *name) {
                self.depend_column(rel, col.attno);
            }
        }
        true
    }

    // -- types ---------------------------------------------------------------------------

    fn resolve_type(&mut self, id: TypeId) -> Out<Ty> {
        let t = self.ast.ty(id).cloned().ok_or_else(|| self.broken())?;
        match t.kind {
            TypeKind::Named { name } => self.resolve_named(&name, t.span),
            TypeKind::Nullable { inner } => {
                let mut ty = self.resolve_type(inner)?;
                if ty.nullable {
                    return Err(self.error(t.span, "type is already nullable"));
                }
                ty.nullable = true;
                Ok(ty)
            }
            TypeKind::Array { elem } => Ok(Ty::array(self.resolve_type(elem)?)),
            TypeKind::Object { fields } => {
                let mut out = Vec::new();
                for field in fields {
                    let fname = field.name.text.as_ref();
                    if out.iter().any(|(n, _)| n == fname) {
                        return Err(self.error(field.name.span, format!("duplicate field {fname}")));
                    }
                    out.push((fname.to_owned(), self.resolve_type(field.ty)?));
                }
                Ok(Ty::object(out))
            }
        }
    }

    fn resolve_named(&mut self, name: &[amphi_pl_syntax::Ident], span: Span) -> Out<Ty> {
        match name {
            [one] => self.resolve_simple(&one.text, one.span),
            [schema, rel] => {
                let oid = self.resolve_dotted(&format!("{}.{}", schema.text, rel.text), span)?;
                Ok(Ty::row(oid))
            }
            _ => Err(self.error(span, "type name is too long")),
        }
    }

    fn resolve_simple(&mut self, name: &str, span: Span) -> Out<Ty> {
        if let Some(ty) = self.lookup_alias(name) {
            self.depend_ty(&ty);
            return Ok(ty);
        }
        if let Some(info) = self.lookup_catalog_type(name) {
            self.depend_oid(info.oid);
            return Ok(Ty::scalar(info.oid));
        }
        match self.classify_name(name, span)? {
            Found::Relation(oid) => {
                self.depend_rel(oid);
                Ok(Ty::row(oid))
            }
            Found::None | Found::Schema(_) => {
                Err(self.error(span, format!("type {name} not found")))
            }
        }
    }

    fn lookup_alias(&self, name: &str) -> Option<Ty> {
        self.aliases.iter().rev().find_map(|s| s.get(name).cloned())
    }

    fn lookup_catalog_type(&self, name: &str) -> Option<TypeInfo> {
        if let Some(info) = self.catalog.type_by_name(name) {
            return Some(info);
        }
        for alt in aliases_of(name) {
            if *alt == name {
                continue;
            }
            if let Some(info) = self.catalog.type_by_name(alt) {
                return Some(info);
            }
        }
        None
    }

    fn assignable(&mut self, from: &Ty, to: &Ty) -> bool {
        if from.nullable && !to.nullable {
            return false;
        }
        match (&from.kind, &to.kind) {
            (TyKind::Void, TyKind::Void) | (TyKind::Error, TyKind::Error) => true,
            (TyKind::Scalar(a), TyKind::Scalar(b)) => {
                a == b
                    || matches!(
                        (self.rank_of_oid(*a), self.rank_of_oid(*b)),
                        (Some(x), Some(y)) if x < y
                    )
            }
            (TyKind::Row(a), TyKind::Row(b)) => a == b,
            (TyKind::Array(a), TyKind::Array(b)) => self.assignable(a, b),
            (TyKind::Object(a), TyKind::Object(b)) => {
                a.len() == b.len()
                    && b.iter().all(|(name, ty)| {
                        a.iter()
                            .find(|(n, _)| n == name)
                            .is_some_and(|(_, got)| self.assignable(got, ty))
                    })
            }
            (TyKind::Object(fields), TyKind::Row(rel)) => self.object_fits_row(fields, *rel),
            _ => false,
        }
    }

    fn same_type(&self, a: &Ty, b: &Ty) -> bool {
        a.nullable == b.nullable && self.same_kind(&a.kind, &b.kind)
    }

    fn same_kind(&self, a: &TyKind, b: &TyKind) -> bool {
        match (a, b) {
            (TyKind::Void, TyKind::Void) | (TyKind::Error, TyKind::Error) => true,
            (TyKind::Scalar(x), TyKind::Scalar(y)) | (TyKind::Row(x), TyKind::Row(y)) => x == y,
            (TyKind::Array(x), TyKind::Array(y)) => self.same_type(x, y),
            (TyKind::Object(x), TyKind::Object(y)) => {
                x.len() == y.len()
                    && x.iter()
                        .zip(y.iter())
                        .all(|((n1, t1), (n2, t2))| n1 == n2 && self.same_type(t1, t2))
            }
            _ => false,
        }
    }

    fn castable(&self, from: &Ty, to: &Ty) -> bool {
        if from.nullable && !to.nullable {
            return false;
        }
        if self.same_kind(&from.kind, &to.kind) {
            return true;
        }
        match (&from.kind, &to.kind) {
            (TyKind::Scalar(a), TyKind::Scalar(b)) => {
                matches!(
                    (self.rank_of_oid(*a), self.rank_of_oid(*b)),
                    (Some(_), Some(_))
                ) || (self.is_named_scalar(from, "text") && self.rank_of_oid(*b).is_some())
            }
            _ => false,
        }
    }

    fn comparable(&self, a: &Ty, b: &Ty) -> bool {
        match (&a.kind, &b.kind) {
            (TyKind::Scalar(x), TyKind::Scalar(y)) => {
                x == y
                    || matches!(
                        (self.rank_of_oid(*x), self.rank_of_oid(*y)),
                        (Some(_), Some(_))
                    )
            }
            (TyKind::Row(x), TyKind::Row(y)) => x == y,
            (TyKind::Error, TyKind::Error) => true,
            _ => false,
        }
    }

    fn rank_of_ty(&self, ty: &Ty) -> Option<u8> {
        let TyKind::Scalar(oid) = ty.kind else {
            return None;
        };
        self.rank_of_oid(oid)
    }

    fn rank_of_oid(&self, oid: Oid) -> Option<u8> {
        let name = self.catalog.type_by_oid(oid)?.name;
        match name.as_str() {
            "int" | "int4" | "integer" => Some(1),
            "bigint" | "int8" => Some(2),
            "decimal" | "numeric" => Some(3),
            _ => None,
        }
    }

    fn is_bool(&self, ty: &Ty) -> bool {
        self.is_named_scalar(ty, "bool")
    }

    fn is_named_scalar(&self, ty: &Ty, name: &str) -> bool {
        let TyKind::Scalar(oid) = ty.kind else {
            return false;
        };
        self.catalog
            .type_by_oid(oid)
            .is_some_and(|t| t.name == name || aliases_of(name).contains(&t.name.as_str()))
    }

    fn require_scalar(&mut self, names: &[&str], span: Span) -> Out<Ty> {
        if let Some(ty) = self.try_scalar(names) {
            Ok(ty)
        } else {
            let label = names.first().copied().unwrap_or("?");
            Err(self.error(span, format!("unknown type {label}")))
        }
    }

    fn try_scalar(&mut self, names: &[&str]) -> Option<Ty> {
        for name in names {
            if let Some(info) = self.catalog.type_by_name(name) {
                self.depend_oid(info.oid);
                let ty = Ty::scalar(info.oid);
                match info.name.as_str() {
                    "int" | "int4" | "integer" if self.facts.int_ty.is_none() => {
                        self.facts.int_ty = Some(ty.clone());
                    }
                    "bool" if self.facts.bool_ty.is_none() => {
                        self.facts.bool_ty = Some(ty.clone());
                    }
                    _ => {}
                }
                return Some(ty);
            }
        }
        None
    }

    fn fold_int(&self, op: BinaryOp, a: i128, b: i128, ty: &Ty, span: Span) -> Out<i128> {
        if matches!(op, BinaryOp::Div | BinaryOp::Rem) && b == 0 {
            return Err(self.error(span, "division by zero"));
        }
        let folded = match op {
            BinaryOp::Add => a.checked_add(b),
            BinaryOp::Sub => a.checked_sub(b),
            BinaryOp::Mul => a.checked_mul(b),
            BinaryOp::Div => a.checked_div(b),
            BinaryOp::Rem => a.checked_rem(b),
            _ => None,
        };
        let Some(folded) = folded else {
            return Err(self.error(span, "overflow"));
        };
        self.fits(folded, ty, span)?;
        Ok(folded)
    }

    fn fits(&self, n: i128, ty: &Ty, span: Span) -> Out<()> {
        if let Some((lo, hi)) = self.int_bounds(ty)
            && (n < lo || n > hi)
        {
            return Err(self.error(span, "overflow"));
        }
        Ok(())
    }

    fn int_bounds(&self, ty: &Ty) -> Option<(i128, i128)> {
        match self.rank_of_ty(ty) {
            Some(1) => Some((i32::MIN as i128, i32::MAX as i128)),
            Some(2) => Some((i64::MIN as i128, i64::MAX as i128)),
            _ => None,
        }
    }

    // -- scopes and deps -----------------------------------------------------------------

    fn declare(&mut self, name: &str, span: Span, ty: Ty, mutable: bool) -> Out<()> {
        if name == "db" {
            self.warnings.push(Warning {
                message: "local name db shadows the resource root".to_owned(),
                span,
            });
        }
        let Some(scope) = self.scopes.last_mut() else {
            return Err(self.broken());
        };
        if scope.contains_key(name) {
            return Err(self.error(span, format!("name {name} is already declared")));
        }
        let slot = self.facts.alloc_local(name.to_owned(), ty.clone());
        self.last_slot = slot;
        scope.insert(name.to_owned(), Binding { ty, mutable, slot });
        Ok(())
    }

    fn binding(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    fn replace_ty(&mut self, name: &str, ty: Ty) -> Option<Ty> {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(binding) = scope.get_mut(name) {
                return Some(std::mem::replace(&mut binding.ty, ty));
            }
        }
        None
    }

    fn with_scope<T>(&mut self, f: impl FnOnce(&mut Self) -> Out<T>) -> Out<T> {
        self.scopes.push(BTreeMap::new());
        self.aliases.push(BTreeMap::new());
        let result = f(self);
        self.scopes.pop();
        self.aliases.pop();
        result
    }

    fn with_narrow<T>(
        &mut self,
        narrow: Option<(String, Ty)>,
        f: impl FnOnce(&mut Self) -> Out<T>,
    ) -> Out<T> {
        let saved = match narrow {
            Some((name, ty)) => self.replace_ty(&name, ty).map(|old| (name, old)),
            None => None,
        };
        let result = f(self);
        if let Some((name, old)) = saved {
            self.replace_ty(&name, old);
        }
        result
    }

    fn depend_ty(&mut self, ty: &Ty) {
        match &ty.kind {
            TyKind::Scalar(oid) | TyKind::Row(oid) => self.depend_oid(*oid),
            TyKind::Array(inner) => self.depend_ty(inner),
            TyKind::Object(fields) => {
                for (_, ty) in fields {
                    self.depend_ty(ty);
                }
            }
            TyKind::Void | TyKind::Error => {}
        }
    }

    fn depend_oid(&mut self, oid: Oid) {
        self.deps.insert(Dependency { oid, attno: None });
    }

    fn depend_rel(&mut self, oid: Oid) {
        self.depend_oid(oid);
    }

    fn depend_column(&mut self, rel: Oid, attno: u16) {
        self.depend_rel(rel);
        self.deps.insert(Dependency {
            oid: rel,
            attno: Some(attno),
        });
    }

    // -- small helpers -------------------------------------------------------------------

    fn expr(&self, id: ExprId) -> Out<amphi_pl_syntax::Expr> {
        self.ast.expr(id).cloned().ok_or_else(|| self.broken())
    }

    fn peel(&self, mut id: ExprId) -> ExprId {
        while let Some(amphi_pl_syntax::Expr {
            kind: ExprKind::Paren { inner },
            ..
        }) = self.ast.expr(id)
        {
            id = *inner;
        }
        id
    }

    fn is_null_lit(&self, id: ExprId) -> bool {
        let id = self.peel(id);
        matches!(
            self.ast.expr(id).map(|e| &e.kind),
            Some(ExprKind::Literal(Literal::Null))
        )
    }

    fn bare_name(&self, id: ExprId) -> Option<String> {
        let id = self.peel(id);
        match &self.ast.expr(id)?.kind {
            ExprKind::Name(name) => Some(name.text.to_string()),
            _ => None,
        }
    }

    fn string_const(&self, id: ExprId) -> Out<String> {
        let id = self.peel(id);
        let expr = self.expr(id)?;
        match expr.kind {
            ExprKind::Literal(Literal::String(text)) => Ok(text.to_string()),
            _ => Err(self.error(expr.span, "resource name must be a string constant")),
        }
    }

    fn is_root(&self, id: ExprId) -> Out<bool> {
        let expr = self.expr(self.peel(id))?;
        Ok(matches!(
            expr.kind,
            ExprKind::Name(name) if name.text.as_ref() == "db" && self.binding("db").is_none()
        ))
    }

    fn span_of(&self, id: ExprId) -> Span {
        self.ast.expr(id).map(|e| e.span).unwrap_or_default()
    }

    fn expect_arity(&self, args: &[ExprId], n: usize, op: &str, span: Span) -> Out<()> {
        if args.len() == n {
            Ok(())
        } else {
            Err(self.error(span, format!("{op} expects {n} arguments")))
        }
    }

    fn error(&self, span: Span, message: impl Into<String>) -> CheckError {
        CheckError::new(message, span)
    }

    fn broken(&self) -> CheckError {
        self.error(Span::default(), "broken syntax tree")
    }

    fn mismatch(&self, span: Span, from: &Ty, to: &Ty) -> CheckError {
        self.error(
            span,
            format!(
                "cannot use {} where {} is required",
                from.render(self.catalog),
                to.render(self.catalog)
            ),
        )
    }

    fn type_mismatch(&self, span: Span, a: &Ty, b: &Ty) -> CheckError {
        self.error(
            span,
            format!(
                "type mismatch: {} and {}",
                a.render(self.catalog),
                b.render(self.catalog)
            ),
        )
    }
}

/// Which branch of an `if` sees the non-null type of a `T?`.
struct Narrowing {
    then_branch: Option<(String, Ty)>,
    else_branch: Option<(String, Ty)>,
}

impl Narrowing {
    fn none() -> Self {
        Self {
            then_branch: None,
            else_branch: None,
        }
    }
}

struct LiveCol {
    name: String,
    attno: u16,
    not_null: bool,
    ty: Ty,
}

fn scalar_oid(ty: &Ty) -> Option<Oid> {
    match ty.kind {
        TyKind::Scalar(oid) => Some(oid),
        _ => None,
    }
}

fn is_status_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("FOUND") || name.eq_ignore_ascii_case("ROW_COUNT")
}

fn aliases_of(name: &str) -> &'static [&'static str] {
    match name {
        "int" | "int4" | "integer" => &["int", "int4", "integer"],
        "bigint" | "int8" => &["bigint", "int8"],
        "decimal" | "numeric" => &["decimal", "numeric"],
        "float" | "float8" => &["float", "float8"],
        _ => &[],
    }
}

fn fits_i32(n: i128) -> bool {
    n >= i128::from(i32::MIN) && n <= i128::from(i32::MAX)
}

fn fits_i64(n: i128) -> bool {
    n >= i128::from(i64::MIN) && n <= i128::from(i64::MAX)
}
