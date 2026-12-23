#![allow(unsafe_code)]

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use amphi_sdk::prelude::*;
use amphi_slm_protocol::{
    PROTOCOL_VERSION, REQUIRED_RUNTIME_CAPABILITIES, health_request, send_request,
};
use serde_json::{Value, json};

const PUBLIC_SCHEMA: u32 = 2200;
const CHECK_TIMEOUT: Duration = Duration::from_millis(250);
static HOST_SERVICE: AtomicUsize = AtomicUsize::new(0);

fn error(state: &str, message: impl Into<String>) -> amphi_sdk::Error {
    amphi_sdk::Error::new(state, message)
}

fn host(
    context: *const CommandContext,
    operation: &str,
    request: Value,
) -> amphi_sdk::Result<Value> {
    let service = HOST_SERVICE.load(Ordering::Acquire) as *const CommandHostService;
    if service.is_null() {
        return Err(error("XX000", "Amphi command host service is unavailable"));
    }
    amphi_sdk::command_host_json(service, context, operation, &request)
}

fn oid(object: &Value) -> amphi_sdk::Result<u32> {
    object
        .get("oid")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| error("XX000", "extension object has no valid OID"))
}

fn field<'a>(object: &'a Value, name: &str) -> Option<&'a Value> {
    object
        .get("fields")?
        .as_array()?
        .iter()
        .find(|value| value.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|value| value.get("value"))
}

fn field_text(object: &Value, name: &str) -> Option<String> {
    field(object, name).and_then(|value| {
        value
            .as_str()
            .map(str::to_owned)
            .or_else(|| value.as_i64().map(|v| v.to_string()))
    })
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn valid_socket(value: &str) -> bool {
    value.starts_with('/') && value.len() <= 4096 && !value.as_bytes().contains(&0)
}

fn tokenize(command: &str) -> amphi_sdk::Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = command.chars().peekable();
    while let Some(character) = chars.next() {
        if quoted {
            if character == '\'' {
                if chars.peek() == Some(&'\'') {
                    current.push('\'');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                current.push(character);
            }
        } else if character == '\'' {
            quoted = true;
        } else if character.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
    }
    if quoted {
        return Err(error("42601", "unterminated quoted SLM command value"));
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Ok(tokens)
}

fn normalized(tokens: Vec<String>) -> Vec<String> {
    tokens
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            if index == 0
                || matches!(
                    value.to_ascii_uppercase().as_str(),
                    "REGISTER" | "RUNTIME" | "SOCKET" | "CHECK" | "ALTER" | "DROP"
                )
            {
                value.to_ascii_uppercase()
            } else {
                value
            }
        })
        .collect()
}

fn create_runtime(
    context: *const CommandContext,
    name: &str,
    socket: &str,
) -> amphi_sdk::Result<()> {
    if !valid_name(name) {
        return Err(error("42602", "invalid SLM runtime name"));
    }
    if !valid_socket(socket) {
        return Err(error(
            "22023",
            "SLM runtime socket must be an absolute local path",
        ));
    }
    let object = host(
        context,
        "create_object",
        json!({
            "kind": "runtime", "schema": PUBLIC_SCHEMA, "name": name, "format_version": 1,
            "restore_sql": format!("EXTENSION slm REGISTER RUNTIME {name} SOCKET '{socket}'"),
            "fields": [
                {"name": "transport", "value": "local_unix"},
                {"name": "socket", "value": socket},
                {"name": "protocol_version", "value": PROTOCOL_VERSION},
                {"name": "capabilities", "value": "[]"},
                {"name": "status", "value": "registered"},
                {"name": "last_error", "value": ""}
            ], "dependencies": []
        }),
    )?;
    host(
        context,
        "set_object_comment",
        json!({"oid": oid(&object)?, "comment": "SLM local worker runtime"}),
    )?;
    host(
        context,
        "set_object_tag",
        json!({"oid": oid(&object)?, "key": "slm", "value": "runtime"}),
    )?;
    Ok(())
}

fn find_runtime(context: *const CommandContext, name: &str) -> amphi_sdk::Result<Value> {
    let object = host(
        context,
        "find_object",
        json!({"extension": "amphi_slm", "kind": "runtime", "schema": PUBLIC_SCHEMA, "name": name}),
    )?;
    if object.is_null() {
        return Err(error("42704", format!("SLM runtime \"{name}\" is absent")));
    }
    Ok(object)
}

fn updated_fields(object: &Value, replacements: &[(&str, Value)]) -> amphi_sdk::Result<Vec<Value>> {
    let Some(fields) = object.get("fields").and_then(Value::as_array) else {
        return Err(error("XX000", "SLM runtime fields are unavailable"));
    };
    Ok(fields
        .iter()
        .map(|field| {
            let name = field
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            replacements
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| json!({"name": name, "value": value}))
                .unwrap_or_else(|| field.clone())
        })
        .collect())
}

