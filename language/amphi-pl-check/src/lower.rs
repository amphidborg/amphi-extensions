//! Turn a checked body into the instruction list (`docs/spec/plamphi-l2.md`).
//!
//! Why: the interpreter should not walk the syntax tree or ask the catalog what `orders` means.
//! The checker already decided the oid, the type, and the effect. This walk only places those
//! facts into blocks.
//!
//! Where it fits: after [`analyze`](crate::check::analyze), before any runtime. It does not open
//! a transaction, a savepoint, or a cursor. `read_only` and `depth` are numbers in the list.
//!
//! Impact: [`lower`] fails with the checker's error when the body is wrong, and with an internal
//! error when a fact the checker should have written is missing. It does not add a second
//! meaning to a program [`check`](crate::check) already accepted.

use crate::caps::Effect;
use crate::check::{CheckError, Env, analyze};
use crate::facts::{Action, Facts};
use crate::ir::{Block, BlockId, ConstValue, Inst, Ir, Scalar, Slot, SlotId, SlotTy};
use crate::ty::{Ty, TyKind};
use amphi_pl_syntax::{
    Ast, BinaryOp, BlockId as AstBlock, Catch, Else, Expr, ExprId, ExprKind, Literal, StmtId,
    StmtKind, UnaryOp,
};
use std::collections::BTreeMap;

/// `true` when the list contains a transactional effect. `Immediate` does not count: a memory
/// write is visible at once, so it is not a reason to open a savepoint.
pub(crate) fn holds_savepoint(effects: &[Effect]) -> bool {
    effects.contains(&Effect::Transactional)
}

/// Parse and check `src`, then lower it. A body that does not check is not lowered.
pub fn lower(src: &str, env: &mut Env<'_>) -> Result<Ir, CheckError> {
    let analysis = analyze(src, env)?;
    let mut low = Lower::new(&analysis.ast, &analysis.facts);
    if let Some(found) = analysis.facts.found_slot {
        low.emit(Inst::Const {
            dst: found,
            value: ConstValue::Bool(false),
        });
    }
    if let Some(row_count) = analysis.facts.row_count_slot {
        low.emit(Inst::Const {
            dst: row_count,
            value: ConstValue::Number("0".to_owned()),
        });
    }
    low.lower_inline(analysis.body, true)?;
    Ok(Ir {
        slots: low.slots,
        blocks: low.blocks,
        entry: BlockId(0),
    })
}

struct Lower<'a> {
    ast: &'a Ast,
    facts: &'a Facts,
    slots: Vec<Slot>,
    blocks: Vec<Block>,
    cur: BlockId,
    term: bool,
    frames: Vec<Frame>,
    temp_count: u32,
    portal_count: u32,
}

#[derive(Clone, Copy)]
enum Frame {
    Loop {
        brk: BlockId,
        cont: BlockId,
        /// Set for `for` over `sql`. `return` and `throw` close it; `break` jumps to the
        /// block that closes it once.
        close: Option<SlotId>,
    },
    Tx,
    Try {
        read_only: bool,
        catch: Option<(SlotId, BlockId)>,
        finally: Option<BlockId>,
        phase: Phase,
    },
}

#[derive(Clone, Copy)]
enum Phase {
    Body,
    Catch,
}

#[derive(Clone, Copy)]
enum Exit {
    Return(Option<SlotId>),
    Throw(SlotId),
    Break,
    Continue,
}

impl<'a> Lower<'a> {
    fn new(ast: &'a Ast, facts: &'a Facts) -> Self {
        let mut used = BTreeMap::new();
        let mut slots = Vec::new();
        for (i, local) in facts.locals.iter().enumerate() {
            let index = u32::try_from(i).expect("slot count fits in u32");
            slots.push(Slot {
                name: unique_name(&mut used, &local.name, index),
                ty: SlotTy::Value(local.ty.clone()),
            });
        }
        Self {
            ast,
            facts,
            slots,
            blocks: vec![Block { insts: Vec::new() }],
            cur: BlockId(0),
            term: false,
            frames: Vec::new(),
            temp_count: 0,
            portal_count: 0,
        }
    }

    fn lower_inline(&mut self, id: AstBlock, root: bool) -> Result<(), CheckError> {
        let block = self
            .ast
            .block(id)
            .cloned()
            .ok_or_else(|| internal("missing block"))?;
        for stmt in block.stmts {
            if self.term {
                break;
            }
            self.lower_stmt(stmt)?;
        }
        if self.term {
            return Ok(());
        }
        if let Some(tail) = block.tail
            && root
            && let Some(slot) = self.lower_expr(tail)?
        {
            self.emit(Inst::Return { src: Some(slot) });
        } else if let Some(tail) = block.tail
            && !root
        {
            let _ = self.lower_expr(tail)?;
        }
        Ok(())
    }

