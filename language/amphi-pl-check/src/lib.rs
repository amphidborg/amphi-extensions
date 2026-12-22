//! `amphi-pl-check`: names, types, and the instruction list for a PL/Amphi body
//! (`docs/spec/plamphi-plano.md` L1, `docs/spec/plamphi-l2.md`).
//!
//! # Why
//! The parser (`amphi-pl-syntax`) keeps every name as text, so it can be tested with no catalog.
//! A body is only safe to run once those names are oids: `db.orders` might be two different
//! relations, `T?` must not flow where `T` is required, and a `sql` hole must be a value rather
//! than a piece of query text.
//!
//! # Where it fits
//! Between the syntax crate and the interpreter. It depends on the catalog trait and on a
//! [`SqlBind`] implementation. It does not depend on `amphi-sql`, `amphi-binder`, or `amphi-expr`,
//! and it does not execute anything. Relation behaviour comes from [`capabilities`]; this crate
//! does not special-case tables, queues, or memory.
//!
//! # Impact
//! [`check`] returns the body's dependencies, its result type, and warnings (a transactional
//! call inside `afterCommit`). [`lower`] returns the same check, then the instruction list.
//! A failed body is a [`CheckError`] with a span and is not lowered. The dependency list is
//! what a later catalog table stores; this crate only builds the vector.

mod caps;
mod check;
mod facts;
mod ir;
mod lower;
mod sql;
mod ty;

pub use amphi_pl_catalog::{
    Attribute, Catalog as PlCatalog, IndexInfo, Oid, Relation, RelationKind as RelKind, Schema,
    TypeInfo,
};
pub use amphi_pl_syntax::Span;
pub use caps::{Capability, Effect, OpKind, capabilities};
pub use check::{CheckError, Checked, Env, Warning, check};
pub use ir::{Block, BlockId, ConstValue, Inst, Ir, Scalar, Slot, SlotId, SlotTy, to_ir};
pub use lower::lower;
pub use sql::{DenySql, SqlBind, SqlBound, SqlCommandBound, SqlParameter, SqlRequest};
pub use ty::{Dependency, Ty, TyKind};
