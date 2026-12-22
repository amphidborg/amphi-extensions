//! Types the checker carries. Identity is a catalog OID (`docs/spec/plamphi-decisoes.md` §5).
//!
//! Why: PL/Amphi has no type list of its own. `int` is whatever the catalog calls `int`, and
//! `T?` is that type plus a nullability bit the catalog column does not store on its own.
//! Arrays are a count of dimensions here, because the catalog has no array types yet.

use crate::{Oid, PlCatalog};
use std::fmt;

/// One catalog object a body uses. `attno` is set when a column is used; the relation itself
/// is recorded again with `attno: None`. The checker sorts these so tests can compare them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Dependency {
    pub oid: Oid,
    pub attno: Option<u16>,
}

/// A type in a body. `nullable` is the outer `?`: `int?[]` is an array of nullable ints,
/// `int[]?` is a nullable array of ints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ty {
    pub kind: TyKind,
    pub nullable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TyKind {
    Void,
    /// A catalog scalar. The oid is the type's oid.
    Scalar(Oid),
    /// A relation's row. The oid is the relation's oid.
    Row(Oid),
    /// The value bound by `catch`.
    Error,
    Array(Box<Ty>),
    /// Field order is the order written.
    Object(Vec<(String, Ty)>),
}

impl Ty {
    pub fn void() -> Self {
        Self {
            kind: TyKind::Void,
            nullable: false,
        }
    }

    pub fn error() -> Self {
        Self {
            kind: TyKind::Error,
            nullable: false,
        }
    }

    pub fn scalar(oid: Oid) -> Self {
        Self {
            kind: TyKind::Scalar(oid),
            nullable: false,
        }
    }

    pub fn row(rel: Oid) -> Self {
        Self {
            kind: TyKind::Row(rel),
            nullable: false,
        }
    }

    pub fn array(inner: Ty) -> Self {
        Self {
            kind: TyKind::Array(Box::new(inner)),
            nullable: false,
        }
    }

    pub fn object(fields: Vec<(String, Ty)>) -> Self {
        Self {
            kind: TyKind::Object(fields),
            nullable: false,
        }
    }

    pub fn with_nullable(mut self, nullable: bool) -> Self {
        self.nullable = nullable;
        self
    }

    pub fn nullable(self) -> Self {
        self.with_nullable(true)
    }

    pub fn not_null(self) -> Self {
        self.with_nullable(false)
    }

    /// A name a test or an error can show. Unknown oids fall back to the number.
    pub fn render(&self, catalog: &dyn PlCatalog) -> String {
        let mut text = self.render_kind(catalog);
        if self.nullable {
            text.push('?');
        }
        text
    }

    fn render_kind(&self, catalog: &dyn PlCatalog) -> String {
        match &self.kind {
            TyKind::Void => "void".to_owned(),
            TyKind::Error => "Error".to_owned(),
            TyKind::Scalar(oid) => catalog
                .type_by_oid(*oid)
                .map(|t| t.name)
                .unwrap_or_else(|| format!("type {oid}")),
            TyKind::Row(oid) => catalog
                .relation_by_oid(*oid)
                .map(|r| r.name)
                .unwrap_or_else(|| format!("relation {oid}")),
            TyKind::Array(inner) => format!("{}[]", inner.render(catalog)),
            TyKind::Object(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(name, ty)| format!("{name}: {}", ty.render(catalog)))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            TyKind::Void => f.write_str("void"),
            TyKind::Error => f.write_str("Error"),
            TyKind::Scalar(oid) => write!(f, "scalar {oid}"),
            TyKind::Row(oid) => write!(f, "row {oid}"),
            TyKind::Array(inner) => write!(f, "{inner}[]"),
            TyKind::Object(fields) => write!(f, "object with {} fields", fields.len()),
        }?;
        if self.nullable {
            f.write_str("?")?;
        }
        Ok(())
    }
}
