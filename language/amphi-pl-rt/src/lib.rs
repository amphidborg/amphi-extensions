//! `amphi-pl-rt`: run a PL/Amphi instruction list (`docs/spec/plamphi-plano.md`, L3).
//!
//! # Why
//! The lowerer already wrote `commit_tx`, `rollback_tx`, and `schedule_after_commit`.
//! This crate obeys that list. It does not decide again whether a `return` commits.
//!
//! # Where it fits
//! After [`amphi_pl_check::lower`]. The real session lends [`Spi`], [`TxCtl`],
//! [`ScalarEval`], and [`Notices`]. Tests lend fakes that record the level of each call.
//! Nothing here opens a socket, a file, or a real transaction.
//!
//! # Impact
//! [`run`] returns the body's value, or a catchable error when a `throw` leaves the
//! function. A cancelled call does not run `finally`. Callbacks tied to a savepoint
//! that rolls back are dropped; the ones tied to a commit run, and a failure inside
//! one of them becomes a notice.

mod error;
mod exec;
mod host;
mod value;

pub use error::RtError;
pub use exec::{Limits, run};
pub use host::{Cancellation, Hooks, Notices, ScalarEval, ScalarOp, Spi, SpiCall, TxCtl};
pub use value::Value;
