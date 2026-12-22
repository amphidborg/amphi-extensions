//! The hole a `sql` template leaves for the real binder (`docs/spec/plamphi-plano.md`, section 8).
//!
//! Why: this crate must not depend on `amphi-sql` or `amphi-binder`. Those crates are still
//! moving, and the checker only needs the type, the effect, and the dependencies of a query
//! whose holes are already `$n`. The effect is what tells the lowerer whether a `try` can skip
//! its savepoint. Tests pass a fake. The real binder implements the same trait later.

use crate::caps::Effect;
use crate::ty::{Dependency, Ty};

/// A template after holes became parameters. `sql` is the text the binder parses.
#[derive(Clone, Copy, Debug)]
pub struct SqlRequest<'a> {
    pub sql: &'a str,
    pub params: &'a [Ty],
}

/// What the binder says the query returns, and which catalog objects it uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlBound {
    pub ty: Ty,
    pub deps: Vec<Dependency>,
    /// `Read` lets a surrounding `try` stay `read_only`. `Transactional` does not.
    pub effect: Effect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlCommandBound {
    pub sql: String,
    pub params: Vec<String>,
    pub result_columns: Vec<(String, Ty)>,
    pub deps: Vec<Dependency>,
    pub effect: Effect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlParameter {
    pub name: String,
    pub ty: Ty,
}

pub trait SqlBind {
    /// `Err` is a binder message. The checker attaches it to the template's span.
    fn bind(&mut self, req: SqlRequest<'_>) -> Result<SqlBound, String>;

    /// Binds transactional DML whose result columns are discarded.
    fn bind_command(
        &mut self,
        _sql: &str,
        _params: &[SqlParameter],
        result_expected: bool,
    ) -> Result<SqlCommandBound, String> {
        let _ = result_expected;
        Err("direct SQL statements are not bound".to_owned())
    }
}

/// A binder that refuses every template. Bodies that never write `sql` still need one.
#[derive(Clone, Copy, Debug, Default)]
pub struct DenySql;

impl SqlBind for DenySql {
    fn bind(&mut self, _req: SqlRequest<'_>) -> Result<SqlBound, String> {
        Err("sql is not bound".to_owned())
    }
}
