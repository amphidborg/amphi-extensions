//! Public PLAmphi compiler and interpreter adapter.
//!
//! This crate deliberately depends only on the public language contracts.  The engine supplies
//! the catalog snapshot and host callbacks through `amphi-pl-api`; no Amphi core crate crosses
//! this boundary.

use std::sync::Arc;

use amphi_pl_api::{
    Catalog, Effect, LanguageCompileError, LanguageFunctionHost, LanguageFunctionSource,
    LanguageInlineHost, LanguageInlineProgram, LanguageInlineSource, LanguageProcedureProgram,
    LanguageProcedureSource, LanguageQueryCursor, LanguageRuntimeError, LanguageScalarProgram,
    LanguageSqlBinder, LanguageSqlCommandRequest,
    LanguageSqlRequest, LanguageTableFunctionHost, LanguageTableFunctionProgram,
    LanguageTableFunctionSource, LanguageTableRowSource,
    LanguageTriggerEvent, LanguageTriggerHost, LanguageTriggerOutcome, LanguageTriggerProgram,
    LanguageTriggerSource, LanguageValue, Oid, ProceduralLanguage,
};
use amphi_pl_check::{
    Effect as CheckEffect, Env, Inst, SqlBind, SqlCommandBound, SqlParameter, SqlRequest,
    SqlBound, Ty, TyKind, lower,
};
use amphi_pl_rt::{
    Cancellation, Hooks, Notices, RtError, ScalarEval, ScalarOp, Spi, SpiCall, TxCtl, Value,
};

fn compile_error(sqlstate: &str, message: impl Into<String>) -> LanguageCompileError {
    LanguageCompileError { sqlstate: sqlstate.into(), message: message.into() }
}

fn runtime_error(error: LanguageRuntimeError) -> RtError {
    RtError::sql("XX000", format!("{}: {}", error.sqlstate, error.message), true)
}

fn public_value(value: Value) -> LanguageValue { value }
fn runtime_value(value: LanguageValue) -> Value { value }

struct CheckerSqlBinder<'a> { host: &'a mut dyn LanguageSqlBinder }

impl SqlBind for CheckerSqlBinder<'_> {
    fn bind(&mut self, request: SqlRequest<'_>) -> Result<SqlBound, String> {
        let parameter_types = request.params.iter().map(|parameter| match parameter.kind {
            TyKind::Scalar(oid) => Ok(oid),
            _ => Err("SQL template parameters must be scalar values".to_owned()),
        }).collect::<Result<Vec<_>, _>>()?;
        let binding = self.host.bind_sql(LanguageSqlRequest {
            sql: request.sql,
            parameter_types: &parameter_types,
        }).map_err(|error| error.message)?;
        Ok(SqlBound {
            ty: if let Some(row) = binding.result_row_type {
                Ty::row(row)
            } else if binding.result_columns.len() == 1 {
                Ty::scalar(binding.result_type)
            } else {
                Ty::object(binding.result_columns.into_iter().map(|(name, oid)| (name, Ty::scalar(oid))).collect())
            },
            deps: binding.dependencies.into_iter().map(|dependency| amphi_pl_check::Dependency {
                oid: dependency.oid,
                attno: dependency.attribute,
            }).collect(),
            effect: binding.effect,
        })
    }

    fn bind_command(&mut self, sql: &str, params: &[SqlParameter], result_expected: bool) -> Result<SqlCommandBound, String> {
        let named_parameters = params.iter().map(|parameter| match parameter.ty.kind {
            TyKind::Scalar(type_oid) => Ok(amphi_pl_api::LanguageSqlParameter { name: parameter.name.clone(), type_oid }),
            _ => Err("direct SQL parameters must be scalar values".to_owned()),
        }).collect::<Result<Vec<_>, _>>()?;
        let binding = self.host.bind_sql_command(LanguageSqlCommandRequest {
            sql,
            parameter_types: &[],
            named_parameters: &named_parameters,
            result_expected,
        }).map_err(|error| error.message)?;
        Ok(SqlCommandBound {
            sql: binding.sql,
            params: binding.parameter_names,
            result_columns: binding.result_columns.into_iter().map(|(name, oid)| (name, Ty::scalar(oid))).collect(),
            deps: binding.dependencies.into_iter().map(|dependency| amphi_pl_check::Dependency {
                oid: dependency.oid,
                attno: dependency.attribute,
            }).collect(),
            effect: binding.effect,
        })
    }
}