    fn lower_stmt(&mut self, id: StmtId) -> Result<(), CheckError> {
        if self.term {
            return Ok(());
        }
        let stmt = self
            .ast
            .stmt(id)
            .cloned()
            .ok_or_else(|| internal("missing statement"))?;
        match stmt.kind {
            StmtKind::SqlCommand { .. } => {
                let (sql, effect, params, found, row_count) = self
                    .facts
                    .sql_command
                    .get(&id.0)
                    .cloned()
                    .ok_or_else(|| internal("checked SQL command"))?;
                self.emit(Inst::SqlCommand {
                    sql,
                    params,
                    found,
                    row_count,
                    effect,
                });
                Ok(())
            }
            StmtKind::SqlInto { .. } => {
                let (sql, effect, params, dst, found, row_count) = self
                    .facts
                    .sql_into
                    .get(&id.0)
                    .cloned()
                    .ok_or_else(|| internal("checked SQL INTO"))?;
                self.emit(Inst::SqlInto {
                    sql,
                    params,
                    dst,
                    found,
                    row_count,
                    effect,
                });
                Ok(())
            }
            StmtKind::Decl { init, .. } => {
                let Some(init) = init else {
                    return Err(internal("declaration without a value"));
                };
                let dst = self
                    .facts
                    .decl_slot
                    .get(&id.0)
                    .copied()
                    .ok_or_else(|| internal("declaration slot"))?;
                self.lower_into(init, dst)
            }
            StmtKind::Assign { target, value } => self.lower_assign(target, value),
            StmtKind::If {
                cond,
                then_body,
                else_branch,
            } => self.lower_if(cond, then_body, else_branch),
            StmtKind::While { cond, body } => self.lower_while(cond, body),
            StmtKind::For { iter, body, .. } => self.lower_for(id, iter, body),
            StmtKind::Try {
                body,
                catch,
                finally,
            } => self.lower_try(body, catch, finally),
            StmtKind::Transaction { body } => self.lower_tx(body),
            StmtKind::AfterCommit { body } => self.lower_after_commit(body),
            StmtKind::Return { value } => {
                let src = match value {
                    Some(value) => self.lower_expr(value)?,
                    None => None,
                };
                self.unwind(Exit::Return(src))
            }
            StmtKind::ReturnQuery { .. } => Err(CheckError::new(
                "RETURN QUERY is only lowered by the table-function compiler",
                self.ast.stmt(id).map(|stmt| stmt.span).unwrap_or_default(),
            )),
            StmtKind::Throw { value } => {
                let src = self.lower_value(value)?;
                self.unwind(Exit::Throw(src))
            }
            StmtKind::Break => self.unwind(Exit::Break),
            StmtKind::Continue => self.unwind(Exit::Continue),
            StmtKind::Expr { expr } => {
                let _ = self.lower_expr(expr)?;
                Ok(())
            }
            StmtKind::Type { .. } => Ok(()),
        }
    }

    fn lower_if(
        &mut self,
        cond: ExprId,
        then_body: AstBlock,
        else_branch: Option<Else>,
    ) -> Result<(), CheckError> {
        let cond = self.lower_value(cond)?;
        let then_block = self.fresh();
        let else_block = self.fresh();
        let join = self.fresh();
        self.emit(Inst::JumpIf {
            cond,
            then: then_block,
            else_: else_block,
        });
        self.start(then_block);
        self.lower_inline(then_body, false)?;
        if !self.term {
            self.emit(Inst::Jump { to: join });
        }
        self.start(else_block);
        if let Some(branch) = else_branch {
            self.lower_else(branch)?;
        }
        if !self.term {
            self.emit(Inst::Jump { to: join });
        }
        self.start(join);
        Ok(())
    }

    fn lower_else(&mut self, branch: Else) -> Result<(), CheckError> {
        match branch {
            Else::Block(body) => self.lower_inline(body, false),
            Else::If(stmt) => self.lower_stmt(stmt),
        }
    }

    fn lower_while(&mut self, cond: ExprId, body: AstBlock) -> Result<(), CheckError> {
        let header = self.fresh();
        let body_block = self.fresh();
        let exit = self.fresh();
        self.emit(Inst::Jump { to: header });
        self.start(header);
        self.emit(Inst::CheckInterrupt);
        let cond = self.lower_value(cond)?;
        self.emit(Inst::JumpIf {
            cond,
            then: body_block,
            else_: exit,
        });
        self.start(body_block);
        self.frames.push(Frame::Loop {
            brk: exit,
            cont: header,
            close: None,
        });
        self.lower_inline(body, false)?;
        if !self.term {
            self.emit(Inst::Jump { to: header });
        }
        self.frames.pop();
        self.start(exit);
        Ok(())
    }