fn check_runtime(context: *const CommandContext, name: &str) -> amphi_sdk::Result<()> {
    let object = find_runtime(context, name)?;
    let socket = field_text(&object, "socket")
        .ok_or_else(|| error("XX000", "SLM runtime socket is unavailable"))?;
    let mut stream = UnixStream::connect(&socket)
        .map_err(|value| error("08001", format!("SLM runtime is unavailable: {value}")))?;
    stream
        .set_read_timeout(Some(CHECK_TIMEOUT))
        .map_err(|value| error("08001", format!("configure SLM health timeout: {value}")))?;
    stream
        .set_write_timeout(Some(CHECK_TIMEOUT))
        .map_err(|value| error("08001", format!("configure SLM health timeout: {value}")))?;
    let response = send_request(
        &mut stream,
        &health_request(format!("slm-health-{}", oid(&object)?)),
    )
    .map_err(|value| error("08001", format!("SLM health request failed: {value}")))?;
    if !response.ok {
        return Err(error("58000", "SLM worker rejected health request"));
    }
    if response.protocol != PROTOCOL_VERSION {
        return Err(error("0A000", "SLM runtime protocol is incompatible"));
    }
    let result = response
        .result
        .ok_or_else(|| error("58000", "SLM health response has no result"))?;
    let capabilities = result
        .get("capabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| error("0A000", "SLM runtime did not advertise capabilities"))?;
    let missing = REQUIRED_RUNTIME_CAPABILITIES.iter().find(|required| {
        !capabilities
            .iter()
            .any(|value| value.as_str() == Some(**required))
    });
    if let Some(missing) = missing {
        return Err(error(
            "0A000",
            format!("SLM runtime is missing capability {missing}"),
        ));
    }
    let capability_json = serde_json::to_string(capabilities)
        .map_err(|_| error("XX000", "could not encode SLM capabilities"))?;
    let fields = updated_fields(
        &object,
        &[
            ("protocol_version", json!(response.protocol)),
            ("capabilities", json!(capability_json)),
            ("status", json!("ready")),
            ("last_error", json!("")),
        ],
    )?;
    host(
        context,
        "alter_object",
        json!({"oid": oid(&object)?, "format_version": 1, "fields": fields, "dependencies": object.get("dependencies").cloned().unwrap_or_else(|| json!([]))}),
    )?;
    Ok(())
}

fn alter_runtime(
    context: *const CommandContext,
    name: &str,
    socket: &str,
) -> amphi_sdk::Result<()> {
    if !valid_socket(socket) {
        return Err(error(
            "22023",
            "SLM runtime socket must be an absolute local path",
        ));
    }
    let object = find_runtime(context, name)?;
    let fields = updated_fields(
        &object,
        &[
            ("socket", json!(socket)),
            ("status", json!("registered")),
            ("last_error", json!("")),
        ],
    )?;
    host(
        context,
        "alter_object",
        json!({"oid": oid(&object)?, "format_version": 1, "fields": fields, "dependencies": object.get("dependencies").cloned().unwrap_or_else(|| json!([]))}),
    )?;
    Ok(())
}

fn drop_runtime(context: *const CommandContext, name: &str) -> amphi_sdk::Result<()> {
    let object = find_runtime(context, name)?;
    host(
        context,
        "check_object_privilege",
        json!({"oid": oid(&object)?, "privilege": "usage"}),
    )?;
    host(context, "drop_object", json!({"oid": oid(&object)?}))?;
    Ok(())
}

fn run(context: *const CommandContext, command: &str) -> amphi_sdk::Result<()> {
    let words = normalized(tokenize(command)?);
    match words.as_slice() {
        [register, runtime, name, socket_key, socket]
            if register == "REGISTER" && runtime == "RUNTIME" && socket_key == "SOCKET" =>
        {
            create_runtime(context, name, socket)
        }
        [check, runtime, name] if check == "CHECK" && runtime == "RUNTIME" => {
            check_runtime(context, name)
        }
        [alter, runtime, name, socket_key, socket]
            if alter == "ALTER" && runtime == "RUNTIME" && socket_key == "SOCKET" =>
        {
            alter_runtime(context, name, socket)
        }
        [drop, runtime, name] if drop == "DROP" && runtime == "RUNTIME" => {
            drop_runtime(context, name)
        }
        _ => Err(error("42601", "expected REGISTER/CHECK/ALTER/DROP RUNTIME")),
    }
}

extern "C" fn command(
    context: *const CommandContext,
    payload: Buffer,
    error_buffer: *mut ErrorBuffer,
    _state: *mut std::ffi::c_void,
) -> i32 {
    let result = std::panic::catch_unwind(|| {
        if payload.ptr.is_null() && payload.len != 0 {
            return Err(error("22023", "command payload has a null buffer"));
        }
        let bytes = if payload.len == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(payload.ptr, payload.len) }
        };
        let command = std::str::from_utf8(bytes)
            .map_err(|_| error("22021", "command payload is not UTF-8"))?;
        run(context, command)
    })
    .unwrap_or_else(|_| Err(error("XX000", "panic in SLM native command")));
    match result {
        Ok(()) => 0,
        Err(value) => {
            write_error(error_buffer, &value);
            -1
        }
    }
}

amphi_command!(slm_command, "slm", false, command);

#[unsafe(no_mangle)]
pub extern "C" fn amphi_abi_version() -> u32 {
    ABI_V1
}

#[unsafe(no_mangle)]
pub extern "C" fn amphi_extension_init(host: *const Host, loader: *mut Loader) -> i32 {
    if host.is_null() {
        return -1;
    }
    let host = unsafe { &*host };
    let Some(get_service) = host.get_service else {
        return -1;
    };
    let service = get_service(b"amphi.command.host\0".as_ptr().cast(), 1);
    if service.is_null() {
        return -1;
    }
    HOST_SERVICE.store(service as usize, Ordering::Release);
    register_commands(host, loader, &[&slm_command::DEFINITION])
}
