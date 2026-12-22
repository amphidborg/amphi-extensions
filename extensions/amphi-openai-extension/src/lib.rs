//! Native OpenAI Responses API extension.
//!
//! The engine resolves the connection and SECRET before the provider callback runs. The package
//! owns only HTTP/TLS and response decoding; it never receives catalog or engine internals.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
#![allow(unsafe_code)]

use amphi_sdk::prelude::*;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, pki_types::ServerName};
use serde_json::{Value as Json, json};
use std::cell::RefCell;
use std::ffi::{c_char, c_void};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const OPENAI_PROVIDER: &[u8] = b"openai\0";
const COMPLETE_NAME: &[u8] = b"complete\0";
const API_HOST: &str = "api.openai.com";
const API_PATH: &str = "/v1/responses";
const MAX_PROMPT_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

static EXTERNAL_SERVICE: AtomicPtr<ExternalInvokeService> = AtomicPtr::new(std::ptr::null_mut());

thread_local! {
    static OUTPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn option(values: &[(String, String)], name: &str) -> Option<String> {
    values.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
}

fn set_error(error: *mut ErrorBuffer, sqlstate: &str, message: &str) {
    if error.is_null() { return; }
    write_error(error, &Error::new(sqlstate, message));
}

extern "C" fn validate_connection(ptr: *const ProviderOption, count: usize, error: *mut ErrorBuffer) -> i32 {
    let values = provider_options(ptr, count);
    let keys = values.iter().filter(|(name, _)| name == "api_key").count();
    let valid = keys == 1 && option(&values, "api_key").is_some_and(|key| {
        !key.is_empty() && key.len() <= 4096 && !key.contains(['\r', '\n'])
    }) && values.iter().all(|(name, _)| name == "api_key");
    if !valid {
        set_error(error, "22023", "OpenAI connection requires exactly one valid api_key");
        return -1;
    }
    0
}

extern "C" fn unsupported_open(_relation: *const ProviderRelation, _handle: *mut *mut c_void, error: *mut ErrorBuffer) -> i32 {
    set_error(error, "0A000", "OpenAI is not a foreign-data scan provider");
    -1
}

extern "C" fn unsupported_next(_handle: *mut c_void, _max_rows: usize, _batch: *mut ProviderBatch, error: *mut ErrorBuffer) -> i32 {
    set_error(error, "0A000", "OpenAI is not a foreign-data scan provider");
    -1
}

extern "C" fn close(_handle: *mut c_void) {}

extern "C" fn invoke(
    request: *const ProviderInvokeRequest,
    output: *mut Buffer,
    error: *mut ErrorBuffer,
) -> i32 {
    let Some(request) = (!request.is_null()).then(|| unsafe { &*request }) else {
        set_error(error, "XX000", "OpenAI invocation request is invalid");
        return -1;
    };
    let operation = provider_buffer_string(&request.operation);
    if operation != "responses" {
        set_error(error, "0A000", "OpenAI operation is not supported");
        return -1;
    }
    let options = provider_options(request.options, request.option_count);
    let Some(api_key) = option(&options, "api_key").filter(|value| !value.is_empty()) else {
        set_error(error, "08000", "OpenAI API key is unavailable");
        return -1;
    };
    let body = provider_buffer_string(&request.request);
    match post_responses(&api_key, &body) {
        Ok(bytes) => OUTPUT.with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.clear();
            slot.extend_from_slice(&bytes);
            if output.is_null() {
                set_error(error, "XX000", "OpenAI invocation has no output buffer");
                return -1;
            }
            unsafe { *output = Buffer { ptr: slot.as_ptr(), len: slot.len() }; }
            0
        }),
        Err((sqlstate, message)) => {
            set_error(error, sqlstate, &message);
            -1
        }
    }
}

fn read_text(value: &Value) -> Result<String> {
    String::decode(value)
}

