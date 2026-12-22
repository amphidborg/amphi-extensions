//! The instruction list a checked body lowers to (`docs/spec/plamphi-l2.md`).
//!
//! Why: the interpreter should walk a flat list, not the syntax tree. Indexes instead of
//! pointers keep the value shareable across threads and printable in tests.
//!
//! Where it fits: [`lower`](crate::lower) fills this. Nothing here runs a transaction or a query.
//! `read_only` on [`Inst::EnterTry`] is the savepoint decision, already made.

use crate::Oid;
use crate::caps::{Effect, OpKind};
use crate::ty::Ty;
use crate::PlCatalog;
use std::fmt::{self, Write};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlotId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ir {
    pub slots: Vec<Slot>,
    pub blocks: Vec<Block>,
    pub entry: BlockId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    /// `x` for a local, `t0` for a temporary, `p0` for a cursor.
    pub name: String,
    pub ty: SlotTy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotTy {
    Value(Ty),
    /// A `for` over `sql` keeps the portal here. It has no catalog type.
    Portal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub insts: Vec<Inst>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConstValue {
    Null,
    Bool(bool),
    /// Digits as written (`1`, `1.5`).
    Number(String),
    String(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scalar {
    Neg(SlotId),
    Not(SlotId),
    Add(SlotId, SlotId),
    Sub(SlotId, SlotId),
    Mul(SlotId, SlotId),
    Div(SlotId, SlotId),
    Rem(SlotId, SlotId),
    Eq(SlotId, SlotId),
    Ne(SlotId, SlotId),
    Lt(SlotId, SlotId),
    Gt(SlotId, SlotId),
    Le(SlotId, SlotId),
    Ge(SlotId, SlotId),
    IsNull(SlotId),
    IsNotNull(SlotId),
    And(SlotId, SlotId),
    Or(SlotId, SlotId),
    Nullish(SlotId, SlotId),
    Cast {
        ty: Ty,
        arg: SlotId,
    },
    Index(SlotId, SlotId),
    Len(SlotId),
    InTransaction,
    TransactionLevel,
    Object(Vec<(String, SlotId)>),
    Array(Vec<SlotId>),
    Field {
        object: SlotId,
        name: String,
    },
    /// The record `object` with `name` replaced by `value` (`x.name = value`).
    SetField {
        object: SlotId,
        name: String,
        value: SlotId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inst {
    Const {
        dst: SlotId,
        value: ConstValue,
    },
    Move {
        dst: SlotId,
        src: SlotId,
    },
    Eval {
        dst: SlotId,
        expr: Scalar,
    },
    Jump {
        to: BlockId,
    },
    JumpIf {
        cond: SlotId,
        then: BlockId,
        else_: BlockId,
    },
    Return {
        src: Option<SlotId>,
    },
    Throw {
        src: SlotId,
    },
    EnterTx,
    CommitTx,
    RollbackTx,
    /// `catch` and `finally` are for a failure the instruction list did not spell out
    /// (a SPI error). The printer still shows only `read_only`.
    EnterTry {
        read_only: bool,
        catch: Option<(SlotId, BlockId)>,
        finally: Option<BlockId>,
    },
    LeaveTry,
    /// `src` is the thrown value. The printer still shows `catch <dst> -> <block>`.
    Catch {
        dst: SlotId,
        src: SlotId,
        to: BlockId,
    },
    Finally {
        body: BlockId,
        then: BlockId,
    },
    ScheduleAfterCommit {
        depth: u32,
        body: BlockId,
    },
    Spi {
        op: OpKind,
        rel: Oid,
        args: Vec<SlotId>,
        dst: SlotId,
        effect: Effect,
        sql: String,
    },
    Query {
        sql: String,
        params: Vec<SlotId>,
        dst: SlotId,
        effect: Effect,
    },
    SqlCommand {
        sql: String,
        params: Vec<SlotId>,
        found: SlotId,
        row_count: SlotId,
        effect: Effect,
    },
    SqlInto {
        sql: String,
        params: Vec<SlotId>,
        dst: SlotId,
        found: SlotId,
        row_count: SlotId,
        effect: Effect,
    },
    Print {
        src: SlotId,
    },
    CheckInterrupt,
    Open {
        portal: SlotId,
        sql: String,
        params: Vec<SlotId>,
        effect: Effect,
        row_ty: Ty,
    },
    Fetch {
        portal: SlotId,
        dst: SlotId,
        else_: BlockId,
    },
    Close {
        portal: SlotId,
    },
}

impl Inst {
    pub(crate) fn is_terminator(&self) -> bool {
        matches!(
            self,
            Inst::Jump { .. }
                | Inst::JumpIf { .. }
                | Inst::Return { .. }
                | Inst::Throw { .. }
                | Inst::Catch { .. }
                | Inst::Finally { .. }
        )
    }
}

/// One instruction per line, slots first. Printing twice yields the same text.
pub fn to_ir(ir: &Ir, catalog: &dyn PlCatalog) -> String {
    let mut out = String::new();
    for (i, slot) in ir.slots.iter().enumerate() {
        let _ = writeln!(out, "slot {i} {}: {}", slot.name, slot.ty.render(catalog));
    }
    if !ir.slots.is_empty() && !ir.blocks.is_empty() {
        out.push('\n');
    }
    for (i, block) in ir.blocks.iter().enumerate() {
        let _ = writeln!(out, "block {i}:");
        for inst in &block.insts {
            out.push_str("  ");
            out.push_str(&inst.render(ir, catalog));
            out.push('\n');
        }
    }
    out
}

impl SlotTy {
    fn render(&self, catalog: &dyn PlCatalog) -> String {
        match self {
            SlotTy::Value(ty) => ty.render(catalog),
            SlotTy::Portal => "portal".to_owned(),
        }
    }
}

impl Inst {
    fn render(&self, ir: &Ir, catalog: &dyn PlCatalog) -> String {
        let slot = |id: SlotId| slot_name(ir, id);
        let block = |id: BlockId| id.0.to_string();
        match self {
            Inst::Const { dst, value } => format!("const {} = {}", slot(*dst), value.render()),
            Inst::Move { dst, src } => format!("move {} = {}", slot(*dst), slot(*src)),
            Inst::Eval { dst, expr } => {
                format!("eval {} = {}", slot(*dst), expr.render(ir, catalog))
            }
            Inst::Jump { to } => format!("jump {}", block(*to)),
            Inst::JumpIf { cond, then, else_ } => {
                format!("jump_if {} {} {}", slot(*cond), block(*then), block(*else_))
            }
            Inst::Return { src: None } => "return".to_owned(),
            Inst::Return { src: Some(src) } => format!("return {}", slot(*src)),
            Inst::Throw { src } => format!("throw {}", slot(*src)),
            Inst::EnterTx => "enter_tx".to_owned(),
            Inst::CommitTx => "commit_tx".to_owned(),
            Inst::RollbackTx => "rollback_tx".to_owned(),
            Inst::EnterTry { read_only, .. } => format!("enter_try read_only={read_only}"),
            Inst::LeaveTry => "leave_try".to_owned(),
            Inst::Catch { dst, to, .. } => format!("catch {} -> {}", slot(*dst), block(*to)),
            Inst::Finally { body, then } => {
                format!("finally {} then {}", block(*body), block(*then))
            }
            Inst::ScheduleAfterCommit { depth, body } => {
                format!("schedule_after_commit depth={depth} {}", block(*body))
            }
            Inst::Spi {
                op,
                rel,
                args,
                dst,
                effect,
                sql,
            } => format!(
                "spi {} rel={rel} args={} dst={} effect={} sql={}",
                op_name(*op),
                join_slots(ir, args),
                slot(*dst),
                effect_name(*effect),
                quote(sql),
            ),
            Inst::Query {
                sql,
                params,
                dst,
                effect,
            } => format!(
                "query {} params={} dst={} effect={}",
                quote(sql),
                join_slots(ir, params),
                slot(*dst),
                effect_name(*effect),
            ),
            Inst::SqlCommand {
                sql,
                params,
                found,
                row_count,
                effect,
            } => {
                format!(
                    "sql_command {} params={} found={} row_count={} effect={}",
                    quote(sql),
                    join_slots(ir, params),
                    slot(*found),
                    slot(*row_count),
                    effect_name(*effect)
                )
            }
            Inst::SqlInto {
                sql,
                params,
                dst,
                found,
                row_count,
                effect,
            } => format!(
                "sql_into {} params={} dst={} found={} row_count={} effect={}",
                quote(sql),
                join_slots(ir, params),
                slot(*dst),
                slot(*found),
                slot(*row_count),
                effect_name(*effect)
            ),
            Inst::Print { src } => format!("print {}", slot(*src)),
            Inst::CheckInterrupt => "check_interrupt".to_owned(),
            Inst::Open {
                portal,
                sql,
                params,
                effect,
                row_ty: _,
            } => format!(
                "open {} = query {} params={} effect={}",
                slot(*portal),
                quote(sql),
                join_slots(ir, params),
                effect_name(*effect),
            ),
            Inst::Fetch { portal, dst, else_ } => {
                format!(
                    "fetch {} -> {} else {}",
                    slot(*portal),
                    slot(*dst),
                    block(*else_)
                )
            }
            Inst::Close { portal } => format!("close {}", slot(*portal)),
        }
    }
}

impl ConstValue {
    fn render(&self) -> String {
        match self {
            ConstValue::Null => "null".to_owned(),
            ConstValue::Bool(true) => "true".to_owned(),
            ConstValue::Bool(false) => "false".to_owned(),
            ConstValue::Number(text) => text.clone(),
            ConstValue::String(text) => quote(text),
        }
    }
}

impl Scalar {
    fn render(&self, ir: &Ir, catalog: &dyn PlCatalog) -> String {
        let slot = |id: &SlotId| slot_name(ir, *id);
        match self {
            Scalar::Neg(a) => format!("neg {}", slot(a)),
            Scalar::Not(a) => format!("not {}", slot(a)),
            Scalar::Add(a, b) => format!("add {} {}", slot(a), slot(b)),
            Scalar::Sub(a, b) => format!("sub {} {}", slot(a), slot(b)),
            Scalar::Mul(a, b) => format!("mul {} {}", slot(a), slot(b)),
            Scalar::Div(a, b) => format!("div {} {}", slot(a), slot(b)),
            Scalar::Rem(a, b) => format!("rem {} {}", slot(a), slot(b)),
            Scalar::Eq(a, b) => format!("eq {} {}", slot(a), slot(b)),
            Scalar::Ne(a, b) => format!("ne {} {}", slot(a), slot(b)),
            Scalar::Lt(a, b) => format!("lt {} {}", slot(a), slot(b)),
            Scalar::Gt(a, b) => format!("gt {} {}", slot(a), slot(b)),
            Scalar::Le(a, b) => format!("le {} {}", slot(a), slot(b)),
            Scalar::Ge(a, b) => format!("ge {} {}", slot(a), slot(b)),
            Scalar::IsNull(a) => format!("is_null {}", slot(a)),
            Scalar::IsNotNull(a) => format!("is_not_null {}", slot(a)),
            Scalar::And(a, b) => format!("and {} {}", slot(a), slot(b)),
            Scalar::Or(a, b) => format!("or {} {}", slot(a), slot(b)),
            Scalar::Nullish(a, b) => format!("nullish {} {}", slot(a), slot(b)),
            Scalar::Cast { ty, arg } => format!("cast {} {}", ty.render(catalog), slot(arg)),
            Scalar::Index(a, b) => format!("index {} {}", slot(a), slot(b)),
            Scalar::Len(a) => format!("len {}", slot(a)),
            Scalar::InTransaction => "in_transaction".to_owned(),
            Scalar::TransactionLevel => "transaction_level".to_owned(),
            Scalar::Object(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(name, id)| format!("{name}={}", slot(id)))
                    .collect();
                format!("object {}", parts.join(","))
            }
            Scalar::Array(elems) => format!("array {}", join_slots(ir, elems)),
            Scalar::Field { object, name } => format!("field {} {name}", slot(object)),
            Scalar::SetField {
                object,
                name,
                value,
            } => {
                format!("set_field {} {name} {}", slot(object), slot(value))
            }
        }
    }
}

fn slot_name(ir: &Ir, id: SlotId) -> String {
    ir.slots
        .get(id.0 as usize)
        .map(|s| s.name.clone())
        .unwrap_or_else(|| format!("slot{}", id.0))
}

fn join_slots(ir: &Ir, ids: &[SlotId]) -> String {
    ids.iter()
        .map(|id| slot_name(ir, *id))
        .collect::<Vec<_>>()
        .join(",")
}

fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

pub(crate) fn op_name(op: OpKind) -> &'static str {
    match op {
        OpKind::Get => "get",
        OpKind::Insert => "insert",
        OpKind::Delete => "delete",
        OpKind::Send => "send",
    }
}

pub(crate) fn effect_name(effect: Effect) -> &'static str {
    match effect {
        Effect::Pure => "pure",
        Effect::Read => "read",
        Effect::Transactional => "transactional",
        Effect::Immediate => "immediate",
    }
}

impl fmt::Display for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ty::Ty;
    use amphi_catalog::MemCatalog;

    #[test]
    fn a_hand_built_block_prints_twice_the_same_way() {
        let ir = Ir {
            entry: BlockId(0),
            slots: vec![Slot {
                name: "t0".to_owned(),
                ty: SlotTy::Value(Ty::void()),
            }],
            blocks: vec![Block {
                insts: vec![Inst::EnterTx, Inst::CommitTx, Inst::Return { src: None }],
            }],
        };
        let catalog = MemCatalog::bootstrap();
        let text = to_ir(&ir, &catalog);
        assert_eq!(text, to_ir(&ir, &catalog));
        assert_eq!(
            text,
            "\
slot 0 t0: void

block 0:
  enter_tx
  commit_tx
  return
"
        );
    }
}