    fn lower_for(&mut self, stmt: StmtId, iter: ExprId, body: AstBlock) -> Result<(), CheckError> {
        let var = self
            .facts
            .for_slot
            .get(&stmt.0)
            .copied()
            .ok_or_else(|| internal("for slot"))?;
        if self.query_of(iter).is_some() {
            self.lower_for_query(var, iter, body)
        } else {
            self.lower_for_array(var, iter, body)
        }
    }

    fn lower_for_array(
        &mut self,
        var: SlotId,
        iter: ExprId,
        body: AstBlock,
    ) -> Result<(), CheckError> {
        let array = self.lower_value(iter)?;
        let int_ty = self
            .facts
            .int_ty
            .clone()
            .ok_or_else(|| internal("no int type"))?;
        let index = self.temp(int_ty.clone())?;
        self.emit(Inst::Const {
            dst: index,
            value: ConstValue::Number("0".to_owned()),
        });
        let one = self.temp(int_ty.clone())?;
        self.emit(Inst::Const {
            dst: one,
            value: ConstValue::Number("1".to_owned()),
        });
        let header = self.fresh();
        let body_block = self.fresh();
        let step = self.fresh();
        let exit = self.fresh();
        self.emit(Inst::Jump { to: header });
        self.start(header);
        self.emit(Inst::CheckInterrupt);
        let len = self.temp(int_ty.clone())?;
        self.emit(Inst::Eval {
            dst: len,
            expr: Scalar::Len(array),
        });
        let cond = self.temp(self.bool_or_void())?;
        self.emit(Inst::Eval {
            dst: cond,
            expr: Scalar::Lt(index, len),
        });
        self.emit(Inst::JumpIf {
            cond,
            then: body_block,
            else_: exit,
        });
        self.start(body_block);
        let elem = self.temp(self.value_ty(var)?)?;
        self.emit(Inst::Eval {
            dst: elem,
            expr: Scalar::Index(array, index),
        });
        self.emit(Inst::Move {
            dst: var,
            src: elem,
        });
        self.frames.push(Frame::Loop {
            brk: exit,
            cont: step,
            close: None,
        });
        self.lower_inline(body, false)?;
        if !self.term {
            self.emit(Inst::Jump { to: step });
        }
        self.frames.pop();
        self.start(step);
        self.emit(Inst::Eval {
            dst: index,
            expr: Scalar::Add(index, one),
        });
        self.emit(Inst::Jump { to: header });
        self.start(exit);
        Ok(())
    }

    fn lower_for_query(
        &mut self,
        var: SlotId,
        iter: ExprId,
        body: AstBlock,
    ) -> Result<(), CheckError> {
        let Action::Query {
            sql,
            effect,
            params,
        } = self.query_of(iter).ok_or_else(|| internal("for query"))?
        else {
            return Err(internal("for query"));
        };
        let mut slots = Vec::new();
        for param in params {
            slots.push(self.lower_value(param)?);
        }
        let portal = self.portal()?;
        let iter_ty = self.ty_of(iter)?;
        let TyKind::Array(row_ty) = iter_ty.kind else {
            return Err(internal("for query result is not an array"));
        };
        self.emit(Inst::Open {
            portal,
            sql,
            params: slots,
            effect,
            row_ty: *row_ty,
        });
        let header = self.fresh();
        let exit = self.fresh();
        self.emit(Inst::Jump { to: header });
        self.start(header);
        self.emit(Inst::CheckInterrupt);
        self.emit(Inst::Fetch {
            portal,
            dst: var,
            else_: exit,
        });
        self.frames.push(Frame::Loop {
            brk: exit,
            cont: header,
            close: Some(portal),
        });
        self.lower_inline(body, false)?;
        if !self.term {
            self.emit(Inst::Jump { to: header });
        }
        self.frames.pop();
        self.start(exit);
        self.emit(Inst::Close { portal });
        Ok(())
    }

    fn lower_tx(&mut self, body: AstBlock) -> Result<(), CheckError> {
        self.emit(Inst::EnterTx);
        self.frames.push(Frame::Tx);
        self.lower_inline(body, false)?;
        if !self.term {
            self.emit(Inst::CommitTx);
        }
        self.frames.pop();
        Ok(())
    }

