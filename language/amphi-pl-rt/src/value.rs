//! A slot's value. The real scalar evaluator will replace the arithmetic, not this shape.
//!
//! Why: the interpreter has to move locals, print them, and hand them to a fake SPI
//! without a catalog type for every temporary.

use crate::error::RtError;
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i128),
    /// Digits the const instruction wrote that are not an integer (`1.5`).
    Decimal(String),
    Text(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
    Error(RtError),
    Portal(u64),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("null"),
            Value::Bool(true) => f.write_str("true"),
            Value::Bool(false) => f.write_str("false"),
            Value::Int(n) => write!(f, "{n}"),
            Value::Decimal(text) | Value::Text(text) => f.write_str(text),
            Value::Array(elems) => {
                let parts: Vec<String> = elems.iter().map(ToString::to_string).collect();
                write!(f, "[{}]", parts.join(", "))
            }
            Value::Object(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect();
                write!(f, "{{{}}}", parts.join(", "))
            }
            Value::Error(err) => write!(f, "error {}", err.message),
            Value::Portal(id) => write!(f, "portal {id}"),
        }
    }
}
