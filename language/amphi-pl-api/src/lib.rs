//! Public, engine-independent contracts for Amphi procedural-language packages.
//!
//! These traits describe the language-owned side of the boundary. The Amphi core supplies the
//! catalog snapshot, SQL binder and runtime host; a language package supplies parsing, checking
//! and program execution. No engine catalog, executor or Rust trait crosses the native ABI.

use std::fmt;
use std::sync::Arc;

pub use amphi_pl_catalog::{
    Attribute, Catalog, IndexInfo, MemCatalog, Oid, Relation, RelationKind, Schema, TypeInfo,
};
pub use amphi_pl_check::{Effect, Ty};
pub use amphi_pl_rt::Value as LanguageValue;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LanguageApiVersion {
    pub major: u16,
    pub minor: u16,
}

pub const LANGUAGE_API_VERSION: LanguageApiVersion = LanguageApiVersion { major: 1, minor: 0 };

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageCompileError {
    pub sqlstate: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageRuntimeError {
    pub sqlstate: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageSqlDependency {
    pub oid: Oid,
    pub attribute: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageSqlBinding {
    pub result_type: Oid,
    pub result_columns: Vec<(String, Oid)>,
    pub result_row_type: Option<Oid>,
    pub dependencies: Vec<LanguageSqlDependency>,
    pub effect: Effect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageSqlCommandBinding {
    pub sql: String,
    pub parameter_names: Vec<String>,
    pub result_columns: Vec<(String, Oid)>,
    pub dependencies: Vec<LanguageSqlDependency>,
    pub effect: Effect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageSqlParameter {
    pub name: String,
    pub type_oid: Oid,
}

#[derive(Debug)]
pub struct LanguageSqlRequest<'a> {
    pub sql: &'a str,
    pub parameter_types: &'a [Oid],
}

#[derive(Debug)]
pub struct LanguageSqlCommandRequest<'a> {
    pub sql: &'a str,
    pub parameter_types: &'a [Oid],
    pub named_parameters: &'a [LanguageSqlParameter],
    pub result_expected: bool,
}

pub trait LanguageSqlBinder {
    fn bind_sql(
        &mut self,
        request: LanguageSqlRequest<'_>,
    ) -> Result<LanguageSqlBinding, LanguageCompileError>;

    fn bind_sql_command(
        &mut self,
        request: LanguageSqlCommandRequest<'_>,
    ) -> Result<LanguageSqlCommandBinding, LanguageCompileError> {
        if request.result_expected || !request.named_parameters.is_empty() {
            return Err(LanguageCompileError {
                sqlstate: "0A000".into(),
                message: "direct SQL binding is not supported by this binder".into(),
            });
        }
        let binding = self.bind_sql(LanguageSqlRequest {
            sql: request.sql,
            parameter_types: request.parameter_types,
        })?;
        Ok(LanguageSqlCommandBinding {
            sql: request.sql.to_owned(),
            parameter_names: Vec::new(),
            result_columns: binding.result_columns,
            dependencies: binding.dependencies,
            effect: binding.effect,
        })
    }
}

pub struct LanguageFunctionSource<'a> {
    pub catalog: &'a dyn Catalog,
    pub oid: Oid,
    pub native: u32,
    pub revision: u64,
    pub name: &'a str,
    pub body: &'a str,
    pub arg_names: &'a [String],
    pub arg_types: &'a [Oid],
    pub return_type: Oid,
    pub search_path: &'a [String],
    pub sql_binder: &'a mut dyn LanguageSqlBinder,
}

impl fmt::Debug for LanguageFunctionSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LanguageFunctionSource")
            .field("oid", &self.oid)
            .field("native", &self.native)
            .field("revision", &self.revision)
            .field("name", &self.name)
            .field("arg_types", &self.arg_types)
            .field("return_type", &self.return_type)
            .finish_non_exhaustive()
    }
}