    fn lower_try(
        &mut self,
        body: AstBlock,
        catch: Option<Catch>,
        finally: Option<AstBlock>,
    ) -> Result<(), CheckError> {
        let read_only = self.read_only_body(body);
        let finally_block = finally.map(|_| self.fresh());
        let catch_edge = if let Some(catch) = &catch {
            let slot = self
                .facts
                .catch_slot
                .get(&catch.body.0)
                .copied()
                .ok_or_else(|| internal("catch slot"))?;
            Some((slot, self.fresh()))
        } else {
            None
        };
        let join = self.fresh();
        if let (Some(block), Some(ast)) = (finally_block, finally) {
            self.with_block(block, |low| low.lower_inline(ast, false))?;
        }
        self.emit(Inst::EnterTry {
            read_only,
            catch: catch_edge,
            finally: finally_block,
        });
        self.frames.push(Frame::Try {
            read_only,
            catch: catch_edge,
            finally: finally_block,
            phase: Phase::Body,
        });
        self.lower_inline(body, false)?;
        let mut fell_through = false;
        if !self.term {
            self.emit(Inst::LeaveTry);
            if let Some(block) = finally_block {
                self.emit_finally(block);
            }
            self.emit(Inst::Jump { to: join });
            fell_through = true;
        }
        self.frames.pop();
        let mut catch_falls = false;
        if let (Some(catch), Some((_, block))) = (catch, catch_edge) {
            catch_falls = self.fill_catch(block, catch.body, read_only, finally_block, join)?;
        }
        if fell_through || catch_falls {
            self.start(join);
        }
        Ok(())
    }

    /// Lower the catch at the outer level. `true` when the catch joins the code after the try.
    fn fill_catch(
        &mut self,
        block: BlockId,
        body: AstBlock,
        read_only: bool,
        finally_block: Option<BlockId>,
        join: BlockId,
    ) -> Result<bool, CheckError> {
        let saved_cur = self.cur;
        let saved_term = self.term;
        self.start(block);
        self.frames.push(Frame::Try {
            read_only,
            catch: None,
            finally: finally_block,
            phase: Phase::Catch,
        });
        let result = self.lower_inline(body, false);
        let mut falls = false;
        if result.is_ok() && !self.term {
            if let Some(fin) = finally_block {
                self.emit_finally(fin);
            }
            self.emit(Inst::Jump { to: join });
            falls = true;
        }
        self.frames.pop();
        self.cur = saved_cur;
        self.term = saved_term;
        result?;
        Ok(falls)
    }

    fn lower_after_commit(&mut self, body: AstBlock) -> Result<(), CheckError> {
        let callback = self.fresh();
        let depth = self.level_depth();
        self.emit(Inst::ScheduleAfterCommit {
            depth,
            body: callback,
        });
        let saved = std::mem::take(&mut self.frames);
        let result = self.with_block(callback, |low| low.lower_inline(body, false));
        self.frames = saved;
        result
    }

    fn lower_assign(&mut self, target: ExprId, value: ExprId) -> Result<(), CheckError> {
        let target = self.peel(target);
        // `record.field = value` rebuilds the record in its own slot.
        if let Some(ExprKind::Member { object, name }) =
            self.ast.expr(target).map(|expr| expr.kind.clone())
        {
            let object = self.peel(object);
            let root = self
                .facts
                .get(object)
                .and_then(|note| note.local)
                .ok_or_else(|| internal("assignment target"))?;
            let value = self.lower_value(value)?;
            self.emit(Inst::Eval {
                dst: root,
                expr: Scalar::SetField {
                    object: root,
                    name: name.text.to_string(),
                    value,
                },
            });
            return Ok(());
        }
        let dst = self
            .facts
            .get(target)
            .and_then(|note| note.local)
            .ok_or_else(|| internal("assignment target"))?;
        self.lower_into(value, dst)
    }

    fn lower_into(&mut self, id: ExprId, dst: SlotId) -> Result<(), CheckError> {
        let id = self.peel(id);
        let kind = self
            .ast
            .expr(id)
            .map(|expr| expr.kind.clone())
            .ok_or_else(|| internal("missing expression"))?;
        match kind {
            ExprKind::Literal(lit) => {
                self.emit(Inst::Const {
                    dst,
                    value: const_of(lit),
                });
                Ok(())
            }
            ExprKind::Name(_) => {
                let src = self
                    .facts
                    .get(id)
                    .and_then(|note| note.local)
                    .ok_or_else(|| internal("name was not bound"))?;
                if src != dst {
                    self.emit(Inst::Move { dst, src });
                }
                Ok(())
            }
            _ => {
                let src = self.lower_value(id)?;
                if src != dst {
                    self.emit(Inst::Move { dst, src });
                }
                Ok(())
            }
        }
    }

