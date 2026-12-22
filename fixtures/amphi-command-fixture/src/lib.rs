#![allow(unsafe_code)]

use amphi_sdk::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static COMMAND_SERVICE: AtomicUsize = AtomicUsize::new(0);

extern "C" fn probe(
    _context: *const CommandContext,
    payload: Buffer,
    error: *mut ErrorBuffer,
    _state: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    let payload = if payload.ptr.is_null() && payload.len != 0 {
        amphi_sdk::provider_set_error(error, "22023", "command payload has a null buffer");
        return -1;
    } else if payload.len == 0 {
        ""
    } else {
        // SAFETY: the host borrows the command payload for the callback duration.
        match std::str::from_utf8(unsafe { std::slice::from_raw_parts(payload.ptr, payload.len) }) {
            Ok(value) => value,
            Err(_) => {
                amphi_sdk::provider_set_error(error, "22021", "command payload is not UTF-8");
                return -1;
            }
        }
    };
    if payload.eq_ignore_ascii_case("PING") {
        0
    } else if payload.eq_ignore_ascii_case("HOST") {
        let service = COMMAND_SERVICE.load(Ordering::Acquire) as *const CommandHostService;
        match amphi_sdk::command_host_json(
            service,
            _context,
            "read_object",
            &serde_json::json!({ "oid": 0 }),
        ) {
            Ok(serde_json::Value::Null) => 0,
            Ok(_) => {
                amphi_sdk::provider_set_error(error, "XX000", "unexpected host response");
                -1
            }
            Err(value) => {
                amphi_sdk::write_error(error, &value);
                -1
            }
        }
    } else {
        amphi_sdk::provider_set_error(error, "42601", "expected PING");
        -1
    }
}

amphi_command!(probe_command, "probe", false, probe);

#[unsafe(no_mangle)]
pub extern "C" fn amphi_abi_version() -> u32 {
    ABI_V1
}

#[unsafe(no_mangle)]
pub extern "C" fn amphi_extension_init(host: *const Host, loader: *mut Loader) -> i32 {
    if host.is_null() {
        return -1;
    }
    // SAFETY: the engine owns the host table for the initialization call.
    let host = unsafe { &*host };
    let Some(get_service) = host.get_service else { return -1 };
    let name = b"amphi.command.host\0";
    let service = get_service(name.as_ptr().cast(), 1);
    if service.is_null() {
        return -1;
    }
    COMMAND_SERVICE.store(service as usize, Ordering::Release);
    register_commands(host, loader, &[&probe_command::DEFINITION])
}
