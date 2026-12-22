//! Small, engine-independent catalog contract consumed by PLAmphi.
//!
//! These values are metadata snapshots, not catalog handles. The engine remains the authority
//! that assigns OIDs; an extension may only observe the OIDs supplied by the host.

use std::collections::BTreeMap;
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

/// An engine-independent catalog snapshot used while compiling a language body.
///
/// This catalog deliberately has no OID allocator. Every object is inserted with the OID
/// supplied by the host, preserving the rule that extensions observe engine-assigned OIDs and
/// never choose or mutate them.
#[derive(Clone, Debug, Default)]
pub struct MemCatalog {
    schemas: BTreeMap<Oid, Schema>,
    schema_names: BTreeMap<String, Oid>,
    relations: BTreeMap<Oid, Relation>,
    relation_names: BTreeMap<(Oid, String), Oid>,
    attributes: BTreeMap<Oid, Vec<Attribute>>,
    indexes: BTreeMap<Oid, Vec<IndexInfo>>,
    types: BTreeMap<Oid, TypeInfo>,
}

impl MemCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_schema(&mut self, schema: Schema) -> Result<(), String> {
        if self.schemas.contains_key(&schema.oid) || self.schema_names.contains_key(&schema.name) {
            return Err(format!("duplicate schema {}", schema.name));
        }
        self.schema_names.insert(schema.name.clone(), schema.oid);
        self.schemas.insert(schema.oid, schema);
        Ok(())
    }

    /// Inserts a relation with the host-provided schema and relation OIDs.
    pub fn insert_relation_in(&mut self, schema: Oid, relation: Relation) -> Result<(), String> {
        if !self.schemas.contains_key(&schema) {
            return Err(format!("unknown schema OID {schema}"));
        }
        if self.relations.contains_key(&relation.oid)
            || self
                .relation_names
                .contains_key(&(schema, relation.name.clone()))
        {
            return Err(format!("duplicate relation {}", relation.name));
        }
        self.relation_names
            .insert((schema, relation.name.clone()), relation.oid);
        self.relations.insert(relation.oid, relation);
        Ok(())
    }

    pub fn insert_attribute(&mut self, relation: Oid, attribute: Attribute) -> Result<(), String> {
        if !self.relations.contains_key(&relation) {
            return Err(format!("unknown relation OID {relation}"));
        }
        self.attributes.entry(relation).or_default().push(attribute);
        Ok(())
    }

    pub fn insert_index(&mut self, table: Oid, index: IndexInfo) -> Result<(), String> {
        if !self.relations.contains_key(&table) {
            return Err(format!("unknown relation OID {table}"));
        }
        self.indexes.entry(table).or_default().push(index);
        Ok(())
    }

    pub fn insert_type(&mut self, ty: TypeInfo) -> Result<(), String> {
        if self.types.contains_key(&ty.oid) {
            return Err(format!("duplicate type OID {}", ty.oid));
        }
        self.types.insert(ty.oid, ty);
        Ok(())
    }
}

impl Catalog for MemCatalog {
    fn schema_by_name(&self, name: &str) -> Option<Schema> {
        self.schema_names
            .get(name)
            .and_then(|oid| self.schemas.get(oid))
            .cloned()
    }

    fn schema_by_oid(&self, oid: Oid) -> Option<Schema> {
        self.schemas.get(&oid).cloned()
    }

    fn relation_by_name(&self, schema: Oid, name: &str) -> Option<Relation> {
        self.relation_names
            .get(&(schema, name.to_owned()))
            .and_then(|oid| self.relations.get(oid))
            .cloned()
    }

    fn relation_by_oid(&self, oid: Oid) -> Option<Relation> {
        self.relations.get(&oid).cloned()
    }

    fn attributes(&self, rel: Oid) -> Vec<Attribute> {
        self.attributes.get(&rel).cloned().unwrap_or_default()
    }

    fn indexes_of(&self, table: Oid) -> Vec<IndexInfo> {
        self.indexes.get(&table).cloned().unwrap_or_default()
    }

    fn type_by_oid(&self, oid: Oid) -> Option<TypeInfo> {
        self.types.get(&oid).cloned()
    }

    fn type_by_name(&self, name: &str) -> Option<TypeInfo> {
        self.types.values().find(|ty| ty.name == name).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_preserves_host_assigned_oids() {
        let mut catalog = MemCatalog::new();
        catalog
            .insert_schema(Schema {
                oid: Oid(42),
                name: "app".into(),
            })
            .unwrap();
        catalog
            .insert_relation_in(
                Oid(42),
                Relation {
                    oid: Oid(9001),
                    name: "items".into(),
                    kind: RelationKind::Table,
                },
            )
            .unwrap();
        catalog
            .insert_attribute(
                Oid(9001),
                Attribute {
                    attno: 1,
                    name: "id".into(),
                    type_oid: Oid(23),
                    not_null: true,
                    dropped: false,
                },
            )
            .unwrap();
        assert_eq!(catalog.schema_by_name("app").unwrap().oid, Oid(42));
        assert_eq!(
            catalog.relation_by_name(Oid(42), "items").unwrap().oid,
            Oid(9001)
        );
        assert_eq!(catalog.attributes(Oid(9001))[0].type_oid, Oid(23));
    }
}