unsafe extern "C" fn complete(
    args: *const Value,
    nargs: usize,
    result: *mut Value,
    error: *mut ErrorBuffer,
    _state: *mut c_void,
) -> i32 {
    let outcome = catch_function(|| {
        if args.is_null() || nargs != 4 {
            return Err(Error::new("22023", "openai.complete expects four arguments"));
        }
        let values = unsafe { std::slice::from_raw_parts(args, nargs) };
        let connection = read_text(&values[0])?;
        let model = read_text(&values[1])?;
        let instructions = read_text(&values[2])?;
        let input = read_text(&values[3])?;
        if model.trim().is_empty() || model.len() > 256 {
            return Err(Error::new("22023", "OpenAI model name is empty or too long"));
        }
        if instructions.len() > MAX_PROMPT_BYTES || input.len() > MAX_PROMPT_BYTES {
            return Err(Error::new("54000", "OpenAI prompt exceeds the 64 KiB limit"));
        }
        let service = EXTERNAL_SERVICE.load(Ordering::Acquire) as *const ExternalInvokeService;
        if service.is_null() {
            return Err(Error::new("0A000", "OpenAI host service is unavailable"));
        }
        let body = json!({"model": model, "instructions": instructions, "input": input}).to_string();
        let mut response = Buffer { ptr: std::ptr::null(), len: 0 };
        let mut native_error = ErrorBuffer { sqlstate: [0; 6], message: [0; 512] };
        let request = ExternalInvokeRequest {
            connection: buffer_from_str(&connection),
            provider: buffer_from_str("openai"),
            operation: buffer_from_str("responses"),
            request: buffer_from_str(&body),
        };
        let status = unsafe { invoke_external(service, &request, &mut response, &mut native_error) };
        if status != 0 {
            let sqlstate = c_array(&native_error.sqlstate);
            let message = c_array(&native_error.message);
            return Err(Error::new(&sqlstate, &message));
        }
        if response.ptr.is_null() && response.len != 0 {
            return Err(Error::new("XX000", "OpenAI returned an invalid response buffer"));
        }
        let bytes = if response.len == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(response.ptr, response.len) }.to_vec() };
        let response: Json = serde_json::from_slice(&bytes).map_err(|_| Error::new("58000", "OpenAI returned invalid JSON"))?;
        let text = extract_text(&response)?;
        let envelope = json!({
            "id": response.get("id").cloned().unwrap_or(Json::Null),
            "model": response.get("model").cloned().unwrap_or(Json::String(model)),
            "text": text,
            "usage": response.get("usage").cloned().unwrap_or(Json::Null),
        });
        let bytes = envelope.to_string().into_bytes();
        if result.is_null() { return Err(Error::new("XX000", "openai.complete has no result")); }
        OUTPUT.with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.clear();
            slot.extend_from_slice(&bytes);
            unsafe { *result = Value { tag: DOC, type_oid: 3802, value: ValueUnion { buffer: Buffer { ptr: slot.as_ptr(), len: slot.len() } } }; }
        });
        Ok(())
    });
    match outcome { Ok(()) => 0, Err(value) => { write_error(error, &value); -1 } }
}

fn extract_text(response: &Json) -> Result<String> {
    let output = response.get("output").and_then(Json::as_array)
        .ok_or_else(|| Error::new("58000", "OpenAI response has no output array"))?;
    let mut text = String::new();
    for item in output {
        if let Some(contents) = item.get("content").and_then(Json::as_array) {
            for content in contents {
                if content.get("type").and_then(Json::as_str) == Some("output_text")
                    && let Some(part) = content.get("text").and_then(Json::as_str) {
                    if !text.is_empty() { text.push('\n'); }
                    text.push_str(part);
                }
            }
        }
    }
    if text.is_empty() { return Err(Error::new("58000", "OpenAI response did not contain generated text")); }
    Ok(text)
}

fn buffer_from_str(value: &str) -> Buffer { Buffer { ptr: value.as_ptr(), len: value.len() } }

fn c_array<const N: usize>(bytes: &[c_char; N]) -> String {
    let len = bytes.iter().position(|byte| *byte == 0).unwrap_or(N);
    bytes[..len].iter().map(|byte| *byte as u8 as char).collect()
}