    fn lower_expr(&mut self, id: ExprId) -> Result<Option<SlotId>, CheckError> {
        let expr = self
            .ast
            .expr(id)
            .cloned()
            .ok_or_else(|| internal("missing expression"))?;
        match expr.kind {
            ExprKind::Paren { inner } => self.lower_expr(inner),
            ExprKind::Name(_) => self
                .facts
                .get(id)
                .and_then(|note| note.local)
                .map(Some)
                .ok_or_else(|| internal("name was not bound")),
            ExprKind::Literal(lit) => {
                let dst = self.temp(self.ty_of(id)?)?;
                self.emit(Inst::Const {
                    dst,
                    value: const_of(lit),
                });
                Ok(Some(dst))
            }
            ExprKind::Unary { op, arg } => self.lower_unary(id, op, arg),
            ExprKind::Binary { op, left, right } => self.lower_binary(id, op, left, right),
            ExprKind::Call { args, .. } => self.lower_call(id, &args),
            ExprKind::Member { object, name } => {
                let object = self.lower_value(object)?;
                if name.text.as_ref() == "length" {
                    self.eval_scalar(id, Scalar::Len(object))
                } else {
                    self.eval_scalar(
                        id,
                        Scalar::Field {
                            object,
                            name: name.text.to_string(),
                        },
                    )
                }
            }
            ExprKind::Index { object, index } => {
                let object = self.lower_value(object)?;
                let index = self.lower_value(index)?;
                self.eval_scalar(id, Scalar::Index(object, index))
            }
            ExprKind::Cast { arg, .. } => {
                let arg = self.lower_value(arg)?;
                let ty = self.ty_of(id)?;
                self.eval_scalar(id, Scalar::Cast { ty, arg })
            }
            ExprKind::Object { fields } => {
                let mut out = Vec::new();
                for field in fields {
                    out.push((field.name.text.to_string(), self.lower_value(field.value)?));
                }
                self.eval_scalar(id, Scalar::Object(out))
            }
            ExprKind::Array { elems } => {
                let mut out = Vec::new();
                for elem in elems {
                    out.push(self.lower_value(elem)?);
                }
                self.eval_scalar(id, Scalar::Array(out))
            }
            ExprKind::Template { .. } => self.lower_query_value(id),
        }
    }

    fn lower_unary(
        &mut self,
        id: ExprId,
        op: UnaryOp,
        arg: ExprId,
    ) -> Result<Option<SlotId>, CheckError> {
        let arg = self.lower_value(arg)?;
        let expr = match op {
            UnaryOp::Neg => Scalar::Neg(arg),
            UnaryOp::Not => Scalar::Not(arg),
            UnaryOp::Pos => return Ok(Some(arg)),
        };
        self.eval_scalar(id, expr)
    }

    fn lower_binary(
        &mut self,
        id: ExprId,
        op: BinaryOp,
        left: ExprId,
        right: ExprId,
    ) -> Result<Option<SlotId>, CheckError> {
        if matches!(op, BinaryOp::Eq | BinaryOp::NotEq) {
            let left_null = self.is_null_lit(left);
            let right_null = self.is_null_lit(right);
            if left_null || right_null {
                return self.lower_null_cmp(id, op, left, right, left_null, right_null);
            }
        }
        let lhs = self.lower_value(left)?;
        let rhs = self.lower_value(right)?;
        let expr = match op {
            BinaryOp::Add => Scalar::Add(lhs, rhs),
            BinaryOp::Sub => Scalar::Sub(lhs, rhs),
            BinaryOp::Mul => Scalar::Mul(lhs, rhs),
            BinaryOp::Div => Scalar::Div(lhs, rhs),
            BinaryOp::Rem => Scalar::Rem(lhs, rhs),
            BinaryOp::Eq => Scalar::Eq(lhs, rhs),
            BinaryOp::NotEq => Scalar::Ne(lhs, rhs),
            BinaryOp::Lt => Scalar::Lt(lhs, rhs),
            BinaryOp::Gt => Scalar::Gt(lhs, rhs),
            BinaryOp::LtEq => Scalar::Le(lhs, rhs),
            BinaryOp::GtEq => Scalar::Ge(lhs, rhs),
            BinaryOp::And => Scalar::And(lhs, rhs),
            BinaryOp::Or => Scalar::Or(lhs, rhs),
            BinaryOp::Nullish => Scalar::Nullish(lhs, rhs),
        };
        self.eval_scalar(id, expr)
    }

    fn lower_null_cmp(
        &mut self,
        id: ExprId,
        op: BinaryOp,
        left: ExprId,
        right: ExprId,
        left_null: bool,
        right_null: bool,
    ) -> Result<Option<SlotId>, CheckError> {
        if left_null && right_null {
            let dst = self.temp(self.ty_of(id)?)?;
            self.emit(Inst::Const {
                dst,
                value: ConstValue::Bool(matches!(op, BinaryOp::Eq)),
            });
            return Ok(Some(dst));
        }
        let arg = if left_null { right } else { left };
        let slot = self.lower_value(arg)?;
        let expr = if matches!(op, BinaryOp::NotEq) {
            Scalar::IsNotNull(slot)
        } else {
            Scalar::IsNull(slot)
        };
        self.eval_scalar(id, expr)
    }

