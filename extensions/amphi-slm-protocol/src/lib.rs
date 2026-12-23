//! Versioned, bounded protocol shared by `amphi_slm` and `amphi-slm-worker`.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
pub const REQUIRED_RUNTIME_CAPABILITIES: [&str; 4] = ["health", "load", "unload", "generate"];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelReference {
    pub oid: u32,
    pub version: u32,
    pub artifact_uri: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkerRequest {
    pub protocol: u32,
    pub request_id: String,
    pub operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelReference>,
    pub payload: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkerResponse {
    pub protocol: u32,
    pub request_id: String,
    pub ok: bool,
    pub result: Option<Value>,
    pub error: Option<WorkerError>,
}

pub fn health_request(request_id: impl Into<String>) -> WorkerRequest {
    WorkerRequest {
        protocol: PROTOCOL_VERSION,
        request_id: request_id.into(),
        operation: "health".into(),
        model: None,
        payload: serde_json::json!({}),
    }
}

pub fn write_frame(stream: &mut impl Write, payload: &[u8]) -> Result<(), String> {
    if payload.is_empty() || payload.len() > MAX_MESSAGE_BYTES {
        return Err("worker message exceeds the configured limit".into());
    }
    let length = u32::try_from(payload.len()).map_err(|_| "worker message is too large")?;
    stream
        .write_all(&length.to_be_bytes())
        .and_then(|_| stream.write_all(payload))
        .and_then(|_| stream.flush())
        .map_err(|error| format!("write worker frame: {error}"))
}

pub fn read_frame(stream: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut length = [0; 4];
    stream
        .read_exact(&mut length)
        .map_err(|error| format!("read worker frame length: {error}"))?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_MESSAGE_BYTES {
        return Err("worker frame length exceeds the configured limit".into());
    }
    let mut payload = vec![0; length];
    stream
        .read_exact(&mut payload)
        .map_err(|error| format!("read worker frame: {error}"))?;
    Ok(payload)
}

pub fn send_request(
    stream: &mut impl ReadWrite,
    request: &WorkerRequest,
) -> Result<WorkerResponse, String> {
    let encoded =
        serde_json::to_vec(request).map_err(|error| format!("encode request: {error}"))?;
    write_frame(stream, &encoded)?;
    let frame = read_frame(stream)?;
    serde_json::from_slice(&frame).map_err(|error| format!("decode worker response: {error}"))
}

pub trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip_is_length_prefixed_and_bounded() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, br#"{"ok":true}"#).expect("frame writes");
        assert_eq!(
            read_frame(&mut bytes.as_slice()).expect("frame reads"),
            br#"{"ok":true}"#
        );
        assert!(write_frame(&mut bytes, &vec![0; MAX_MESSAGE_BYTES + 1]).is_err());
    }

    #[test]
    fn health_request_uses_protocol_one() {
        let request = health_request("test");
        assert_eq!(request.protocol, PROTOCOL_VERSION);
        assert_eq!(request.operation, "health");
    }
}
