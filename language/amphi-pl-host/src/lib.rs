//! Safe-ish Rust conveniences for calling Amphi's public language host service.
//!
//! The service itself is defined by `amphi-sdk` and crosses the native boundary as JSON.
//! This crate deliberately contains no Amphi engine or catalog dependency, so a language
//! package can be built in a standalone public repository.

use amphi_sdk::{LanguageHostService, language_host, language_host_json};
use serde_json::{Value, json};

pub use amphi_sdk::LANGUAGE_HOST_V1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostError {
    pub sqlstate: String,
    pub message: String,
}

impl From<amphi_sdk::Error> for HostError {
    fn from(error: amphi_sdk::Error) -> Self {
        Self {
            sqlstate: error.sqlstate,
            message: error.message,
        }
    }
}

pub type Result<T> = std::result::Result<T, HostError>;

/// A client bound to one invocation of the host service.
pub struct HostClient {
    service: *const LanguageHostService,
}

impl HostClient {
    /// # Safety
    ///
    /// `service` must be the valid v1 service pointer supplied by Amphi and must remain valid
    /// for the lifetime of this client. The client is intended to be used during one extension
    /// callback and must not outlive the host invocation that supplied the pointer.
    pub unsafe fn from_raw(service: *const LanguageHostService) -> Self {
        Self { service }
    }

    pub fn call(&self, operation: &str, request: &Value) -> Result<Value> {
        language_host_json(self.service, operation, request).map_err(Into::into)
    }

    pub fn catalog(&self, request: Value) -> Result<Value> {
        self.call(language_host::CATALOG, &request)
    }

    pub fn bind_sql(&self, sql: &str) -> Result<Value> {
        self.call(language_host::BIND_SQL, &json!({ "sql": sql }))
    }

    pub fn bind_sql_command(&self, sql: &str) -> Result<Value> {
        self.call(language_host::BIND_SQL_COMMAND, &json!({ "sql": sql }))
    }

    pub fn execute_sql(&self, sql: &str) -> Result<Value> {
        self.call(language_host::EXECUTE_SQL, &json!({ "sql": sql }))
    }

    pub fn execute_command(&self, sql: &str) -> Result<u64> {
        let response = self.call(language_host::EXECUTE_COMMAND, &json!({ "sql": sql }))?;
        response
            .as_u64()
            .ok_or_else(|| invalid_response("language host returned a non-numeric command count"))
    }

    pub fn execute_query(&self, sql: &str) -> Result<Value> {
        self.call(language_host::EXECUTE_QUERY, &json!({ "sql": sql }))
    }

    pub fn transaction(&self, action: &str) -> Result<Value> {
        self.call(language_host::TRANSACTION, &json!({ "action": action }))
    }

    pub fn start_inline(&self, sql: &str) -> Result<Value> {
        self.call(language_host::START_INLINE, &json!({ "sql": sql }))
    }

    pub fn transaction_level(&self) -> Result<Value> {
        self.call(language_host::TRANSACTION_LEVEL, &json!({}))
    }

    pub fn check_cancel(&self) -> Result<Value> {
        self.call(language_host::CHECK_CANCEL, &json!({}))
    }

    pub fn notice(&self, message: &str) -> Result<Value> {
        self.call(language_host::NOTICE, &json!({ "message": message }))
    }
}

fn invalid_response(message: &str) -> HostError {
    HostError {
        sqlstate: "XX000".to_owned(),
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_command_count() {
        let error = unsafe { HostClient::from_raw(std::ptr::null()) }
            .execute_command("")
            .unwrap_err();
        assert_eq!(error.sqlstate, "XX000");
    }
}
