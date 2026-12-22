//! Native GCS backup provider. Credentials are JSON containing an OAuth access token.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
// The provider ABI is an explicitly audited FFI boundary. The host guarantees the borrowed
// pointers for the duration of each callback; the unsafe blocks below only materialize those
// borrowed views.
#![allow(unsafe_code)]

use amphi_sdk::prelude::*;
use rustls::{pki_types::ServerName, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

const HOST: &str = "storage.googleapis.com";
const CHUNK: usize = 8 * 256 * 1024;

struct ExportState {
    bucket: String,
    object: String,
    token: String,
    path: PathBuf,
    writer: Option<File>,
    finished: bool,
}

fn option(values: &[(String, String)], name: &str) -> Option<String> {
    values.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
}

fn token(values: &[(String, String)]) -> Option<String> {
    let credentials = option(values, "credentials")?;
    let json: serde_json::Value = serde_json::from_str(&credentials).ok()?;
    json.get("access_token").and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty()).map(str::to_owned)
}

extern "C" fn validate_connection(ptr: *const ProviderOption, count: usize, error: *mut ErrorBuffer) -> i32 {
    let values = provider_options(ptr, count);
    if token(&values).is_none() {
        provider_set_error(error, "22023", "GCS credentials require JSON access_token");
        return -1;
    }
    0
}

extern "C" fn open(_relation: *const ProviderRelation, _handle: *mut *mut c_void, _error: *mut ErrorBuffer) -> i32 { -1 }
extern "C" fn next_batch(_handle: *mut c_void, _max_rows: usize, _batch: *mut ProviderBatch, _error: *mut ErrorBuffer) -> i32 { -1 }

extern "C" fn open_export(
    request: *const ProviderExportRequest,
    handle: *mut *mut c_void,
    error: *mut ErrorBuffer,
) -> i32 {
    let Some(request) = (if request.is_null() { None } else { Some(unsafe { &*request }) }) else {
        provider_set_error(error, "XX000", "GCS export request is invalid");
        return -1;
    };
    let values = provider_options(request.options, request.option_count);
    let Some(token) = token(&values) else {
        provider_set_error(error, "22023", "GCS credentials require JSON access_token");
        return -1;
    };
    let Some(bucket) = option(&values, "bucket") else {
        provider_set_error(error, "22023", "GCS SERVER requires bucket");
        return -1;
    };
    let target = provider_buffer_string(&request.target);
    let target = target.trim_matches('/');
    if bucket.is_empty() || bucket.contains('/') || target.is_empty() || target.split('/').any(|part| part == "..") {
        provider_set_error(error, "22023", "invalid GCS bucket or object");
        return -1;
    }
    let prefix = option(&values, "prefix").unwrap_or_default().trim_matches('/').to_owned();
    let object = if prefix.is_empty() { target.to_owned() } else { format!("{prefix}/{target}") };
    let path = std::env::temp_dir().join(format!("amphi-gcs-{}-{}.part", request.parent, request.relation));
    let Ok(writer) = File::create(&path) else {
        provider_set_error(error, "58030", "GCS temporary export file could not be created");
        return -1;
    };
    let state = provider_state_new(ExportState { bucket, object, token, path, writer: Some(writer), finished: false });
    if !provider_set_handle(handle, state) {
        provider_state_drop::<ExportState>(state);
        provider_set_error(error, "XX000", "GCS export handle is invalid");
        return -1;
    }
    0
}

extern "C" fn write_export(handle: *mut c_void, batch: *const ProviderBatch, error: *mut ErrorBuffer) -> i32 {
    let Some(state) = provider_state_mut::<ExportState>(handle) else {
        provider_set_error(error, "XX000", "GCS export handle is invalid"); return -1;
    };
    let Some(batch) = (if batch.is_null() { None } else { Some(unsafe { &*batch }) }) else {
        provider_set_error(error, "XX000", "GCS export batch is invalid"); return -1;
    };
    let Some(bytes) = (if batch.len == 0 { Some(Vec::new()) } else if batch.ptr.is_null() { None } else { Some(unsafe { std::slice::from_raw_parts(batch.ptr, batch.len) }.to_vec()) }) else {
        provider_set_error(error, "XX000", "GCS export batch buffer is invalid"); return -1;
    };
    let rows = match decode_batch(&bytes) {
        Ok(rows) => rows,
        Err(message) => { provider_set_error(error, "XX000", &message); return -1; }
    };
    let Some(writer) = state.writer.as_mut() else {
        provider_set_error(error, "55000", "GCS export writer is closed"); return -1;
    };
    for row in rows {
        if serde_json::to_writer(&mut *writer, &row).is_err() || writer.write_all(b"\n").is_err() {
            provider_set_error(error, "58030", "GCS export temporary write failed"); return -1;
        }
    }
    0
}

