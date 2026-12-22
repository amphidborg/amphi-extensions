//! What the session lends the interpreter.
//!
//! Why: arithmetic, SQL, and commit are three different owners. The interpreter asks
//! each one and records nothing of its own about the heap. A test supplies a fake
//! that remembers the level; the real adapter arrives with the executor.

use crate::error::RtError;
use crate::value::Value;
use amphi_pl_check::{Effect, Ty};
use std::fmt;

pub struct Hooks<'a> {
    pub spi: &'a mut dyn Spi,
    pub tx: &'a mut dyn TxCtl,
    pub scalars: &'a mut dyn ScalarEval,
    pub notices: &'a mut dyn Notices,
    pub cancel: &'a dyn Cancellation,
}

impl fmt::Debug for Hooks<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Hooks { .. }")
    }
}

pub struct SpiCall<'a> {
    pub level: u32,
    pub sql: &'a str,
    pub args: &'a [Value],
    pub arg_types: &'a [Ty],
    pub result_type: Option<&'a Ty>,
    pub effect: Effect,
}

impl fmt::Debug for SpiCall<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpiCall")
            .field("level", &self.level)
            .field("sql", &self.sql)
            .field("args", &self.args)
            .field("arg_types", &self.arg_types)
            .field("result_type", &self.result_type)
            .field("effect", &self.effect)
            .finish()
    }
}

pub trait Spi {
    fn exec(&mut self, call: SpiCall<'_>) -> Result<Value, RtError>;
    /// Runs a strict scalar INTO: no row yields NULL/0, one row yields value/1,
    /// and multiple rows raise cardinality violation before the language assigns either slot.
    fn select_into(&mut self, _call: SpiCall<'_>) -> Result<(Value, u64), RtError> {
        Err(RtError::sql(
            "0A000",
            "SQL SELECT INTO is unavailable in this runtime adapter",
            false,
        ))
    }
    fn exec_command(&mut self, call: SpiCall<'_>) -> Result<u64, RtError> {
        self.exec(call).map(|_| 0)
    }
    fn resource(
        &mut self,
        _relation: amphi_pl_check::Oid,
        _operation: &str,
        _args: &[Value],
        _level: u32,
    ) -> Result<Value, RtError> {
        Err(RtError::sql(
            "0A000",
            "resource operations are unavailable",
            false,
        ))
    }
    fn open(&mut self, call: SpiCall<'_>) -> Result<u64, RtError>;
    fn fetch(&mut self, portal: u64, level: u32) -> Result<Option<Value>, RtError>;
    fn close(&mut self, portal: u64, level: u32) -> Result<(), RtError>;

    /// Visits rows while the host query remains active. The callback receives a reborrowed SPI
    /// handle so the language body can issue nested SQL before asking for the next row.
    fn visit(
        &mut self,
        call: SpiCall<'_>,
        visitor: &mut dyn FnMut(&mut dyn Spi, Value) -> Result<bool, RtError>,
    ) -> Result<(), RtError>;
}

/// Level numbers are the level *after* a begin or savepoint, and the level being
/// undone or released. Level 1 is the real transaction. Level 2 and above are savepoints.
pub trait TxCtl {
    fn begin(&mut self, level: u32) -> Result<(), RtError>;
    fn commit(&mut self, level: u32) -> Result<(), RtError>;
    fn rollback(&mut self, level: u32) -> Result<(), RtError>;
    fn savepoint(&mut self, level: u32) -> Result<(), RtError>;
    fn release(&mut self, level: u32) -> Result<(), RtError>;
    fn rollback_to(&mut self, level: u32) -> Result<(), RtError>;
}

pub trait Notices {
    fn print(&mut self, value: &Value);
    /// A failed `afterCommit`. The call itself does not fail.
    fn notice(&mut self, message: &str);
}

/// Checks the session's shared cancellation flag while the interpreter runs.
pub trait Cancellation {
    fn check(&self) -> Result<(), RtError>;
}

/// One scalar operation with its inputs already read out of slots.
/// `in_transaction` and `transaction_level` stay in the interpreter: they read the level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScalarOp {
    Neg(Value),
    Not(Value),
    Add(Value, Value),
    Sub(Value, Value),
    Mul(Value, Value),
    Div(Value, Value),
    Rem(Value, Value),
    Eq(Value, Value),
    Ne(Value, Value),
    Lt(Value, Value),
    Gt(Value, Value),
    Le(Value, Value),
    Ge(Value, Value),
    IsNull(Value),
    IsNotNull(Value),
    And(Value, Value),
    Or(Value, Value),
    Nullish(Value, Value),
    Cast {
        ty: Ty,
        arg: Value,
    },
    Index(Value, Value),
    Len(Value),
    Object(Vec<(String, Value)>),
    Array(Vec<Value>),
    Field {
        object: Value,
        name: String,
    },
    SetField {
        object: Value,
        name: String,
        value: Value,
    },
}

pub trait ScalarEval {
    fn eval(&mut self, op: ScalarOp, arg_types: &[Ty]) -> Result<Value, RtError>;
}
