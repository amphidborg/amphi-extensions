//! What the checker keeps so the lowerer does not resolve names again.
//!
//! Why: a second catalog walk could accept a different OID than the one the type check
//! recorded. The lowerer reads this table and the syntax tree, and that is the whole input.

use crate::Oid;
use crate::caps::{Effect, OpKind};
use crate::ir::SlotId;
use crate::ty::Ty;
use amphi_pl_syntax::ExprId;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub(crate) struct Local {
    pub name: String,
    pub ty: Ty,
}

#[derive(Clone, Debug)]
pub(crate) struct ExprNote {
    pub ty: Ty,
    pub local: Option<SlotId>,
    pub action: Option<Action>,
}

#[derive(Clone, Debug)]
pub(crate) enum Action {
    Spi {
        rel: Oid,
        op: OpKind,
        effect: Effect,
        sql: String,
        args: Vec<ExprId>,
    },
    Query {
        sql: String,
        effect: Effect,
        params: Vec<ExprId>,
    },
    Print,
    InTransaction,
    TransactionLevel,
}

impl Action {
    pub(crate) fn effect(&self) -> Option<Effect> {
        match self {
            Action::Spi { effect, .. } | Action::Query { effect, .. } => Some(*effect),
            Action::Print => Some(Effect::Immediate),
            Action::InTransaction | Action::TransactionLevel => Some(Effect::Pure),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Facts {
    pub locals: Vec<Local>,
    exprs: Vec<Option<ExprNote>>,
    /// Statement id → slot, for `let` and `const`.
    pub decl_slot: BTreeMap<u32, SlotId>,
    /// `for` statement id → the loop variable's slot.
    pub for_slot: BTreeMap<u32, SlotId>,
    /// Catch body block id → the error slot.
    pub catch_slot: BTreeMap<u32, SlotId>,
    /// SQL command statement id → checked SQL and effect.
    pub sql_command: BTreeMap<u32, (String, Effect, Vec<SlotId>, SlotId, SlotId)>,
    /// SQL INTO statement id → SQL, effect, parameters, target, FOUND and ROW_COUNT slots.
    pub sql_into: BTreeMap<u32, (String, Effect, Vec<SlotId>, SlotId, SlotId, SlotId)>,
    pub found_slot: Option<SlotId>,
    pub row_count_slot: Option<SlotId>,
    pub int_ty: Option<Ty>,
    pub bool_ty: Option<Ty>,
}

impl Facts {
    pub(crate) fn alloc_local(&mut self, name: String, ty: Ty) -> SlotId {
        let id = SlotId(u32::try_from(self.locals.len()).expect("slot count fits in u32"));
        self.locals.push(Local { name, ty });
        id
    }

    pub(crate) fn fill(&mut self, id: ExprId, ty: Ty, local: Option<SlotId>) {
        let note = self.ensure(id);
        note.ty = ty;
        note.local = local.or(note.local);
    }

    pub(crate) fn set_action(&mut self, id: ExprId, action: Action) {
        self.ensure(id).action = Some(action);
    }

    pub(crate) fn get(&self, id: ExprId) -> Option<&ExprNote> {
        self.exprs.get(id.0 as usize)?.as_ref()
    }

    fn ensure(&mut self, id: ExprId) -> &mut ExprNote {
        let index = id.0 as usize;
        if self.exprs.len() <= index {
            self.exprs.resize_with(index + 1, || None);
        }
        if self.exprs[index].is_none() {
            self.exprs[index] = Some(ExprNote {
                ty: Ty::void(),
                local: None,
                action: None,
            });
        }
        self.exprs[index]
            .as_mut()
            .expect("the note was just filled")
    }
}