extern "C" fn progress(handle: *mut c_void, done: *mut u64, total: *mut u64, has_total: *mut u8) -> i32 {
    let Some(state) = provider_state_mut::<ExportState>(handle) else { return -1 };
    if done.is_null() || total.is_null() || has_total.is_null() { return -1 }
    let bytes = state.path.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    unsafe { *done = bytes; *total = 0; *has_total = 0; }
    0
}

extern "C" fn finish_export(handle: *mut c_void, error: *mut ErrorBuffer) -> i32 {
    let Some(state) = provider_state_mut::<ExportState>(handle) else {
        provider_set_error(error, "XX000", "GCS export handle is invalid"); return -1;
    };
    if state.finished { return 0; }
    let Some(writer) = state.writer.take() else {
        provider_set_error(error, "55000", "GCS export writer is closed"); return -1;
    };
    if writer.sync_all().is_err() { provider_set_error(error, "58030", "GCS export sync failed"); return -1; }
    drop(writer);
    let result = upload(state);
    if let Err(message) = result { provider_set_error(error, "08006", &message); return -1; }
    state.finished = true;
    let _ = fs::remove_file(&state.path);
    0
}

extern "C" fn close_export(handle: *mut c_void) { 
    if let Some(state) = provider_state_mut::<ExportState>(handle) { let _ = fs::remove_file(&state.path); }
    provider_state_drop::<ExportState>(handle);
}

fn upload(state: &ExportState) -> std::result::Result<(), String> {
    let mut file = File::open(&state.path).map_err(|error| error.to_string())?;
    let total = file.metadata().map_err(|error| error.to_string())?.len();
    let metadata = serde_json::json!({"name": state.object, "contentType": "application/x-ndjson"});
    let start = format!("/upload/storage/v1/b/{}/o?uploadType=resumable&ifGenerationMatch=0&name={}", escape(&state.bucket), escape(&state.object));
    let response = request("POST", &start, &state.token, serde_json::to_vec(&metadata).unwrap_or_default(), &["Content-Type: application/json", "X-Upload-Content-Type: application/x-ndjson"])?;
    if response.status == 412 { return Ok(()); }
    if response.status / 100 != 2 { return Err(format!("GCS initiation returned {}", response.status)); }
    let location = response.headers.iter().find_map(|(name, value)| name.eq_ignore_ascii_case("location").then(|| value.clone())).ok_or_else(|| "GCS initiation did not return Location".to_owned())?;
    let mut offset = 0_u64;
    let mut buffer = vec![0_u8; CHUNK];
    if total == 0 { request("PUT", &location, &state.token, Vec::new(), &["Content-Type: application/x-ndjson", "Content-Range: bytes */0"])?; return Ok(()); }
    while offset < total {
        let length = ((total - offset).min(CHUNK as u64)) as usize;
        file.read_exact(&mut buffer[..length]).map_err(|error| error.to_string())?;
        let end = offset + length as u64 - 1;
        let response = request("PUT", &location, &state.token, buffer[..length].to_vec(), &["Content-Type: application/x-ndjson", &format!("Content-Range: bytes {offset}-{end}/{total}")])?;
        if response.status == 412 { return Ok(()); }
        if end + 1 == total { if response.status / 100 != 2 { return Err(format!("GCS upload returned {}", response.status)); } }
        else if response.status != 308 { return Err(format!("GCS resumable chunk returned {}", response.status)); }
        offset = end + 1;
    }
    Ok(())
}

struct Response { status: u16, headers: Vec<(String, String)> }

fn request<T: AsRef<str>>(method: &str, url: &str, token: &str, body: Vec<u8>, headers: &[T]) -> std::result::Result<Response, String> {
    let path = url.split_once("://").and_then(|(_, rest)| rest.split_once('/').map(|(_, path)| format!("/{path}"))).unwrap_or_else(|| url.to_owned());
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let name = ServerName::try_from(HOST.to_owned()).map_err(|error| error.to_string())?;
    let connection = ClientConnection::new(Arc::new(config), name).map_err(|error| error.to_string())?;
    let socket = TcpStream::connect((HOST, 443)).map_err(|error| error.to_string())?;
    let mut stream = StreamOwned::new(connection, socket);
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: {HOST}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len()).map_err(|error| error.to_string())?;
    for header in headers { write!(stream, "{}\r\n", header.as_ref()).map_err(|error| error.to_string())?; }
    stream.write_all(b"\r\n").and_then(|_| stream.write_all(&body)).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    match stream.read_to_end(&mut bytes) { Ok(_) => {}, Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {}, Err(error) => return Err(error.to_string()) }
    let end = bytes.windows(4).position(|part| part == b"\r\n\r\n").ok_or_else(|| "invalid GCS HTTP response".to_owned())?;
    let text = std::str::from_utf8(&bytes[..end]).map_err(|_| "invalid GCS headers".to_owned())?;
    let mut lines = text.lines();
    let status = lines.next().and_then(|line| line.split_whitespace().nth(1)).and_then(|value| value.parse().ok()).ok_or_else(|| "missing GCS status".to_owned())?;
    let headers = lines.filter_map(|line| line.split_once(':').map(|(name, value)| (name.to_owned(), value.trim().to_owned()))).collect();
    Ok(Response { status, headers })
}