    fn lower_call(&mut self, id: ExprId, args: &[ExprId]) -> Result<Option<SlotId>, CheckError> {
        let action = self
            .facts
            .get(id)
            .and_then(|note| note.action.clone())
            .ok_or_else(|| internal("call was not checked"))?;
        match action {
            Action::Print => {
                let Some(arg) = args.first().copied() else {
                    return Err(internal("print arity"));
                };
                let src = self.lower_value(arg)?;
                self.emit(Inst::Print { src });
                Ok(None)
            }
            Action::InTransaction => self.eval_scalar(id, Scalar::InTransaction),
            Action::TransactionLevel => self.eval_scalar(id, Scalar::TransactionLevel),
            Action::Spi {
                op,
                rel,
                effect,
                sql,
                args,
            } => {
                let mut slots = Vec::new();
                for arg in args {
                    slots.push(self.lower_value(arg)?);
                }
                let dst = self.temp(self.ty_of(id)?)?;
                self.emit(Inst::Spi {
                    op,
                    rel,
                    args: slots,
                    dst,
                    effect,
                    sql,
                });
                Ok(Some(dst))
            }
            Action::Query { .. } => Err(internal("query is not a call")),
        }
    }

    fn lower_query_value(&mut self, id: ExprId) -> Result<Option<SlotId>, CheckError> {
        let Action::Query {
            sql,
            effect,
            params,
        } = self
            .query_of(id)
            .ok_or_else(|| internal("query was not checked"))?
        else {
            return Err(internal("template is not a query"));
        };
        self.emit_query(id, sql, effect, &params)
    }

    fn emit_query(
        &mut self,
        id: ExprId,
        sql: String,
        effect: Effect,
        params: &[ExprId],
    ) -> Result<Option<SlotId>, CheckError> {
        let mut slots = Vec::new();
        for param in params {
            slots.push(self.lower_value(*param)?);
        }
        let dst = self.temp(self.ty_of(id)?)?;
        self.emit(Inst::Query {
            sql,
            params: slots,
            dst,
            effect,
        });
        Ok(Some(dst))
    }

    fn unwind(&mut self, exit: Exit) -> Result<(), CheckError> {
        let frames = self.frames.clone();
        for frame in frames.iter().rev() {
            match *frame {
                Frame::Loop { brk, cont, close } => match exit {
                    Exit::Break => {
                        self.emit(Inst::Jump { to: brk });
                        return Ok(());
                    }
                    Exit::Continue => {
                        self.emit(Inst::Jump { to: cont });
                        return Ok(());
                    }
                    Exit::Return(_) | Exit::Throw(_) => {
                        if let Some(portal) = close {
                            self.emit(Inst::Close { portal });
                        }
                    }
                },
                Frame::Tx => match exit {
                    Exit::Throw(_) => self.emit(Inst::RollbackTx),
                    Exit::Return(_) | Exit::Break | Exit::Continue => self.emit(Inst::CommitTx),
                },
                Frame::Try {
                    read_only,
                    catch,
                    finally,
                    phase,
                } => {
                    if self.unwind_try(exit, read_only, catch, finally, phase)? {
                        return Ok(());
                    }
                }
            }
        }
        match exit {
            Exit::Return(src) => self.emit(Inst::Return { src }),
            Exit::Throw(src) => self.emit(Inst::Throw { src }),
            Exit::Break | Exit::Continue => return Err(internal("jump outside a loop")),
        }
        Ok(())
    }

    /// `true` when the throw was caught and the unwind stops.
    fn unwind_try(
        &mut self,
        exit: Exit,
        read_only: bool,
        catch: Option<(SlotId, BlockId)>,
        finally: Option<BlockId>,
        phase: Phase,
    ) -> Result<bool, CheckError> {
        match (exit, phase) {
            (Exit::Throw(src), Phase::Body) => {
                if !read_only {
                    self.emit(Inst::RollbackTx);
                }
                if let Some((dst, to)) = catch {
                    self.emit(Inst::Catch { dst, src, to });
                    return Ok(true);
                }
                if let Some(body) = finally {
                    self.emit_finally(body);
                }
            }
            (Exit::Throw(_), Phase::Catch) => {
                if let Some(body) = finally {
                    self.emit_finally(body);
                }
            }
            (_, Phase::Body) => {
                self.emit(Inst::LeaveTry);
                if let Some(body) = finally {
                    self.emit_finally(body);
                }
            }
            (_, Phase::Catch) => {
                if let Some(body) = finally {
                    self.emit_finally(body);
                }
            }
        }
        Ok(false)
    }

    fn emit_finally(&mut self, body: BlockId) {
        let then = self.fresh();
        self.emit(Inst::Finally { body, then });
        self.start(then);
    }

