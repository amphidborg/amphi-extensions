//! Walk the blocks. Transaction instructions are executed, not reinterpreted.
//!
//! Why: a `return` inside `transaction` already has `commit_tx` in front of it.
//! Inventing a second policy here would make the golden IR and the run disagree.
//!
//! A failure that the list did not mention (SPI, arithmetic) uses the catch target
//! stored on `enter_try`. Cancel does not: it leaves the list immediately.

use crate::error::RtError;
use crate::host::{Hooks, ScalarOp, SpiCall};
use crate::value::Value;
use amphi_pl_check::{BlockId, ConstValue, Inst, Ir, Scalar, SlotId};
use std::mem;
use std::ops::{Deref, DerefMut};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Session level on entry. `0` means no transaction yet, so the first
    /// `enter_tx` is a real begin. `1` or more means the first `enter_tx` is a savepoint.
    pub initial_level: u32,
    /// How many `check_interrupt` hits are allowed. The next one cancels the call.
    pub max_steps: u64,
    /// Hard stop so a block without `check_interrupt` cannot spin forever.
    pub instruction_budget: u64,
    pub cancel: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            initial_level: 0,
            max_steps: u64::MAX,
            instruction_budget: 100_000,
            cancel: false,
        }
    }
}

struct Fault {
    err: RtError,
    raise: bool,
}

enum Flow {
    Next,
    Goto(BlockId),
    Return(Value),
    NeedCursorRow,
    CursorClosed,
}

enum CursorBoundary {
    NeedRow,
    Closed,
    Returned(Value),
}

struct CursorFrame {
    portal: u64,
    row: Option<Value>,
    eof: bool,
}

enum Region {
    Tx,
    Try {
        held: bool,
        catch: Option<(SlotId, BlockId)>,
        finally: Option<BlockId>,
    },
}

struct Callback {
    level: u32,
    block: BlockId,
}

struct MachineState {
    slots: Vec<Value>,
    level: u32,
    entry_level: u32,
    regions: Vec<Region>,
    callbacks: Vec<Callback>,
    conts: Vec<BlockId>,
    block: BlockId,
    ip: usize,
    steps: u64,
    interrupts: u64,
    max_steps: u64,
    budget: u64,
    cancel: bool,
    cursor_frames: Vec<CursorFrame>,
    next_portal: u64,
}

struct Machine<'ir, 'state, 'host> {
    ir: &'ir Ir,
    state: &'state mut MachineState,
    hooks: Hooks<'host>,
}

impl Deref for Machine<'_, '_, '_> {
    type Target = MachineState;

    fn deref(&self) -> &Self::Target {
        self.state
    }
}

impl DerefMut for Machine<'_, '_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.state
    }
}

pub fn run(ir: &Ir, args: &[Value], hooks: Hooks<'_>, limits: &Limits) -> Result<Value, RtError> {
    let mut slots = vec![Value::Null; ir.slots.len()];
    for (index, arg) in args.iter().enumerate() {
        if let Some(slot) = slots.get_mut(index) {
            *slot = arg.clone();
        }
    }
    let mut state = MachineState {
        slots,
        level: limits.initial_level,
        entry_level: limits.initial_level,
        regions: Vec::new(),
        callbacks: Vec::new(),
        conts: Vec::new(),
        block: ir.entry,
        ip: 0,
        steps: 0,
        interrupts: 0,
        max_steps: limits.max_steps,
        budget: limits.instruction_budget,
        cancel: limits.cancel,
        cursor_frames: Vec::new(),
        next_portal: 0,
    };
    let mut machine = Machine {
        ir,
        state: &mut state,
        hooks,
    };
    machine.drive()
}

