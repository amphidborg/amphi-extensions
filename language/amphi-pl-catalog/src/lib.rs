//! Small, engine-independent catalog contract consumed by PLAmphi.
//!
//! These values are metadata snapshots, not catalog handles. The engine remains the authority
//! that assigns OIDs; an extension may only observe the OIDs supplied by the host.

use std::fmt;

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid(pub u32);

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationKind {
    Table,
    Queue,
    Memory,
    Collection,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    pub oid: Oid,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relation {
    pub oid: Oid,
    pub name: String,
    pub kind: RelationKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attribute {
    pub attno: u16,
    pub name: String,
    pub type_oid: Oid,
    pub not_null: bool,
    pub dropped: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexInfo {
    pub unique: bool,
    pub columns: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeInfo {
    pub oid: Oid,
    pub name: String,
}

pub trait Catalog {
    fn schema_by_name(&self, name: &str) -> Option<Schema>;
    fn schema_by_oid(&self, oid: Oid) -> Option<Schema>;
    fn relation_by_name(&self, schema: Oid, name: &str) -> Option<Relation>;
    fn relation_by_oid(&self, oid: Oid) -> Option<Relation>;
    fn attributes(&self, rel: Oid) -> Vec<Attribute>;
    fn indexes_of(&self, table: Oid) -> Vec<IndexInfo>;
    fn type_by_oid(&self, oid: Oid) -> Option<TypeInfo>;
    fn type_by_name(&self, name: &str) -> Option<TypeInfo>;
}
