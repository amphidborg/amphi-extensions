//! `amphi-pl-syntax`: PL/Amphi text to an AST (`docs/spec/plamphi-plano.md`, L0).
//!
//! # Why
//! The language compiles once and interprets the result. This crate is only the first step,
//! text to a tree, and it must be testable with no catalog: `int` stays a name, `db.orders`
//! stays a member expression, and a later crate (`amphi-pl-check`) is what resolves them.
//!
//! # Where it fits
//! A leaf under the `amphi-pl-*` prefix. `amphi-pl-check` is what resolves the names in this
//! tree; the runtime is a later crate. Nothing here knows OIDs, effects, or storage. The body
//! of a `DO` or a function is what [`parse`] accepts; `CREATE FUNCTION` itself is SQL and stays
//! in `amphi-sql`.
//!
//! # Impact
//! * [`ast`] is the contract the checker will consume. Identifiers keep the case they were
//!   written with (the language is case-sensitive; keywords are exact, so `Let` is a name
//!   and `let` is not).
//! * `${}` inside a tagged template is a hole in the token stream. The checker turns each
//!   hole into a bound parameter. This crate only records the split.

pub mod ast;
pub mod error;
pub mod keywords;
pub mod lexer;
pub mod parser;
pub mod print;

pub use ast::*;
pub use error::{Error, ErrorKind};
pub use parser::{ParseOptions, Parsed, parse, parse_with};
pub use print::to_pl;