fn lower_body(
    catalog: &dyn Catalog,
    body: &str,
    search_path: &[String],
    params: Vec<(String, Ty)>,
    result: Option<Ty>,
    binder: &mut dyn LanguageSqlBinder,
) -> Result<amphi_pl_check::Ir, LanguageCompileError> {
    let search_path = search_path.iter().filter_map(|name| catalog.schema_by_name(name).map(|schema| schema.oid)).collect::<Vec<_>>();
    let mut sql = CheckerSqlBinder { host: binder };
    let mut env = Env { catalog, search_path: &search_path, sql: &mut sql, params, result };
    lower_body_inner(body, &mut env)
}

fn lower_body_inner(body: &str, env: &mut Env<'_>) -> Result<amphi_pl_check::Ir, LanguageCompileError> {
    let ir = lower(body, env).map_err(|error| compile_error("42601", error.message))?;
    Ok(ir)
}

fn has_instruction(ir: &amphi_pl_check::Ir, predicate: impl Fn(&Inst) -> bool) -> bool {
    ir.blocks.iter().flat_map(|block| &block.insts).any(predicate)
}

fn reject_unsupported(ir: &amphi_pl_check::Ir, message: &str, trigger: bool) -> Result<(), LanguageCompileError> {
    let unsupported = |inst: &Inst| matches!(inst,
        Inst::ScheduleAfterCommit { .. } | Inst::Print { .. } | Inst::EnterTx
        | Inst::Open { .. } | Inst::Fetch { .. } | Inst::Close { .. }
    ) || (trigger && matches!(inst, Inst::CommitTx { .. } | Inst::RollbackTx { .. }));
    if has_instruction(ir, unsupported) { Err(compile_error("0A000", message)) } else { Ok(()) }
}

struct BasicScalars;

impl ScalarEval for BasicScalars {
    fn eval(&mut self, op: ScalarOp, _arg_types: &[Ty]) -> Result<Value, RtError> {
        use ScalarOp::*;
        match op {
            Neg(Value::Int(value)) => Ok(Value::Int(-value)),
            Neg(Value::Decimal(value)) => Ok(Value::Decimal(format!("-{value}"))),
            Not(Value::Null) => Ok(Value::Null),
            Not(Value::Bool(value)) => Ok(Value::Bool(!value)),
            Add(Value::Text(mut left), Value::Text(right)) => { left.push_str(&right); Ok(Value::Text(left)) }
            Add(Value::Int(left), Value::Int(right)) => Ok(Value::Int(left + right)),
            Sub(Value::Int(left), Value::Int(right)) => Ok(Value::Int(left - right)),
            Mul(Value::Int(left), Value::Int(right)) => Ok(Value::Int(left * right)),
            Div(Value::Int(left), Value::Int(right)) if right != 0 => Ok(Value::Int(left / right)),
            Rem(Value::Int(left), Value::Int(right)) if right != 0 => Ok(Value::Int(left % right)),
            Eq(left, right) => Ok(Value::Bool(left == right)),
            Ne(left, right) => Ok(Value::Bool(left != right)),
            IsNull(value) => Ok(Value::Bool(value.is_null())),
            IsNotNull(value) => Ok(Value::Bool(!value.is_null())),
            And(Value::Bool(left), Value::Bool(right)) => Ok(Value::Bool(left && right)),
            Or(Value::Bool(left), Value::Bool(right)) => Ok(Value::Bool(left || right)),
            Nullish(value, fallback) => Ok(if value.is_null() { fallback } else { value }),
            Object(fields) => Ok(Value::Object(fields)),
            Array(values) => Ok(Value::Array(values)),
            Len(Value::Text(value)) => Ok(Value::Int(value.chars().count() as i128)),
            Index(Value::Array(values), Value::Int(index)) => values.get(index as usize).cloned().ok_or_else(|| RtError::sql("2202E", "array index is out of range", true)),
            Field { object: Value::Object(fields), name } => fields.into_iter().find(|(field, _)| *field == name).map(|(_, value)| value).ok_or_else(|| RtError::sql("42703", "record has no such field", true)),
            SetField { object: Value::Object(mut fields), name, value } => { if let Some((_, slot)) = fields.iter_mut().find(|(field, _)| *field == name) { *slot = value; Ok(Value::Object(fields)) } else { Err(RtError::sql("42703", "record has no such field", true)) } }
            _ => Err(RtError::sql("0A000", "scalar operation is unavailable in the public PLAmphi runtime", true)),
        }
    }
}