impl Machine<'_, '_, '_> {
    fn drive(&mut self) -> Result<Value, RtError> {
        loop {
            self.charge()?;
            let Some(inst) = self.fetch()? else {
                if let Some(next) = self.conts.pop() {
                    self.goto(next);
                    continue;
                }
                return Ok(Value::Null);
            };
            match self.step(inst) {
                Ok(Flow::Next) => {}
                Ok(Flow::Goto(block)) => self.goto(block),
                Ok(Flow::Return(value)) => return Ok(value),
                Ok(Flow::NeedCursorRow | Flow::CursorClosed) => {
                    return Err(RtError::internal("cursor boundary escaped the runtime"));
                }
                Err(fault) if fault.raise => {
                    let block = self.raise(fault.err)?;
                    self.goto(block);
                }
                Err(fault) => return Err(fault.err),
            }
        }
    }

    fn run_nested(&mut self, entry: BlockId) -> Result<Value, RtError> {
        let saved_block = self.block;
        let saved_ip = self.ip;
        let saved_conts = mem::take(&mut self.conts);
        self.goto(entry);
        let result = self.drive();
        self.conts = saved_conts;
        self.block = saved_block;
        self.ip = saved_ip;
        result
    }

    fn charge(&mut self) -> Result<(), RtError> {
        self.steps += 1;
        if self.steps > self.budget {
            return Err(RtError::cancelled());
        }
        self.hooks.cancel.check()?;
        Ok(())
    }

    fn fetch(&mut self) -> Result<Option<Inst>, RtError> {
        let block = self
            .ir
            .blocks
            .get(self.block.0 as usize)
            .ok_or_else(|| RtError::internal("missing block"))?;
        let Some(inst) = block.insts.get(self.ip).cloned() else {
            return Ok(None);
        };
        self.ip += 1;
        Ok(Some(inst))
    }

    fn goto(&mut self, block: BlockId) {
        self.block = block;
        self.ip = 0;
    }

    fn step(&mut self, inst: Inst) -> Result<Flow, Fault> {
        match inst {
            Inst::Const { dst, value } => {
                self.set(dst, const_value(&value))?;
                Ok(Flow::Next)
            }
            Inst::Move { dst, src } => {
                let value = self.slot(src)?;
                self.set(dst, value)?;
                Ok(Flow::Next)
            }
            Inst::Eval { dst, expr } => {
                let value = self.eval_scalar(&expr)?;
                self.set(dst, value)?;
                Ok(Flow::Next)
            }
            Inst::Jump { to } => Ok(Flow::Goto(to)),
            Inst::JumpIf { cond, then, else_ } => {
                let value = self.slot(cond)?;
                let yes = match &value {
                    Value::Null => false,
                    Value::Bool(bit) => *bit,
                    _ => {
                        return Err(host(RtError::user("condition is not bool")));
                    }
                };
                Ok(Flow::Goto(if yes { then } else { else_ }))
            }
            Inst::Return { src } => {
                let value = match src {
                    Some(src) => self.slot(src)?,
                    None => Value::Null,
                };
                Ok(Flow::Return(value))
            }
            Inst::Throw { src } => Err(Fault {
                err: thrown(&self.slot(src)?),
                raise: false,
            }),
            Inst::EnterTx => {
                self.enter_tx()?;
                Ok(Flow::Next)
            }
            Inst::CommitTx => {
                self.commit_tx()?;
                Ok(Flow::Next)
            }
            Inst::RollbackTx => {
                self.rollback_tx()?;
                Ok(Flow::Next)
            }
            Inst::EnterTry {
                read_only,
                catch,
                finally,
            } => {
                self.enter_try(read_only, catch, finally)?;
                Ok(Flow::Next)
            }
            Inst::LeaveTry => {
                self.leave_try()?;
                Ok(Flow::Next)
            }
            Inst::Catch { dst, src, to } => self.do_catch(dst, src, to),
            Inst::Finally { body, then } => {
                self.conts.push(then);
                Ok(Flow::Goto(body))
            }
            Inst::ScheduleAfterCommit { depth, body } => {
                self.schedule(depth, body)?;
                Ok(Flow::Next)
            }
            Inst::Spi {
                op,
                rel,
                sql,
                args,
                dst,
                effect,
            } => {
                let result_type = match &self.ir.slots[dst.0 as usize].ty {
                    amphi_pl_check::SlotTy::Value(ty) => Some(ty.clone()),
                    amphi_pl_check::SlotTy::Portal => None,
                };
                let value = if op == amphi_pl_check::OpKind::Send {
                    let values = self.arg_values(&args)?;
                    self.hooks
                        .spi
                        .resource(rel, "send", &values, self.level)
                        .map_err(host)?
                } else {
                    self.exec_sql(&sql, &args, effect, result_type.as_ref())?
                };
                self.set(dst, value)?;
                Ok(Flow::Next)
            }
            Inst::Query {
                sql,
                params: args,
                dst,
                effect,
            } => {
                let result_type = match &self.ir.slots[dst.0 as usize].ty {
                    amphi_pl_check::SlotTy::Value(ty) => Some(ty.clone()),
                    amphi_pl_check::SlotTy::Portal => None,
                };
                let value = self.exec_sql(&sql, &args, effect, result_type.as_ref())?;
                self.set(dst, value)?;
                Ok(Flow::Next)
            }
            Inst::SqlCommand {
                sql,
                params,
                found,
                row_count,
                effect,
            } => {
                let args = self.arg_values(&params)?;
                let arg_types = self.arg_types(&params)?;
                let affected = self
                    .hooks
                    .spi
                    .exec_command(SpiCall {
                        level: self.level,
                        sql: &sql,
                        args: &args,
                        arg_types: &arg_types,
                        result_type: None,
                        effect,
                    })
                    .map_err(host)?;
                self.set(row_count, Value::Int(i128::from(affected)))?;
                self.set(found, Value::Bool(affected > 0))?;
                Ok(Flow::Next)
            }
            Inst::SqlInto {
                sql,
                params,
                dst,
                found,
                row_count,
                effect,
            } => {
                let args = self.arg_values(&params)?;
                let arg_types = self.arg_types(&params)?;
                let result_type = match &self.ir.slots[dst.0 as usize].ty {
                    amphi_pl_check::SlotTy::Value(ty) => ty.clone(),
                    amphi_pl_check::SlotTy::Portal => {
                        return Err(host(RtError::internal(
                            "SQL INTO target is not a value slot",
                        )));
                    }
                };
                let (value, affected) = self
                    .hooks
                    .spi
                    .select_into(SpiCall {
                        level: self.level,
                        sql: &sql,
                        args: &args,
                        arg_types: &arg_types,
                        result_type: Some(&result_type),
                        effect,
                    })
                    .map_err(host)?;
                self.set(dst, value)?;
                self.set(row_count, Value::Int(i128::from(affected)))?;
                self.set(found, Value::Bool(affected > 0))?;
                Ok(Flow::Next)
            }
            Inst::Print { src } => {
                let value = self.slot(src)?;
                self.hooks.notices.print(&value);
                Ok(Flow::Next)
            }
            Inst::CheckInterrupt => {
                self.interrupts += 1;
                if self.cancel || self.interrupts > self.max_steps {
                    return Err(Fault {
                        err: RtError::cancelled(),
                        raise: false,
                    });
                }
                Ok(Flow::Next)
            }
            Inst::Open {
                portal,
                sql,
                params,
                effect,
                row_ty,
            } => self.visit_portal(portal, &sql, &params, effect, &row_ty),
            Inst::Fetch { portal, dst, else_ } => self.fetch_row(portal, dst, else_),
            Inst::Close { portal } => self.close_portal_or_boundary(portal),
        }
    }

    fn do_catch(&mut self, dst: SlotId, src: SlotId, to: BlockId) -> Result<Flow, Fault> {
        if matches!(self.regions.last(), Some(Region::Try { held: true, .. })) {
            return Err(Fault {
                err: RtError::internal("try still holds a savepoint at catch"),
                raise: false,
            });
        }
        if matches!(self.regions.last(), Some(Region::Try { .. })) {
            self.regions.pop();
        }
        let err = thrown(&self.slot(src)?);
        self.set(dst, Value::Error(err))?;
        Ok(Flow::Goto(to))
    }

    fn enter_tx(&mut self) -> Result<(), Fault> {
        let next = self.level + 1;
        if self.level == 0 {
            self.hooks.tx.begin(next).map_err(host)?;
        } else {
            self.hooks.tx.savepoint(next).map_err(host)?;
        }
        self.level = next;
        self.regions.push(Region::Tx);
        Ok(())
    }

    fn enter_try(
        &mut self,
        read_only: bool,
        catch: Option<(SlotId, BlockId)>,
        finally: Option<BlockId>,
    ) -> Result<(), Fault> {
        let held = !read_only && self.level > 0;
        if held {
            let next = self.level + 1;
            self.hooks.tx.savepoint(next).map_err(host)?;
            self.level = next;
        }
        self.regions.push(Region::Try {
            held,
            catch,
            finally,
        });
        Ok(())
    }

    fn leave_try(&mut self) -> Result<(), Fault> {
        let Some(region) = self.regions.pop() else {
            return Err(Fault {
                err: RtError::internal("leave_try without a try"),
                raise: false,
            });
        };
        match region {
            Region::Try { held: true, .. } => self.release_savepoint(),
            Region::Try { held: false, .. } => Ok(()),
            other => {
                self.regions.push(other);
                Err(Fault {
                    err: RtError::internal("leave_try without a try"),
                    raise: false,
                })
            }
        }
    }

    fn commit_tx(&mut self) -> Result<(), Fault> {
        self.pop_idle_tries();
        match self.regions.pop() {
            Some(Region::Tx) => {}
            Some(other) => {
                self.regions.push(other);
                return Err(Fault {
                    err: RtError::internal("commit without a transaction"),
                    raise: false,
                });
            }
            None => {
                return Err(Fault {
                    err: RtError::internal("commit without a transaction"),
                    raise: false,
                });
            }
        }
        if self.level <= 1 {
            self.hooks.tx.commit(self.level).map_err(host)?;
            self.level = 0;
            self.run_callbacks_at(1)?;
        } else {
            self.release_savepoint()?;
        }
        Ok(())
    }

    fn rollback_tx(&mut self) -> Result<(), Fault> {
        self.pop_idle_tries();
        if self.level == 0 {
            return Ok(());
        }
        match self.regions.pop() {
            Some(Region::Tx) | Some(Region::Try { held: true, .. }) => self.rollback_level(),
            Some(other) => {
                self.regions.push(other);
                Err(Fault {
                    err: RtError::internal("rollback found no level"),
                    raise: false,
                })
            }
            None => Err(Fault {
                err: RtError::internal("rollback found no level"),
                raise: false,
            }),
        }
    }

    fn release_savepoint(&mut self) -> Result<(), Fault> {
        if self.level < 2 {
            return Err(Fault {
                err: RtError::internal("release without a savepoint"),
                raise: false,
            });
        }
        self.hooks.tx.release(self.level).map_err(host)?;
        let level = self.level;
        for callback in &mut self.callbacks {
            if callback.level == level {
                callback.level -= 1;
            }
        }
        self.level -= 1;
        Ok(())
    }

    fn rollback_level(&mut self) -> Result<(), Fault> {
        let level = self.level;
        self.callbacks.retain(|callback| callback.level < level);
        if level <= 1 {
            self.hooks.tx.rollback(level).map_err(host)?;
            self.level = 0;
        } else {
            self.hooks.tx.rollback_to(level).map_err(host)?;
            self.level -= 1;
        }
        Ok(())
    }

    fn pop_idle_tries(&mut self) {
        while matches!(self.regions.last(), Some(Region::Try { held: false, .. })) {
            self.regions.pop();
        }
    }

    fn schedule(&mut self, depth: u32, body: BlockId) -> Result<(), Fault> {
        let absolute = self.entry_level.saturating_add(depth);
        if absolute == 0 {
            self.run_callback(body)
        } else {
            self.callbacks.push(Callback {
                level: absolute,
                block: body,
            });
            Ok(())
        }
    }

    fn run_callbacks_at(&mut self, level: u32) -> Result<(), Fault> {
        let ready: Vec<BlockId> = self
            .callbacks
            .iter()
            .filter(|callback| callback.level == level)
            .map(|callback| callback.block)
            .collect();
        self.callbacks.retain(|callback| callback.level != level);
        for block in ready {
            self.run_callback(block)?;
        }
        Ok(())
    }

    /// The callback does not see the caller's regions. A failure here is a notice,
    /// including a SPI error: it must not jump to the caller's `catch`.
    fn run_callback(&mut self, body: BlockId) -> Result<(), Fault> {
        let saved_regions = mem::take(&mut self.regions);
        let saved_callbacks = mem::take(&mut self.callbacks);
        let saved_level = self.level;
        let saved_entry = self.entry_level;
        self.level = 0;
        self.entry_level = 0;
        let result = self.run_nested(body);
        self.finish_callback();
        self.regions = saved_regions;
        self.callbacks = saved_callbacks;
        self.level = saved_level;
        self.entry_level = saved_entry;
        match result {
            Ok(_) => Ok(()),
            Err(err) if err.catchable => {
                self.hooks.notices.notice(&err.message);
                Ok(())
            }
            Err(err) => Err(Fault { err, raise: false }),
        }
    }

    fn finish_callback(&mut self) {
        while self.level > 0 {
            if self.rollback_level().is_err() {
                self.level = 0;
                break;
            }
        }
        self.regions.clear();
        self.callbacks.clear();
    }

    fn raise(&mut self, mut err: RtError) -> Result<BlockId, RtError> {
        if !err.catchable {
            return Err(err);
        }
        loop {
            let Some(region) = self.regions.pop() else {
                return Err(err);
            };
            match region {
                Region::Try {
                    held,
                    catch,
                    finally,
                } => {
                    if held {
                        self.rollback_level().map_err(|fault| fault.err)?;
                    }
                    if let Some((dst, to)) = catch {
                        self.set(dst, Value::Error(err))
                            .map_err(|fault| fault.err)?;
                        return Ok(to);
                    }
                    if let Some(body) = finally {
                        match self.run_nested(body) {
                            Ok(_) => {}
                            Err(fin) if !fin.catchable => return Err(fin),
                            Err(fin) => err = fin.with_cause(err),
                        }
                    }
                }
                Region::Tx => {
                    self.rollback_level().map_err(|fault| fault.err)?;
                }
            }
        }
    }

    fn exec_sql(
        &mut self,
        sql: &str,
        args: &[SlotId],
        effect: amphi_pl_check::Effect,
        result_type: Option<&amphi_pl_check::Ty>,
    ) -> Result<Value, Fault> {
        let values = self.arg_values(args)?;
        let arg_types = self.arg_types(args)?;
        self.hooks
            .spi
            .exec(SpiCall {
                level: self.level,
                sql,
                args: &values,
                arg_types: &arg_types,
                result_type,
                effect,
            })
            .map_err(host)
    }

    fn visit_portal(
        &mut self,
        portal: SlotId,
        sql: &str,
        args: &[SlotId],
        effect: amphi_pl_check::Effect,
        row_ty: &amphi_pl_check::Ty,
    ) -> Result<Flow, Fault> {
        let values = self.arg_values(args)?;
        let arg_types = self.arg_types(args)?;
        self.next_portal = self.next_portal.checked_add(1).ok_or_else(|| Fault {
            err: RtError::internal("PLAmphi cursor identifier space exhausted"),
            raise: false,
        })?;
        let portal_id = self.next_portal;
        self.set(portal, Value::Portal(portal_id))?;
        self.cursor_frames.push(CursorFrame {
            portal: portal_id,
            row: None,
            eof: false,
        });

        let Machine { ir, state, hooks } = self;
        let Hooks {
            spi,
            tx,
            scalars,
            notices,
            cancel,
        } = hooks;
        let mut completion = None;
        let streamed = spi.visit(
            SpiCall {
                level: state.level,
                sql,
                args: &values,
                arg_types: &arg_types,
                result_type: Some(row_ty),
                effect,
            },
            &mut |callback_spi, row| {
                let Some(frame) = state.cursor_frames.last_mut() else {
                    return Err(RtError::internal("PLAmphi cursor stack is empty"));
                };
                if frame.portal != portal_id {
                    return Err(RtError::internal("PLAmphi cursor stack is inconsistent"));
                }
                frame.row = Some(row);
                let mut machine = Machine {
                    ir,
                    state,
                    hooks: Hooks {
                        spi: callback_spi,
                        tx: &mut **tx,
                        scalars: &mut **scalars,
                        notices: &mut **notices,
                        cancel: &**cancel,
                    },
                };
                match machine.drive_until_cursor_boundary(portal_id)? {
                    CursorBoundary::NeedRow => Ok(true),
                    boundary @ (CursorBoundary::Closed | CursorBoundary::Returned(_)) => {
                        completion = Some(boundary);
                        Ok(false)
                    }
                }
            },
        );
        if let Err(error) = streamed {
            state.cursor_frames.pop();
            if let Some(slot) = state.slots.get_mut(portal.0 as usize) {
                *slot = Value::Null;
            }
            return Err(host(error));
        }

        let boundary = if let Some(boundary) = completion {
            boundary
        } else {
            let Some(frame) = state.cursor_frames.last_mut() else {
                return Err(Fault {
                    err: RtError::internal("PLAmphi cursor stack is empty at EOF"),
                    raise: false,
                });
            };
            frame.eof = true;
            let mut machine = Machine {
                ir,
                state,
                hooks: Hooks {
                    spi: &mut **spi,
                    tx: &mut **tx,
                    scalars: &mut **scalars,
                    notices: &mut **notices,
                    cancel: &**cancel,
                },
            };
            machine
                .drive_until_cursor_boundary(portal_id)
                .map_err(host)?
        };
        state.cursor_frames.pop();
        let Some(slot) = state.slots.get_mut(portal.0 as usize) else {
            return Err(Fault {
                err: RtError::internal("PLAmphi cursor slot is out of range"),
                raise: false,
            });
        };
        *slot = Value::Null;
        match boundary {
            CursorBoundary::NeedRow => Err(Fault {
                err: RtError::internal("cursor requested another row after end of stream"),
                raise: false,
            }),
            CursorBoundary::Closed => Ok(Flow::Next),
            CursorBoundary::Returned(value) => Ok(Flow::Return(value)),
        }
    }

    fn drive_until_cursor_boundary(&mut self, portal: u64) -> Result<CursorBoundary, RtError> {
        loop {
            self.charge()?;
            let Some(inst) = self.fetch()? else {
                if let Some(next) = self.conts.pop() {
                    self.goto(next);
                    continue;
                }
                return Ok(CursorBoundary::Returned(Value::Null));
            };
            match self.step(inst) {
                Ok(Flow::Next) => {}
                Ok(Flow::Goto(block)) => self.goto(block),
                Ok(Flow::Return(value)) => return Ok(CursorBoundary::Returned(value)),
                Ok(Flow::NeedCursorRow) => {
                    self.ip = self.ip.saturating_sub(1);
                    return Ok(CursorBoundary::NeedRow);
                }
                Ok(Flow::CursorClosed) => return Ok(CursorBoundary::Closed),
                Err(fault) if fault.raise => {
                    let block = self.raise(fault.err)?;
                    self.goto(block);
                }
                Err(fault) => return Err(fault.err),
            }
            if self
                .cursor_frames
                .last()
                .is_none_or(|frame| frame.portal != portal)
            {
                return Err(RtError::internal("PLAmphi cursor left its execution scope"));
            }
        }
    }

    fn fetch_row(&mut self, portal: SlotId, dst: SlotId, else_: BlockId) -> Result<Flow, Fault> {
        let Value::Portal(id) = self.slot(portal)? else {
            return Err(Fault {
                err: RtError::internal("fetch of a non-portal"),
                raise: false,
            });
        };
        if let Some(frame) = self
            .cursor_frames
            .last_mut()
            .filter(|frame| frame.portal == id)
        {
            if let Some(row) = frame.row.take() {
                self.set(dst, row)?;
                return Ok(Flow::Next);
            }
            return if frame.eof {
                Ok(Flow::Goto(else_))
            } else {
                Ok(Flow::NeedCursorRow)
            };
        }
        match self.hooks.spi.fetch(id, self.level).map_err(host)? {
            Some(row) => {
                self.set(dst, row)?;
                Ok(Flow::Next)
            }
            None => Ok(Flow::Goto(else_)),
        }
    }

    fn close_portal_or_boundary(&mut self, portal: SlotId) -> Result<Flow, Fault> {
        let Value::Portal(id) = self.slot(portal)? else {
            return Err(Fault {
                err: RtError::internal("close of a non-portal"),
                raise: false,
            });
        };
        if self
            .cursor_frames
            .last()
            .is_some_and(|frame| frame.portal == id)
        {
            self.set(portal, Value::Null)?;
            return Ok(Flow::CursorClosed);
        }
        self.hooks.spi.close(id, self.level).map_err(host)?;
        self.set(portal, Value::Null)?;
        Ok(Flow::Next)
    }

    fn arg_values(&self, args: &[SlotId]) -> Result<Vec<Value>, Fault> {
        let mut values = Vec::new();
        for arg in args {
            values.push(self.slot(*arg)?);
        }
        Ok(values)
    }

    fn arg_types(&self, args: &[SlotId]) -> Result<Vec<amphi_pl_check::Ty>, Fault> {
        args.iter()
            .map(
                |id| match self.ir.slots.get(id.0 as usize).map(|slot| &slot.ty) {
                    Some(amphi_pl_check::SlotTy::Value(ty)) => Ok(ty.clone()),
                    _ => Err(Fault {
                        err: RtError::internal("SQL parameter has no value type"),
                        raise: false,
                    }),
                },
            )
            .collect()
    }

    fn eval_scalar(&mut self, expr: &Scalar) -> Result<Value, Fault> {
        match expr {
            Scalar::InTransaction => Ok(Value::Bool(self.level > 0)),
            Scalar::TransactionLevel => Ok(Value::Int(i128::from(self.level))),
            other => {
                let op = self.scalar_op(other)?;
                let types = self.scalar_arg_types(other)?;
                self.hooks.scalars.eval(op, &types).map_err(host)
            }
        }
    }

    fn scalar_arg_types(&self, expr: &Scalar) -> Result<Vec<amphi_pl_check::Ty>, Fault> {
        let ids: Vec<SlotId> = match expr {
            Scalar::Neg(a)
            | Scalar::Not(a)
            | Scalar::IsNull(a)
            | Scalar::IsNotNull(a)
            | Scalar::Len(a) => vec![*a],
            Scalar::Add(a, b)
            | Scalar::Sub(a, b)
            | Scalar::Mul(a, b)
            | Scalar::Div(a, b)
            | Scalar::Rem(a, b)
            | Scalar::Eq(a, b)
            | Scalar::Ne(a, b)
            | Scalar::Lt(a, b)
            | Scalar::Gt(a, b)
            | Scalar::Le(a, b)
            | Scalar::Ge(a, b)
            | Scalar::And(a, b)
            | Scalar::Or(a, b)
            | Scalar::Nullish(a, b)
            | Scalar::Index(a, b) => vec![*a, *b],
            Scalar::Cast { arg, .. } => vec![*arg],
            Scalar::Object(fields) => fields.iter().map(|(_, id)| *id).collect(),
            Scalar::Array(elems) => elems.clone(),
            Scalar::Field { object, .. } => vec![*object],
            Scalar::SetField { object, value, .. } => vec![*object, *value],
            Scalar::InTransaction | Scalar::TransactionLevel => Vec::new(),
        };
        ids.into_iter()
            .map(
                |id| match self.ir.slots.get(id.0 as usize).map(|slot| &slot.ty) {
                    Some(amphi_pl_check::SlotTy::Value(ty)) => Ok(ty.clone()),
                    _ => Err(Fault {
                        err: RtError::internal("scalar operand has no value type"),
                        raise: false,
                    }),
                },
            )
            .collect()
    }

    fn scalar_op(&self, expr: &Scalar) -> Result<ScalarOp, Fault> {
        let val = |id: &SlotId| self.slot(*id);
        Ok(match expr {
            Scalar::Neg(arg) => ScalarOp::Neg(val(arg)?),
            Scalar::Not(arg) => ScalarOp::Not(val(arg)?),
            Scalar::Add(left, right) => ScalarOp::Add(val(left)?, val(right)?),
            Scalar::Sub(left, right) => ScalarOp::Sub(val(left)?, val(right)?),
            Scalar::Mul(left, right) => ScalarOp::Mul(val(left)?, val(right)?),
            Scalar::Div(left, right) => ScalarOp::Div(val(left)?, val(right)?),
            Scalar::Rem(left, right) => ScalarOp::Rem(val(left)?, val(right)?),
            Scalar::Eq(left, right) => ScalarOp::Eq(val(left)?, val(right)?),
            Scalar::Ne(left, right) => ScalarOp::Ne(val(left)?, val(right)?),
            Scalar::Lt(left, right) => ScalarOp::Lt(val(left)?, val(right)?),
            Scalar::Gt(left, right) => ScalarOp::Gt(val(left)?, val(right)?),
            Scalar::Le(left, right) => ScalarOp::Le(val(left)?, val(right)?),
            Scalar::Ge(left, right) => ScalarOp::Ge(val(left)?, val(right)?),
            Scalar::IsNull(arg) => ScalarOp::IsNull(val(arg)?),
            Scalar::IsNotNull(arg) => ScalarOp::IsNotNull(val(arg)?),
            Scalar::And(left, right) => ScalarOp::And(val(left)?, val(right)?),
            Scalar::Or(left, right) => ScalarOp::Or(val(left)?, val(right)?),
            Scalar::Nullish(left, right) => ScalarOp::Nullish(val(left)?, val(right)?),
            Scalar::Cast { ty, arg } => ScalarOp::Cast {
                ty: ty.clone(),
                arg: val(arg)?,
            },
            Scalar::Index(array, index) => ScalarOp::Index(val(array)?, val(index)?),
            Scalar::Len(array) => ScalarOp::Len(val(array)?),
            Scalar::Object(fields) => {
                let mut out = Vec::new();
                for (name, id) in fields {
                    out.push((name.clone(), val(id)?));
                }
                ScalarOp::Object(out)
            }
            Scalar::Array(elems) => {
                let mut out = Vec::new();
                for id in elems {
                    out.push(val(id)?);
                }
                ScalarOp::Array(out)
            }
            Scalar::Field { object, name } => ScalarOp::Field {
                object: val(object)?,
                name: name.clone(),
            },
            Scalar::SetField {
                object,
                name,
                value,
            } => ScalarOp::SetField {
                object: val(object)?,
                name: name.clone(),
                value: val(value)?,
            },
            Scalar::InTransaction | Scalar::TransactionLevel => {
                return Err(Fault {
                    err: RtError::internal("level is not a scalar op"),
                    raise: false,
                });
            }
        })
    }

    fn slot(&self, id: SlotId) -> Result<Value, Fault> {
        self.slots.get(id.0 as usize).cloned().ok_or_else(|| Fault {
            err: RtError::internal("missing slot"),
            raise: false,
        })
    }

    fn set(&mut self, id: SlotId, value: Value) -> Result<(), Fault> {
        let slot = self.slots.get_mut(id.0 as usize).ok_or_else(|| Fault {
            err: RtError::internal("missing slot"),
            raise: false,
        })?;
        *slot = value;
        Ok(())
    }
}

fn host(err: RtError) -> Fault {
    Fault {
        raise: err.catchable,
        err,
    }
}

fn thrown(value: &Value) -> RtError {
    match value {
        Value::Error(err) => err.clone(),
        Value::Text(text) => RtError::user(text.clone()),
        other => RtError::user(other.to_string()),
    }
}

fn const_value(value: &ConstValue) -> Value {
    match value {
        ConstValue::Null => Value::Null,
        ConstValue::Bool(bit) => Value::Bool(*bit),
        ConstValue::Number(text) => {
            if let Ok(number) = text.parse::<i128>() {
                Value::Int(number)
            } else {
                Value::Decimal(text.clone())
            }
        }
        ConstValue::String(text) => Value::Text(text.clone()),
    }
}
