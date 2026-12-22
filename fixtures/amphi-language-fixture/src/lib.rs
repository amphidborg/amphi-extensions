#![allow(unsafe_code)]

use amphi_sdk::prelude::*;
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

static LANGUAGE_SERVICE: AtomicUsize = AtomicUsize::new(0);

extern "C" fn validate(body: Buffer, error: *mut ErrorBuffer, _state: *mut std::ffi::c_void) -> i32 {
    let bytes = amphi_sdk::provider_buffer(&body);
    let Ok(body) = String::from_utf8(bytes) else {
        amphi_sdk::provider_set_error(error, "22021", "language body is not valid UTF-8");
        return -1;
    };
    if body.contains("INVALID") {
        amphi_sdk::provider_set_error(error, "42601", "language fixture rejected the body");
        -1
    } else {
        0
    }
}

extern "C" fn compile_scalar(
    source: Buffer,
    program: *mut *mut c_void,
    error: *mut ErrorBuffer,
    _state: *mut c_void,
) -> i32 {
    if program.is_null() {
        provider_set_error(error, "XX000", "compile callback received a null program slot");
        return -1;
    }
    let bytes = provider_buffer(&source);
    let Ok(source) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        provider_set_error(error, "22021", "language source is not valid JSON");
        return -1;
    };
    let service = LANGUAGE_SERVICE.load(Ordering::Acquire) as *const LanguageHostService;
    if service.is_null() {
        provider_set_error(error, "XX000", "language host service was not installed");
        return -1;
    }
    if let Err(value) = language_host_json(service, "bind_sql", &serde_json::json!({"sql": "SELECT 1", "parameter_types": []})) {
        provider_set_error(error, &value.sqlstate, &value.message);
        return -1;
    }
    if source.get("body").and_then(serde_json::Value::as_str).is_some_and(|body| body.contains("INVALID")) {
        provider_set_error(error, "42601", "language fixture rejected the body");
        return -1;
    }
    // The fixture has no package-owned compiled state; the non-null marker proves that the
    // compile/free lifecycle is exercised by the host.
    let marker = Box::into_raw(Box::new(()));
    // SAFETY: the host supplied the output slot for this callback.
    unsafe { *program = marker.cast(); }
    0
}

thread_local! { static OUTPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) }; }

extern "C" fn call_scalar(
    program: *mut c_void,
    _args: Buffer,
    output: *mut Buffer,
    error: *mut ErrorBuffer,
    _state: *mut c_void,
) -> i32 {
    if program.is_null() || output.is_null() {
        provider_set_error(error, "XX000", "language fixture call received a null pointer");
        return -1;
    }
    let service = LANGUAGE_SERVICE.load(Ordering::Acquire) as *const LanguageHostService;
    if service.is_null() {
        provider_set_error(error, "XX000", "language host service was not installed");
        return -1;
    }
    if !matches!(language_host_json(service, "check_cancel", &serde_json::json!({})), Ok(serde_json::Value::Bool(true))) {
        provider_set_error(error, "XX000", "language host check_cancel failed");
        return -1;
    }
    for (operation, request) in [
        ("function_savepoint", serde_json::json!({"level": 1})),
        ("function_savepoint", serde_json::json!({"level": 2})),
        ("function_release_savepoint", serde_json::json!({"level": 2})),
        ("execute_command", serde_json::json!({"function": 0, "revision": 0, "sql": "INSERT INTO language_probe VALUES (1)", "arg_types": [], "args": []})),
        ("function_rollback_savepoint", serde_json::json!({"level": 1})),
    ] {
        if let Err(value) = language_host_json(service, operation, &request) {
            provider_set_error(error, &value.sqlstate, &value.message);
            return -1;
        }
    }
    let result = match language_host_json(service, "execute_query", &serde_json::json!({
        "function": 0, "revision": 0, "sql": "SELECT 40 + 2", "arg_types": [], "args": [], "result_type": 23
    })) {
        Ok(value) => value,
        Err(value) => { provider_set_error(error, &value.sqlstate, &value.message); return -1; }
    };
    OUTPUT.with(|slot| {
        let mut slot = slot.borrow_mut();
        *slot = match serde_json::to_vec(&result) { Ok(value) => value, Err(_) => { provider_set_error(error, "XX000", "could not encode language result"); return; } };
        // SAFETY: output is valid for the callback duration and the host copies the buffer.
        unsafe { *output = Buffer { ptr: slot.as_ptr(), len: slot.len() }; }
    });
    0
}