struct RejectTx;
impl TxCtl for RejectTx {
    fn begin(&mut self, _level: u32) -> Result<(), RtError> { Err(RtError::sql("0A000", "transaction control is unavailable in this PLAmphi program", false)) }
    fn commit(&mut self, _level: u32) -> Result<(), RtError> { self.begin(0) }
    fn rollback(&mut self, _level: u32) -> Result<(), RtError> { self.begin(0) }
    fn savepoint(&mut self, _level: u32) -> Result<(), RtError> { self.begin(0) }
    fn release(&mut self, _level: u32) -> Result<(), RtError> { self.begin(0) }
    fn rollback_to(&mut self, _level: u32) -> Result<(), RtError> { self.begin(0) }
}

struct NoCancel;
impl Cancellation for NoCancel { fn check(&self) -> Result<(), RtError> { Ok(()) } }

struct NoNotices;
impl Notices for NoNotices {
    fn print(&mut self, _value: &Value) {}
    fn notice(&mut self, _message: &str) {}
}

struct FunctionSpi<'a> { host: &'a dyn LanguageFunctionHost }
impl Spi for FunctionSpi<'_> {
    fn exec(&mut self, call: SpiCall<'_>) -> Result<Value, RtError> {
        if call.effect == CheckEffect::Transactional {
            return self.exec_command(call).map(|count| Value::Int(count as i128));
        }
        self.select_into(call).map(|(value, _)| value)
    }
    fn select_into(&mut self, call: SpiCall<'_>) -> Result<(Value, u64), RtError> {
        let args = call.args.iter().cloned().map(public_value).collect::<Vec<_>>();
        let types = call.arg_types.iter().map(|ty| match ty.kind { TyKind::Scalar(oid) => Ok(oid), _ => Err(RtError::sql("0A000", "SQL parameter is not scalar", false)) }).collect::<Result<Vec<_>, _>>()?;
        let result_type = call.result_type.and_then(|ty| match ty.kind { TyKind::Scalar(oid) => Some(oid), _ => None }).unwrap_or(Oid(0));
        self.host.execute_query(call.sql, &args, &types, result_type).map(|value| (runtime_value(value), 1)).map_err(runtime_error)
    }
    fn exec_command(&mut self, call: SpiCall<'_>) -> Result<u64, RtError> {
        let args = call.args.iter().cloned().map(public_value).collect::<Vec<_>>();
        let types = call.arg_types.iter().map(|ty| match ty.kind { TyKind::Scalar(oid) => Ok(oid), _ => Err(RtError::sql("0A000", "SQL parameter is not scalar", false)) }).collect::<Result<Vec<_>, _>>()?;
        self.host.execute_command(call.sql, &args, &types).map_err(runtime_error)
    }
    fn open(&mut self, _call: SpiCall<'_>) -> Result<u64, RtError> { Err(RtError::sql("0A000", "cursors are unavailable", false)) }
    fn fetch(&mut self, _portal: u64, _level: u32) -> Result<Option<Value>, RtError> { Err(RtError::sql("0A000", "cursors are unavailable", false)) }
    fn close(&mut self, _portal: u64, _level: u32) -> Result<(), RtError> { Err(RtError::sql("0A000", "cursors are unavailable", false)) }
    fn visit(&mut self, call: SpiCall<'_>, visitor: &mut dyn FnMut(&mut dyn Spi, Value) -> Result<bool, RtError>) -> Result<(), RtError> { let (value, _) = self.select_into(call)?; visitor(self, value).map(|_| ()) }
}

struct InlineSpi<'a> { host: &'a mut dyn LanguageInlineHost }
impl Spi for InlineSpi<'_> {
    fn exec(&mut self, call: SpiCall<'_>) -> Result<Value, RtError> {
        if call.effect == CheckEffect::Transactional { return self.exec_command(call).map(|count| Value::Int(count as i128)); }
        self.select_into(call).map(|(value, _)| value)
    }
    fn select_into(&mut self, call: SpiCall<'_>) -> Result<(Value, u64), RtError> {
        let args = call.args.iter().cloned().map(public_value).collect::<Vec<_>>();
        let types = call.arg_types.iter().map(|ty| match ty.kind { TyKind::Scalar(oid) => Ok(oid), _ => Err(RtError::sql("0A000", "SQL parameter is not scalar", false)) }).collect::<Result<Vec<_>, _>>()?;
        let value = self.host.execute_sql(call.sql, &args, &types, call.result_type.is_some(), call.effect).map_err(runtime_error)?;
        Ok((value.into_iter().next().unwrap_or(LanguageValue::Null), 1))
    }
    fn exec_command(&mut self, call: SpiCall<'_>) -> Result<u64, RtError> {
        let args = call.args.iter().cloned().map(public_value).collect::<Vec<_>>();
        let types = call.arg_types.iter().map(|ty| match ty.kind { TyKind::Scalar(oid) => Ok(oid), _ => Err(RtError::sql("0A000", "SQL parameter is not scalar", false)) }).collect::<Result<Vec<_>, _>>()?;
        self.host.execute_sql_command(call.sql, &args, &types, call.effect).map_err(runtime_error)
    }
    fn open(&mut self, _call: SpiCall<'_>) -> Result<u64, RtError> { Err(RtError::sql("0A000", "cursors are unavailable", false)) }
    fn fetch(&mut self, _portal: u64, _level: u32) -> Result<Option<Value>, RtError> { Err(RtError::sql("0A000", "cursors are unavailable", false)) }
    fn close(&mut self, _portal: u64, _level: u32) -> Result<(), RtError> { Err(RtError::sql("0A000", "cursors are unavailable", false)) }
    fn visit(&mut self, call: SpiCall<'_>, visitor: &mut dyn FnMut(&mut dyn Spi, Value) -> Result<bool, RtError>) -> Result<(), RtError> { let (value, _) = self.select_into(call)?; visitor(self, value).map(|_| ()) }
}

fn run_ir(
    ir: &amphi_pl_check::Ir,
    args: &[Value],
    spi: &mut dyn Spi,
) -> Result<Value, RtError> {
    let mut tx = RejectTx;
    let mut scalars = BasicScalars;
    let mut notices = NoNotices;
    let cancel = NoCancel;
    amphi_pl_rt::run(
        ir,
        args,
        Hooks { spi, tx: &mut tx, scalars: &mut scalars, notices: &mut notices, cancel: &cancel },
        &amphi_pl_rt::Limits { initial_level: 1, max_steps: 100_000, instruction_budget: 1_000_000, cancel: false },
    )
}

struct ScalarProgram { ir: Arc<amphi_pl_check::Ir>, arg_count: usize }
impl LanguageScalarProgram for ScalarProgram {
    fn execute(&self, args: &[LanguageValue], host: &dyn LanguageFunctionHost) -> Result<LanguageValue, LanguageRuntimeError> {
        if args.len() != self.arg_count { return Err(LanguageRuntimeError { sqlstate: "XX000".into(), message: "PLAmphi scalar argument count mismatch".into() }); }
        let mut spi = FunctionSpi { host };
        run_ir(&self.ir, args, &mut spi).map_err(|error| LanguageRuntimeError { sqlstate: error.sqlstate.to_string(), message: error.message })
    }
}

struct ProcedureProgram { ir: Arc<amphi_pl_check::Ir>, arg_count: usize }
impl LanguageProcedureProgram for ProcedureProgram {
    fn execute(&self, args: &[LanguageValue], host: &mut dyn LanguageInlineHost) -> Result<(), LanguageRuntimeError> {
        if args.len() != self.arg_count { return Err(LanguageRuntimeError { sqlstate: "XX000".into(), message: "PLAmphi procedure argument count mismatch".into() }); }
        let mut spi = InlineSpi { host };
        run_ir(&self.ir, args, &mut spi).map(|_| ()).map_err(|error| LanguageRuntimeError { sqlstate: error.sqlstate.to_string(), message: error.message })
    }
}

struct InlineProgram { ir: Arc<amphi_pl_check::Ir> }
impl LanguageInlineProgram for InlineProgram {
    fn execute(&self, host: &mut dyn LanguageInlineHost) -> Result<(), LanguageRuntimeError> {
        let mut spi = InlineSpi { host };
        run_ir(&self.ir, &[], &mut spi).map(|_| ()).map_err(|error| LanguageRuntimeError { sqlstate: error.sqlstate.to_string(), message: error.message })
    }
}

struct TableProgram { sql: String, arg_types: Vec<Oid>, dependencies: Vec<amphi_pl_api::LanguageSqlDependency> }
struct TableRows<'a> { cursor: Box<dyn LanguageQueryCursor + 'a> }
impl LanguageTableRowSource for TableRows<'_> {
    fn next_row(&mut self) -> Result<Option<Vec<LanguageValue>>, LanguageRuntimeError> { self.cursor.next_row() }
}
impl LanguageTableFunctionProgram for TableProgram {
    fn dependencies(&self) -> &[amphi_pl_api::LanguageSqlDependency] { &self.dependencies }
    fn open<'a>(&'a self, args: &[LanguageValue], host: &'a dyn LanguageTableFunctionHost) -> Result<Box<dyn LanguageTableRowSource + 'a>, LanguageRuntimeError> {
        if args.len() != self.arg_types.len() { return Err(LanguageRuntimeError { sqlstate: "XX000".into(), message: "PLAmphi table-function argument count mismatch".into() }); }
        let cursor = host.open_query(&self.sql, args, &self.arg_types)?;
        Ok(Box::new(TableRows { cursor }))
    }
}