fn escape(value: &str) -> String { value.bytes().fold(String::new(), |mut output, byte| { if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') { output.push(byte as char); } else { output.push_str(&format!("%{byte:02X}")); } output }) }

fn decode_batch(bytes: &[u8]) -> std::result::Result<Vec<Vec<serde_json::Value>>, String> {
    let mut cursor = 0usize;
    let rows = read_u32(bytes, &mut cursor)? as usize;
    let mut output = Vec::with_capacity(rows);
    for _ in 0..rows {
        let columns = read_u32(bytes, &mut cursor)? as usize;
        let mut row = Vec::with_capacity(columns);
        for _ in 0..columns { row.push(decode_value(bytes, &mut cursor)?); }
        output.push(row);
    }
    if cursor != bytes.len() { return Err("GCS export batch has trailing bytes".into()); }
    Ok(output)
}

fn read_u32(bytes: &[u8], cursor: &mut usize) -> std::result::Result<u32, String> { let end = cursor.checked_add(4).ok_or("batch overflow")?; let part = bytes.get(*cursor..end).ok_or("truncated provider batch")?; *cursor = end; Ok(u32::from_be_bytes(part.try_into().map_err(|_| "invalid provider batch")?)) }
fn read_bytes(bytes: &[u8], cursor: &mut usize) -> std::result::Result<Vec<u8>, String> { let len = read_u32(bytes, cursor)? as usize; let end = cursor.checked_add(len).ok_or("batch overflow")?; let value = bytes.get(*cursor..end).ok_or("truncated provider value")?.to_vec(); *cursor = end; Ok(value) }
fn decode_value(bytes: &[u8], cursor: &mut usize) -> std::result::Result<serde_json::Value, String> {
    let tag = *bytes.get(*cursor).ok_or("truncated provider value")?; *cursor += 1;
    match tag { 0 => Ok(serde_json::Value::Null), 1 => Ok((bytes.get(*cursor).ok_or("truncated bool")? != &0).into()),
        2 => Ok(i16::from_be_bytes(bytes.get(*cursor..*cursor+2).ok_or("truncated int2")?.try_into().map_err(|_| "invalid int2")?).into()),
        3 => Ok(i32::from_be_bytes(bytes.get(*cursor..*cursor+4).ok_or("truncated int4")?.try_into().map_err(|_| "invalid int4")?).into()),
        4 => Ok(i64::from_be_bytes(bytes.get(*cursor..*cursor+8).ok_or("truncated int8")?.try_into().map_err(|_| "invalid int8")?).into()),
        5 => Ok(f64::from_bits(u64::from_be_bytes(bytes.get(*cursor..*cursor+8).ok_or("truncated float8")?.try_into().map_err(|_| "invalid float8")?)).into()),
        6 => Ok(String::from_utf8(read_bytes(bytes, cursor)?).map_err(|_| "invalid text")?.into()),
        7 => Ok(read_bytes(bytes, cursor)?.into_iter().map(serde_json::Value::from).collect::<Vec<_>>().into()),
        8 => {
            let value = read_bytes(bytes, cursor)?;
            if value.len() != 16 { return Err("invalid UUID".into()); }
            Ok(value.iter().map(|byte| format!("{byte:02x}")).collect::<String>().into())
        }
        9 | 10 => { let value = String::from_utf8(read_bytes(bytes, cursor)?).map_err(|_| "invalid provider text")?; Ok(serde_json::from_str(&value).unwrap_or(value.into())) }
        _ => Err("unknown provider value tag".into()) }
}

mod gcp_provider {
    use super::*;
    pub static NAME: &[u8] = b"gcp\0";
    pub static DEFINITION: ProviderDefinition = ProviderDefinition {
        size: std::mem::size_of::<ProviderDefinition>() as u32, name: NAME.as_ptr().cast(), name_len: 3,
        validate_connection: Some(validate_connection), validate_server: None, validate_table: None,
        open: Some(open), next_batch: Some(next_batch), close: Some(close_export), open_export: Some(open_export),
        write_export: Some(write_export), progress: Some(progress), finish_export: Some(finish_export),
        invoke: None,
    };
}

amphi_extension!(functions = [], providers = [gcp_provider]);