extern "C" fn compile_table(
    source: Buffer,
    program: *mut *mut c_void,
    error: *mut ErrorBuffer,
    state: *mut c_void,
) -> i32 {
    compile_scalar(source, program, error, state)
}

extern "C" fn call_table(
    program: *mut c_void,
    _args: Buffer,
    output: *mut Buffer,
    error: *mut ErrorBuffer,
    _state: *mut c_void,
) -> i32 {
    if program.is_null() || output.is_null() {
        provider_set_error(error, "XX000", "table fixture call received a null pointer");
        return -1;
    }
    OUTPUT.with(|slot| {
        let mut slot = slot.borrow_mut();
        *slot = br##"[[{"kind":"int","value":7}],[{"kind":"int","value":8}]]"##.to_vec();
        // SAFETY: output is valid for the callback duration and the host copies the buffer.
        unsafe { *output = Buffer { ptr: slot.as_ptr(), len: slot.len() }; }
    });
    0
}

extern "C" fn open_table(
    program: *mut c_void,
    _args: Buffer,
    cursor: *mut *mut c_void,
    error: *mut ErrorBuffer,
    _state: *mut c_void,
) -> i32 {
    if program.is_null() || cursor.is_null() {
        provider_set_error(error, "XX000", "table cursor open received a null pointer");
        return -1;
    }
    unsafe { *cursor = Box::into_raw(Box::new(0usize)).cast(); }
    0
}

extern "C" fn next_table(cursor: *mut c_void, output: *mut Buffer, error: *mut ErrorBuffer, _state: *mut c_void) -> i32 {
    if cursor.is_null() || output.is_null() {
        provider_set_error(error, "XX000", "table cursor next received a null pointer");
        return -1;
    }
    let index = unsafe { &mut *cursor.cast::<usize>() };
    let value: &[u8] = match *index { 0 => br##"[{"kind":"int","value":7}]"##, 1 => br##"[{"kind":"int","value":8}]"##, _ => br##"null"## };
    *index = index.saturating_add(1);
    OUTPUT.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.clear(); slot.extend_from_slice(value);
        unsafe { *output = Buffer { ptr: slot.as_ptr(), len: slot.len() }; }
    });
    0
}

extern "C" fn free_cursor(cursor: *mut c_void, _state: *mut c_void) {
    if !cursor.is_null() { unsafe { drop(Box::from_raw(cursor.cast::<usize>())); } }
}

extern "C" fn compile_procedure(
    source: Buffer,
    program: *mut *mut c_void,
    error: *mut ErrorBuffer,
    state: *mut c_void,
) -> i32 {
    compile_scalar(source, program, error, state)
}

extern "C" fn call_procedure(
    program: *mut c_void,
    _args: Buffer,
    _output: *mut Buffer,
    error: *mut ErrorBuffer,
    _state: *mut c_void,
) -> i32 {
    if program.is_null() {
        provider_set_error(error, "XX000", "procedure fixture call received a null pointer");
        return -1;
    }
    let service = LANGUAGE_SERVICE.load(Ordering::Acquire) as *const LanguageHostService;
    if service.is_null() || !matches!(language_host_json(service, "check_cancel", &serde_json::json!({})), Ok(serde_json::Value::Bool(true))) {
        provider_set_error(error, "XX000", "procedure fixture could not call check_cancel");
        return -1;
    }
    if let Err(value) = language_host_json(service, "notice", &serde_json::json!({"severity": "NOTICE", "sqlstate": "00000", "message": "fixture procedure called"})) {
        provider_set_error(error, &value.sqlstate, &value.message);
        return -1;
    }
    for (operation, request) in [
        ("transaction", serde_json::json!({"action": "savepoint", "level": 1})),
        ("execute_command", serde_json::json!({"sql": "INSERT INTO procedure_probe VALUES (1)", "args": [], "arg_types": [], "effect": "transactional"})),
        ("transaction", serde_json::json!({"action": "release", "level": 1})),
    ] {
        if let Err(value) = language_host_json(service, operation, &request) {
            provider_set_error(error, &value.sqlstate, &value.message);
            return -1;
        }
    }
    0
}