pub struct LanguageTableFunctionSource<'a> {
    pub catalog: &'a dyn Catalog,
    pub oid: Oid,
    pub native: u32,
    pub revision: u64,
    pub name: &'a str,
    pub body: &'a str,
    pub arg_names: &'a [String],
    pub arg_types: &'a [Oid],
    pub return_columns: &'a [(String, Oid)],
    pub search_path: &'a [String],
    pub sql_binder: &'a mut dyn LanguageSqlBinder,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageTriggerColumn {
    pub name: String,
    pub type_oid: Oid,
    pub nullable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageTriggerEvent {
    Insert,
    Update,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanguageTriggerOutcome {
    Row(LanguageValue),
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LanguageTriggerIdentity<'a> {
    pub name: &'a str,
    pub table: &'a str,
    pub when: &'a str,
    pub level: &'a str,
}

pub struct LanguageTriggerSource<'a> {
    pub catalog: &'a dyn Catalog,
    pub function_oid: Oid,
    pub trigger_oid: Oid,
    pub revision: u64,
    pub relation_oid: Oid,
    pub function_name: &'a str,
    pub identity: LanguageTriggerIdentity<'a>,
    pub body: &'a str,
    pub columns: &'a [LanguageTriggerColumn],
    pub arguments: &'a [String],
    pub search_path: &'a [String],
    pub sql_binder: &'a mut dyn LanguageSqlBinder,
}

pub struct LanguageProcedureSource<'a> {
    pub catalog: &'a dyn Catalog,
    pub oid: Oid,
    pub revision: u64,
    pub name: &'a str,
    pub body: &'a str,
    pub arg_names: &'a [String],
    pub arg_types: &'a [Oid],
    pub search_path: &'a [String],
    pub sql_binder: &'a mut dyn LanguageSqlBinder,
}

pub struct LanguageInlineSource<'a> {
    pub catalog: &'a dyn Catalog,
    pub body: &'a str,
    pub search_path: &'a [String],
    pub sql_binder: &'a mut dyn LanguageSqlBinder,
}

pub trait LanguageInlineHost {
    fn execute_sql(
        &mut self,
        sql: &str,
        args: &[LanguageValue],
        arg_types: &[Oid],
        result_as_record: bool,
        effect: Effect,
    ) -> Result<Vec<LanguageValue>, LanguageRuntimeError>;

    fn execute_sql_command(
        &mut self,
        sql: &str,
        args: &[LanguageValue],
        arg_types: &[Oid],
        effect: Effect,
    ) -> Result<u64, LanguageRuntimeError>;