    fn with_block(
        &mut self,
        block: BlockId,
        f: impl FnOnce(&mut Self) -> Result<(), CheckError>,
    ) -> Result<(), CheckError> {
        let saved_cur = self.cur;
        let saved_term = self.term;
        self.start(block);
        let result = f(self);
        self.cur = saved_cur;
        self.term = saved_term;
        result
    }

    fn level_depth(&self) -> u32 {
        u32::try_from(
            self.frames
                .iter()
                .filter(|frame| frame.holds_level())
                .count(),
        )
        .expect("depth fits in u32")
    }

    fn read_only_body(&self, body: AstBlock) -> bool {
        let mut effects = Vec::new();
        self.collect_block(body, &mut effects);
        !holds_savepoint(&effects)
    }

    fn collect_block(&self, id: AstBlock, effects: &mut Vec<Effect>) {
        let Some(block) = self.ast.block(id) else {
            return;
        };
        for stmt in &block.stmts {
            self.collect_stmt(*stmt, effects);
        }
        if let Some(tail) = block.tail {
            self.collect_expr(tail, effects);
        }
    }

    fn collect_stmt(&self, id: StmtId, effects: &mut Vec<Effect>) {
        let Some(stmt) = self.ast.stmt(id) else {
            return;
        };
        match &stmt.kind {
            StmtKind::SqlCommand { .. } => {
                if let Some((_, effect, _, _, _)) = self.facts.sql_command.get(&id.0) {
                    effects.push(*effect);
                }
            }
            StmtKind::SqlInto { .. } => {
                if let Some((_, effect, _, _, _, _)) = self.facts.sql_into.get(&id.0) {
                    effects.push(*effect);
                }
            }
            StmtKind::AfterCommit { .. }
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Type { .. } => {}
            StmtKind::Decl { init, .. } => {
                if let Some(init) = init {
                    self.collect_expr(*init, effects);
                }
            }
            StmtKind::Assign { target, value } => {
                self.collect_expr(*target, effects);
                self.collect_expr(*value, effects);
            }
            StmtKind::If {
                cond,
                then_body,
                else_branch,
            } => {
                self.collect_expr(*cond, effects);
                self.collect_block(*then_body, effects);
                if let Some(branch) = else_branch {
                    self.collect_else(branch, effects);
                }
            }
            StmtKind::While { cond, body } => {
                self.collect_expr(*cond, effects);
                self.collect_block(*body, effects);
            }
            StmtKind::For { iter, body, .. } => {
                self.collect_expr(*iter, effects);
                self.collect_block(*body, effects);
            }
            StmtKind::Try {
                body,
                catch,
                finally,
            } => {
                self.collect_block(*body, effects);
                if let Some(catch) = catch {
                    self.collect_block(catch.body, effects);
                }
                if let Some(finally) = finally {
                    self.collect_block(*finally, effects);
                }
            }
            StmtKind::Transaction { body } => self.collect_block(*body, effects),
            StmtKind::Return { value } => {
                if let Some(value) = value {
                    self.collect_expr(*value, effects);
                }
            }
            StmtKind::ReturnQuery { .. } => {}
            StmtKind::Throw { value } | StmtKind::Expr { expr: value } => {
                self.collect_expr(*value, effects);
            }
        }
    }

    fn collect_else(&self, branch: &Else, effects: &mut Vec<Effect>) {
        match branch {
            Else::Block(body) => self.collect_block(*body, effects),
            Else::If(stmt) => self.collect_stmt(*stmt, effects),
        }
    }

    fn collect_expr(&self, id: ExprId, effects: &mut Vec<Effect>) {
        if let Some(effect) = self
            .facts
            .get(id)
            .and_then(|note| note.action.as_ref())
            .and_then(Action::effect)
        {
            effects.push(effect);
        }
        let Some(expr) = self.ast.expr(id) else {
            return;
        };
        match &expr.kind {
            ExprKind::Literal(_) | ExprKind::Name(_) => {}
            ExprKind::Unary { arg, .. }
            | ExprKind::Paren { inner: arg }
            | ExprKind::Cast { arg, .. } => {
                self.collect_expr(*arg, effects);
            }
            ExprKind::Binary { left, right, .. } => {
                self.collect_expr(*left, effects);
                self.collect_expr(*right, effects);
            }
            ExprKind::Call { callee, args } => {
                self.collect_expr(*callee, effects);
                for arg in args {
                    self.collect_expr(*arg, effects);
                }
            }
            ExprKind::Member { object, .. } => self.collect_expr(*object, effects),
            ExprKind::Index { object, index } => {
                self.collect_expr(*object, effects);
                self.collect_expr(*index, effects);
            }
            ExprKind::Object { fields } => {
                for field in fields {
                    self.collect_expr(field.value, effects);
                }
            }
            ExprKind::Array { elems } => {
                for elem in elems {
                    self.collect_expr(*elem, effects);
                }
            }
            ExprKind::Template { tag, parts, .. } => {
                self.collect_expr(*tag, effects);
                for part in parts {
                    if let amphi_pl_syntax::TemplatePart::Expr(expr) = part {
                        self.collect_expr(*expr, effects);
                    }
                }
            }
        }
    }