struct TriggerProgram { ir: Arc<amphi_pl_check::Ir>, arguments: Vec<String>, identity: [String; 4] }
struct TriggerSpi<'a> { host: &'a dyn LanguageFunctionHost }
impl Spi for TriggerSpi<'_> {
    fn exec(&mut self, call: SpiCall<'_>) -> Result<Value, RtError> { FunctionSpi { host: self.host }.exec(call) }
    fn select_into(&mut self, call: SpiCall<'_>) -> Result<(Value, u64), RtError> { FunctionSpi { host: self.host }.select_into(call) }
    fn exec_command(&mut self, call: SpiCall<'_>) -> Result<u64, RtError> { FunctionSpi { host: self.host }.exec_command(call) }
    fn open(&mut self, _call: SpiCall<'_>) -> Result<u64, RtError> { Err(RtError::sql("0A000", "trigger cursors are unavailable", false)) }
    fn fetch(&mut self, _portal: u64, _level: u32) -> Result<Option<Value>, RtError> { Err(RtError::sql("0A000", "trigger cursors are unavailable", false)) }
    fn close(&mut self, _portal: u64, _level: u32) -> Result<(), RtError> { Err(RtError::sql("0A000", "trigger cursors are unavailable", false)) }
    fn visit(&mut self, call: SpiCall<'_>, visitor: &mut dyn FnMut(&mut dyn Spi, Value) -> Result<bool, RtError>) -> Result<(), RtError> { let (value, _) = self.select_into(call)?; visitor(self, value).map(|_| ()) }
}
struct TriggerNotice;
impl Notices for TriggerNotice { fn print(&mut self, _value: &Value) {} fn notice(&mut self, _message: &str) {} }
struct TriggerCancel<'a> { host: &'a dyn LanguageTriggerHost }
impl Cancellation for TriggerCancel<'_> { fn check(&self) -> Result<(), RtError> { self.host.check_cancel().map_err(runtime_error) } }
impl LanguageTriggerProgram for TriggerProgram {
    fn execute(&self, event: LanguageTriggerEvent, old_row: Option<&LanguageValue>, new_row: Option<&LanguageValue>, host: &mut dyn LanguageTriggerHost) -> Result<LanguageTriggerOutcome, LanguageRuntimeError> {
        let function_host = host.function_host().ok_or_else(|| LanguageRuntimeError { sqlstate: "0A000".into(), message: "trigger SQL host is unavailable".into() })?;
        let row = new_row.cloned().unwrap_or(LanguageValue::Null);
        let old = old_row.cloned().unwrap_or(LanguageValue::Null);
        let args = vec![row, old, LanguageValue::Array(self.arguments.iter().cloned().map(LanguageValue::Text).collect()), LanguageValue::Text(match event { LanguageTriggerEvent::Insert => "INSERT", LanguageTriggerEvent::Update => "UPDATE", LanguageTriggerEvent::Delete => "DELETE" }.into()), LanguageValue::Text(self.identity[0].clone()), LanguageValue::Text(self.identity[1].clone()), LanguageValue::Text(self.identity[2].clone()), LanguageValue::Text(self.identity[3].clone())];
        let mut spi = TriggerSpi { host: function_host };
        let mut tx = RejectTx;
        let mut scalars = BasicScalars;
        let mut notices = TriggerNotice;
        let cancel = TriggerCancel { host: &*host };
        let value = amphi_pl_rt::run(&self.ir, &args, Hooks { spi: &mut spi, tx: &mut tx, scalars: &mut scalars, notices: &mut notices, cancel: &cancel }, &amphi_pl_rt::Limits { initial_level: 1, max_steps: 100_000, instruction_budget: 1_000_000, cancel: false }).map_err(|error| LanguageRuntimeError { sqlstate: error.sqlstate.to_string(), message: error.message })?;
        match value { Value::Object(_) => Ok(LanguageTriggerOutcome::Row(value)), Value::Null => Ok(LanguageTriggerOutcome::Skip), _ => Err(LanguageRuntimeError { sqlstate: "42804".into(), message: "a BEFORE ROW trigger must return NEW, OLD, or null".into() }) }
    }
}

pub struct PlamphiLanguage;

impl ProceduralLanguage for PlamphiLanguage {
    fn name(&self) -> &str { "plamphi" }

    fn validate(&self, body: &str) -> Result<(), String> {
        amphi_pl_syntax::parse(body).map(|_| ()).map_err(|error| error.render(body))
    }

    fn compile_scalar(&self, source: LanguageFunctionSource<'_>) -> Result<Box<dyn LanguageScalarProgram>, LanguageCompileError> {
        if source.arg_names.len() != source.arg_types.len() { return Err(compile_error("XX000", "PLAmphi function signature mismatch")); }
        let params = source.arg_names.iter().zip(source.arg_types).map(|(name, oid)| (name.clone(), Ty::scalar(*oid))).collect();
        let ir = lower_body(source.catalog, source.body, source.search_path, params, Some(Ty::scalar(source.return_type)), source.sql_binder)?;
        reject_unsupported(&ir, "persistent PLAmphi scalar functions support scalar control flow only in this slice", false)?;
        Ok(Box::new(ScalarProgram { ir: Arc::new(ir), arg_count: source.arg_types.len() }))
    }

    fn compile_table_function(&self, source: LanguageTableFunctionSource<'_>) -> Result<Box<dyn LanguageTableFunctionProgram>, LanguageCompileError> {
        let parsed = amphi_pl_syntax::parse(source.body).map_err(|error| compile_error("42601", error.render(source.body)))?;
        let block = parsed.ast.block(parsed.body).ok_or_else(|| compile_error("XX000", "table-function body has no root block"))?;
        if block.tail.is_some() || block.stmts.len() != 1 { return Err(compile_error("0A000", "this table-function stage accepts one RETURN QUERY statement")); }
        let statement = parsed.ast.stmt(block.stmts[0]).ok_or_else(|| compile_error("XX000", "table-function statement is missing"))?;
        let amphi_pl_syntax::StmtKind::ReturnQuery { sql } = &statement.kind else { return Err(compile_error("0A000", "table-function body must contain RETURN QUERY")); };
        let binding = source.sql_binder.bind_sql(LanguageSqlRequest { sql, parameter_types: source.arg_types })?;
        if binding.effect != Effect::Read { return Err(compile_error("0A000", "RETURN QUERY currently accepts read-only SELECT statements")); }
        let actual = binding.result_columns.iter().map(|(_, oid)| *oid).collect::<Vec<_>>();
        let expected = source.return_columns.iter().map(|(_, oid)| *oid).collect::<Vec<_>>();
        if actual != expected { return Err(compile_error("42804", format!("RETURN QUERY output types {:?} do not match declared table types {:?}", actual, expected))); }
        Ok(Box::new(TableProgram { sql: sql.to_string(), arg_types: source.arg_types.to_vec(), dependencies: binding.dependencies }))
    }

    fn compile_procedure(&self, source: LanguageProcedureSource<'_>) -> Result<Box<dyn LanguageProcedureProgram>, LanguageCompileError> {
        if source.arg_names.len() != source.arg_types.len() { return Err(compile_error("XX000", "procedure parameter names and types have different lengths")); }
        let params = source.arg_names.iter().zip(source.arg_types).map(|(name, oid)| (name.clone(), Ty::scalar(*oid))).collect();
        let ir = lower_body(source.catalog, source.body, source.search_path, params, None, source.sql_binder)?;
        reject_unsupported(&ir, "PLAmphi procedures in this stage do not support afterCommit or SQL cursors", false)?;
        Ok(Box::new(ProcedureProgram { ir: Arc::new(ir), arg_count: source.arg_types.len() }))
    }

    fn compile_trigger(&self, source: LanguageTriggerSource<'_>) -> Result<Box<dyn LanguageTriggerProgram>, LanguageCompileError> {
        if source.columns.is_empty() { return Err(compile_error("XX000", "trigger relation has no live columns")); }
        let row = Ty::object(source.columns.iter().map(|column| (column.name.clone(), { let ty = Ty::scalar(column.type_oid); if column.nullable { ty.nullable() } else { ty } })).collect());
        let params = vec![
            ("NEW".into(), row.clone()),
            ("OLD".into(), row.clone().nullable()),
            ("TG_ARGV".into(), Ty::array(Ty::scalar(Oid(25)))),
            ("TG_OP".into(), Ty::scalar(Oid(25))),
            ("TG_NAME".into(), Ty::scalar(Oid(25))),
            ("TG_TABLE_NAME".into(), Ty::scalar(Oid(25))),
            ("TG_WHEN".into(), Ty::scalar(Oid(25))),
            ("TG_LEVEL".into(), Ty::scalar(Oid(25))),
        ];
        let ir = lower_body(source.catalog, source.body, source.search_path, params, Some(row.nullable()), source.sql_binder)?;
        reject_unsupported(&ir, "PLAmphi triggers do not support transaction control or cursors", true)?;
        Ok(Box::new(TriggerProgram { ir: Arc::new(ir), arguments: source.arguments.to_vec(), identity: [source.identity.name.into(), source.identity.table.into(), source.identity.when.into(), source.identity.level.into()] }))
    }

    fn compile_inline(&self, source: LanguageInlineSource<'_>) -> Result<Box<dyn LanguageInlineProgram>, LanguageCompileError> {
        let ir = lower_body(source.catalog, source.body, source.search_path, Vec::new(), None, source.sql_binder)?;
        reject_unsupported(&ir, "DO in this stage does not support afterCommit or SQL cursors", false)?;
        Ok(Box::new(InlineProgram { ir: Arc::new(ir) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoSql;
    impl LanguageSqlBinder for NoSql {
        fn bind_sql(&mut self, _request: LanguageSqlRequest<'_>) -> Result<amphi_pl_api::LanguageSqlBinding, LanguageCompileError> {
            Err(compile_error("0A000", "SQL is not used by this test"))
        }
    }

    struct NoHost;
    impl LanguageFunctionHost for NoHost {
        fn execute_scalar(&self, _function: u32, _args: &[LanguageValue]) -> Result<LanguageValue, LanguageRuntimeError> { Err(LanguageRuntimeError { sqlstate: "0A000".into(), message: "not used".into() }) }
        fn execute_query(&self, _sql: &str, _args: &[LanguageValue], _arg_types: &[Oid], _result_type: Oid) -> Result<LanguageValue, LanguageRuntimeError> { Err(LanguageRuntimeError { sqlstate: "0A000".into(), message: "not used".into() }) }
        fn execute_command(&self, _sql: &str, _args: &[LanguageValue], _arg_types: &[Oid]) -> Result<u64, LanguageRuntimeError> { Err(LanguageRuntimeError { sqlstate: "0A000".into(), message: "not used".into() }) }
    }

    #[test]
    fn public_scalar_compiles_and_executes() {
        let mut catalog = amphi_pl_api::MemCatalog::new();
        for (oid, name) in [(16, "bool"), (20, "int8"), (21, "int2"), (23, "int4"), (25, "text"), (701, "float8"), (1700, "numeric")] {
            catalog.insert_type(amphi_pl_api::TypeInfo { oid: Oid(oid), name: name.to_owned() }).unwrap();
        }
        let mut binder = NoSql;
        let program = PlamphiLanguage.compile_scalar(LanguageFunctionSource {
            catalog: &catalog,
            oid: Oid(20_020),
            native: 20_020,
            revision: 1,
            name: "add_one",
            body: "return x + 1;",
            arg_names: &["x".to_owned()],
            arg_types: &[Oid(23)],
            return_type: Oid(23),
            search_path: &[],
            sql_binder: &mut binder,
        }).expect("public scalar should compile");
        assert_eq!(program.execute(&[LanguageValue::Int(41)], &NoHost).unwrap(), LanguageValue::Int(42));
    }
}