extern "C" fn compile_trigger(source: Buffer, program: *mut *mut c_void, error: *mut ErrorBuffer, state: *mut c_void) -> i32 {
    compile_scalar(source, program, error, state)
}

extern "C" fn call_trigger(
    program: *mut c_void,
    _event: Buffer,
    _old_row: Buffer,
    _new_row: Buffer,
    output: *mut Buffer,
    error: *mut ErrorBuffer,
    _state: *mut c_void,
) -> i32 {
    if program.is_null() || output.is_null() {
        provider_set_error(error, "XX000", "trigger fixture call received a null pointer");
        return -1;
    }
    OUTPUT.with(|slot| {
        let mut slot = slot.borrow_mut();
        *slot = br##"{"kind":"row","value":[{"name":"value","value":{"kind":"int","value":2}}]}"##.to_vec();
        unsafe { *output = Buffer { ptr: slot.as_ptr(), len: slot.len() }; }
    });
    0
}

extern "C" fn compile_inline(source: Buffer, program: *mut *mut c_void, error: *mut ErrorBuffer, state: *mut c_void) -> i32 {
    compile_scalar(source, program, error, state)
}

extern "C" fn call_inline(program: *mut c_void, _output: *mut Buffer, error: *mut ErrorBuffer, _state: *mut c_void) -> i32 {
    if program.is_null() {
        provider_set_error(error, "XX000", "inline fixture call received a null pointer");
        return -1;
    }
    let service = LANGUAGE_SERVICE.load(Ordering::Acquire) as *const LanguageHostService;
    if service.is_null() || language_host_json(service, "check_cancel", &serde_json::json!({})).is_err() {
        provider_set_error(error, "XX000", "inline fixture could not call check_cancel");
        return -1;
    }
    0
}

extern "C" fn free_program(program: *mut c_void, _state: *mut c_void) {
    if !program.is_null() {
        // SAFETY: the host calls this exactly once for the marker allocated by compile_scalar.
        unsafe { drop(Box::from_raw(program.cast::<()>())); }
    }
}

amphi_language_scalar!(fixture_language, "fixture_lang", 1, 0, validate, compile_scalar, call_scalar, free_program);
amphi_language_table!(fixture_table_language, "fixture_table_lang", 1, 0, validate, compile_table, call_table, free_program);
amphi_language_table_cursor!(fixture_cursor_language, "fixture_cursor_lang", 1, 0, validate, compile_table, open_table, next_table, free_program, free_cursor);
amphi_language_procedure!(fixture_procedure_language, "fixture_proc_lang", 1, 0, validate, compile_procedure, call_procedure, free_program);
amphi_language_trigger!(fixture_trigger_language, "fixture_trigger_lang", 1, 0, validate, compile_trigger, call_trigger, free_program);
amphi_language_inline!(fixture_inline_language, "fixture_inline_lang", 1, 0, validate, compile_inline, call_inline, free_program);

#[unsafe(no_mangle)]
pub extern "C" fn amphi_abi_version() -> u32 { ABI_V1 }

#[unsafe(no_mangle)]
pub extern "C" fn amphi_extension_init(host: *const Host, loader: *mut Loader) -> i32 {
    if host.is_null() { return -1; }
    // SAFETY: the engine owns the host table for the initialization call.
    let host = unsafe { &*host };
    let Some(get_service) = host.get_service else { return -1 };
    let service = get_service(b"amphi.language.host\0".as_ptr().cast(), 1);
    if service.is_null() { return -1; }
    LANGUAGE_SERVICE.store(service as usize, Ordering::Release);
    if register_language(host, loader, &fixture_language::DEFINITION) != 0 { return -1; }
    if register_language(host, loader, &fixture_table_language::DEFINITION) != 0 { return -1; }
    if register_language(host, loader, &fixture_cursor_language::DEFINITION) != 0 { return -1; }
    if register_language(host, loader, &fixture_procedure_language::DEFINITION) != 0 { return -1; }
    if register_language(host, loader, &fixture_trigger_language::DEFINITION) != 0 { return -1; }
    register_language(host, loader, &fixture_inline_language::DEFINITION)
}