fn post_responses(api_key: &str, body: &str) -> std::result::Result<Vec<u8>, (&'static str, String)> {
    let addresses: Vec<SocketAddr> = (API_HOST, 443).to_socket_addrs()
        .map_err(|_| ("08000", "could not resolve OpenAI API host".to_owned()))?.collect();
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let socket = addresses.iter().find_map(|address| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        (!remaining.is_zero()).then(|| TcpStream::connect_timeout(address, remaining.min(Duration::from_secs(5))).ok()).flatten()
    }).ok_or(("08000", "could not connect to OpenAI API".to_owned()))?;
    socket.set_read_timeout(Some(Duration::from_millis(200))).map_err(|_| ("08000", "could not configure OpenAI connection".to_owned()))?;
    socket.set_write_timeout(Some(Duration::from_secs(5))).map_err(|_| ("08000", "could not configure OpenAI connection".to_owned()))?;
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let server_name = ServerName::try_from(API_HOST.to_owned()).map_err(|_| ("08000", "invalid OpenAI API host".to_owned()))?;
    let connection = ClientConnection::new(Arc::new(config), server_name).map_err(|_| ("08000", "could not initialize OpenAI TLS".to_owned()))?;
    let mut stream = StreamOwned::new(connection, socket);
    write!(stream, "POST {API_PATH} HTTP/1.1\r\nHost: {API_HOST}\r\nAuthorization: Bearer {api_key}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        .map_err(|_| ("08000", "failed to send OpenAI request".to_owned()))?;
    let mut response = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        if Instant::now() >= deadline { return Err(("57014", "OpenAI request timed out".to_owned())); }
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(length) => {
                if response.len().saturating_add(length) > MAX_RESPONSE_BYTES + 16 * 1024 { return Err(("54000", "OpenAI response exceeds the 1 MiB limit".to_owned())); }
                response.extend_from_slice(&buffer[..length]);
            }
            Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => return Err(("08000", "failed reading OpenAI response".to_owned())),
        }
    }
    parse_http_response(&response)
}

fn parse_http_response(bytes: &[u8]) -> std::result::Result<Vec<u8>, (&'static str, String)> {
    let boundary = bytes.windows(4).position(|part| part == b"\r\n\r\n")
        .ok_or(("58000", "invalid OpenAI HTTP response".to_owned()))?;
    let header = std::str::from_utf8(&bytes[..boundary]).map_err(|_| ("58000", "invalid OpenAI HTTP headers".to_owned()))?;
    let status = header.lines().next().and_then(|line| line.split_ascii_whitespace().nth(1)).and_then(|value| value.parse::<u16>().ok())
        .ok_or(("58000", "invalid OpenAI HTTP status".to_owned()))?;
    let body = bytes[boundary + 4..].to_vec();
    if body.len() > MAX_RESPONSE_BYTES { return Err(("54000", "OpenAI response exceeds the 1 MiB limit".to_owned())); }
    match status {
        200..=299 => Ok(body),
        401 | 403 => Err(("28000", "OpenAI authentication failed".to_owned())),
        429 => Err(("53300", "OpenAI rate limit exceeded".to_owned())),
        _ => Err(("08000", format!("OpenAI returned HTTP status {status}"))),
    }
}

static ARG_TYPES: [u32; 4] = [TEXT, TEXT, TEXT, TEXT];
struct NamePointers([*const c_char; 4]);
unsafe impl Sync for NamePointers {}
static NAMES: NamePointers = NamePointers([b"text\0".as_ptr().cast(), b"text\0".as_ptr().cast(), b"text\0".as_ptr().cast(), b"text\0".as_ptr().cast()]);
static COMPLETE_DEF: FunctionDefinition = FunctionDefinition {
    size: std::mem::size_of::<FunctionDefinition>() as u32, name: COMPLETE_NAME.as_ptr().cast(), name_len: 8,
    arg_count: 4, arg_types: ARG_TYPES.as_ptr(), return_type: 3802, flags: 0, call: complete, state: std::ptr::null_mut(),
    arg_type_names: NAMES.0.as_ptr(), return_type_name: std::ptr::null(),
};

mod openai_provider {
    use super::*;
    pub static DEFINITION: ProviderDefinition = ProviderDefinition {
        size: std::mem::size_of::<ProviderDefinition>() as u32, name: OPENAI_PROVIDER.as_ptr().cast(), name_len: 6,
        validate_connection: Some(validate_connection), validate_server: None, validate_table: None,
        open: Some(unsupported_open), next_batch: Some(unsupported_next), close: Some(close),
        open_export: None, write_export: None, progress: None, finish_export: None, invoke: Some(invoke),
    };
}

#[unsafe(no_mangle)]
pub extern "C" fn amphi_abi_version() -> u32 { ABI_V1 }

#[unsafe(no_mangle)]
pub extern "C" fn amphi_extension_init(host: *const Host, loader: *mut Loader) -> i32 {
    if host.is_null() { return -1; }
    let service = unsafe { (*host).get_service.map(|get| get(b"amphi.external.invoke\0".as_ptr().cast(), 1)) };
    if let Some(service) = service.filter(|service| !service.is_null()) {
        EXTERNAL_SERVICE.store(service.cast_mut().cast(), Ordering::Release);
    }
    if register_functions(host, loader, &[COMPLETE_DEF]) != 0 { return -1; }
    register_providers(host, loader, &[&openai_provider::DEFINITION])
}