    fn query_of(&self, id: ExprId) -> Option<Action> {
        let id = self.peel(id);
        match self.facts.get(id).and_then(|note| note.action.clone()) {
            Some(action @ Action::Query { .. }) => Some(action),
            _ => None,
        }
    }

    fn peel(&self, mut id: ExprId) -> ExprId {
        while let Some(Expr {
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
            self.ast.expr(id).map(|expr| &expr.kind),
            Some(ExprKind::Literal(Literal::Null))
        )
    }

    fn eval_scalar(&mut self, id: ExprId, expr: Scalar) -> Result<Option<SlotId>, CheckError> {
        let dst = self.temp(self.ty_of(id)?)?;
        self.emit(Inst::Eval { dst, expr });
        Ok(Some(dst))
    }

    fn lower_value(&mut self, id: ExprId) -> Result<SlotId, CheckError> {
        self.lower_expr(id)?.ok_or_else(|| internal("void value"))
    }

    fn ty_of(&self, id: ExprId) -> Result<Ty, CheckError> {
        self.facts
            .get(id)
            .map(|note| note.ty.clone())
            .ok_or_else(|| internal("expression was not checked"))
    }

    fn value_ty(&self, slot: SlotId) -> Result<Ty, CheckError> {
        match self.slots.get(slot.0 as usize).map(|slot| &slot.ty) {
            Some(SlotTy::Value(ty)) => Ok(ty.clone()),
            _ => Err(internal("slot is not a value")),
        }
    }

    fn bool_or_void(&self) -> Ty {
        self.facts.bool_ty.clone().unwrap_or_else(Ty::void)
    }

    fn temp(&mut self, ty: Ty) -> Result<SlotId, CheckError> {
        let n = self.temp_count;
        self.temp_count += 1;
        let id = SlotId(u32::try_from(self.slots.len()).expect("slot count fits in u32"));
        self.slots.push(Slot {
            name: format!("t{n}"),
            ty: SlotTy::Value(ty),
        });
        Ok(id)
    }

    fn portal(&mut self) -> Result<SlotId, CheckError> {
        let n = self.portal_count;
        self.portal_count += 1;
        let id = SlotId(u32::try_from(self.slots.len()).expect("slot count fits in u32"));
        self.slots.push(Slot {
            name: format!("p{n}"),
            ty: SlotTy::Portal,
        });
        Ok(id)
    }

    fn fresh(&mut self) -> BlockId {
        let id = BlockId(u32::try_from(self.blocks.len()).expect("block count fits in u32"));
        self.blocks.push(Block { insts: Vec::new() });
        id
    }

    fn start(&mut self, id: BlockId) {
        self.cur = id;
        self.term = false;
    }

    fn emit(&mut self, inst: Inst) {
        if self.term {
            return;
        }
        let done = inst.is_terminator();
        self.blocks[self.cur.0 as usize].insts.push(inst);
        if done {
            self.term = true;
        }
    }
}

impl Frame {
    fn holds_level(self) -> bool {
        match self {
            Frame::Tx => true,
            Frame::Try { read_only, .. } => !read_only,
            Frame::Loop { .. } => false,
        }
    }
}

fn const_of(lit: Literal) -> ConstValue {
    match lit {
        Literal::Null => ConstValue::Null,
        Literal::Bool(value) => ConstValue::Bool(value),
        Literal::Number(text) => ConstValue::Number(text.to_string()),
        Literal::String(text) => ConstValue::String(text.to_string()),
    }
}

fn unique_name(used: &mut BTreeMap<String, u32>, name: &str, index: u32) -> String {
    let seen = used.entry(name.to_owned()).or_insert(0);
    let out = if *seen == 0 {
        name.to_owned()
    } else {
        format!("{name}#{index}")
    };
    *seen += 1;
    out
}

fn internal(message: &str) -> CheckError {
    CheckError::new(
        format!("internal: {message}"),
        amphi_pl_syntax::Span::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::holds_savepoint;
    use crate::caps::Effect;

    #[test]
    fn immediate_does_not_hold_a_savepoint() {
        assert!(!holds_savepoint(&[
            Effect::Immediate,
            Effect::Read,
            Effect::Pure,
        ]));
        assert!(holds_savepoint(&[Effect::Immediate, Effect::Transactional]));
    }
}