    fn transaction(
        &mut self,
        action: LanguageTransactionAction,
        level: u32,
    ) -> Result<(), LanguageRuntimeError>;
    fn start_inline(&mut self) -> Result<u32, LanguageRuntimeError>;
    fn transaction_level(&mut self) -> Result<u32, LanguageRuntimeError>;
    fn check_cancel(&self) -> Result<(), LanguageRuntimeError>;
    fn notice(&mut self, severity: &str, sqlstate: &str, message: &str);
    fn execute_resource_operation(
        &mut self,
        _resource: Oid,
        _operation: &str,
        _args: &[LanguageValue],
    ) -> Result<LanguageValue, LanguageRuntimeError> {
        Err(LanguageRuntimeError {
            sqlstate: "0A000".into(),
            message: "resource operations are unavailable in this language host".into(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageTransactionAction {
    Begin,
    Commit,
    Rollback,
    Savepoint,
    Release,
    RollbackTo,
}

pub trait LanguageFunctionHost {
    fn execute_scalar(
        &self,
        function: u32,
        args: &[LanguageValue],
    ) -> Result<LanguageValue, LanguageRuntimeError>;
    fn execute_query(
        &self,
        sql: &str,
        args: &[LanguageValue],
        arg_types: &[Oid],
        result_type: Oid,
    ) -> Result<LanguageValue, LanguageRuntimeError>;
    fn execute_command(
        &self,
        sql: &str,
        args: &[LanguageValue],
        arg_types: &[Oid],
    ) -> Result<u64, LanguageRuntimeError>;
}

pub trait LanguageTriggerHost {
    fn check_cancel(&self) -> Result<(), LanguageRuntimeError>;
    fn notice(&mut self, severity: &str, sqlstate: &str, message: &str);
    fn function_host(&self) -> Option<&dyn LanguageFunctionHost> {
        None
    }
}

pub trait LanguageQueryCursor {
    fn next_row(&mut self) -> Result<Option<Vec<LanguageValue>>, LanguageRuntimeError>;
}

pub trait LanguageTableFunctionHost {
    fn open_query<'a>(
        &'a self,
        sql: &str,
        args: &[LanguageValue],
        arg_types: &[Oid],
    ) -> Result<Box<dyn LanguageQueryCursor + 'a>, LanguageRuntimeError>;
    fn check_cancel(&self) -> Result<(), LanguageRuntimeError>;
}

pub trait LanguageInlineProgram: Send + Sync {
    fn execute(&self, host: &mut dyn LanguageInlineHost) -> Result<(), LanguageRuntimeError>;
}

pub trait LanguageProcedureProgram: Send + Sync {
    fn execute(
        &self,
        args: &[LanguageValue],
        host: &mut dyn LanguageInlineHost,
    ) -> Result<(), LanguageRuntimeError>;
}

pub trait LanguageTableRowSource {
    fn next_row(&mut self) -> Result<Option<Vec<LanguageValue>>, LanguageRuntimeError>;
}

pub trait LanguageTableFunctionProgram: Send + Sync {
    fn dependencies(&self) -> &[LanguageSqlDependency] {
        &[]
    }
    fn open<'a>(
        &'a self,
        args: &[LanguageValue],
        host: &'a dyn LanguageTableFunctionHost,
    ) -> Result<Box<dyn LanguageTableRowSource + 'a>, LanguageRuntimeError>;
}

pub trait LanguageTriggerProgram: Send + Sync {
    fn execute(
        &self,
        event: LanguageTriggerEvent,
        old_row: Option<&LanguageValue>,
        new_row: Option<&LanguageValue>,
        host: &mut dyn LanguageTriggerHost,
    ) -> Result<LanguageTriggerOutcome, LanguageRuntimeError>;
}

pub trait LanguageScalarProgram: Send + Sync {
    fn execute(
        &self,
        args: &[LanguageValue],
        host: &dyn LanguageFunctionHost,
    ) -> Result<LanguageValue, LanguageRuntimeError>;
}

pub struct LanguageHandler {
    pub name: String,
    pub validate: Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
}

pub trait ProceduralLanguage: Send + Sync {
    fn name(&self) -> &str;
    fn api_version(&self) -> LanguageApiVersion {
        LANGUAGE_API_VERSION
    }
    fn validate(&self, body: &str) -> Result<(), String>;
    fn compile_scalar(
        &self,
        source: LanguageFunctionSource<'_>,
    ) -> Result<Box<dyn LanguageScalarProgram>, LanguageCompileError>;
    fn compile_table_function(
        &self,
        source: LanguageTableFunctionSource<'_>,
    ) -> Result<Box<dyn LanguageTableFunctionProgram>, LanguageCompileError>;
    fn compile_procedure(
        &self,
        source: LanguageProcedureSource<'_>,
    ) -> Result<Box<dyn LanguageProcedureProgram>, LanguageCompileError>;
    fn compile_trigger(
        &self,
        source: LanguageTriggerSource<'_>,
    ) -> Result<Box<dyn LanguageTriggerProgram>, LanguageCompileError>;
    fn compile_inline(
        &self,
        source: LanguageInlineSource<'_>,
    ) -> Result<Box<dyn LanguageInlineProgram>, LanguageCompileError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Binder;

    impl LanguageSqlBinder for Binder {
        fn bind_sql(
            &mut self,
            _request: LanguageSqlRequest<'_>,
        ) -> Result<LanguageSqlBinding, LanguageCompileError> {
            Ok(LanguageSqlBinding {
                result_type: Oid(23),
                result_columns: vec![("value".into(), Oid(23))],
                result_row_type: None,
                dependencies: vec![],
                effect: Effect::Read,
            })
        }
    }

    #[test]
    fn exposes_a_versioned_public_contract() {
        assert_eq!(
            LANGUAGE_API_VERSION,
            LanguageApiVersion { major: 1, minor: 0 }
        );
        let mut binder = Binder;
        let binding = binder
            .bind_sql_command(LanguageSqlCommandRequest {
                sql: "SELECT 1",
                parameter_types: &[],
                named_parameters: &[],
                result_expected: false,
            })
            .unwrap();
        assert_eq!(binding.sql, "SELECT 1");
        assert_eq!(binding.result_columns, vec![("value".into(), Oid(23))]);
    }
}
