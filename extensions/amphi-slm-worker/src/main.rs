#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::thread;

use amphi_slm_protocol::{
    MAX_MESSAGE_BYTES, ModelReference, PROTOCOL_VERSION, WorkerError, WorkerRequest,
    WorkerResponse, read_frame, write_frame,
};
use serde_json::json;

const CAPABILITIES: [&str; 4] = ["health", "load", "unload", "generate"];

fn response(request: &WorkerRequest, result: Option<serde_json::Value>) -> WorkerResponse {
    WorkerResponse {
        protocol: PROTOCOL_VERSION,
        request_id: request.request_id.clone(),
        ok: true,
        result,
        error: None,
    }
}

fn failure(request: &WorkerRequest, code: &str, message: &str, retryable: bool) -> WorkerResponse {
    WorkerResponse {
        protocol: PROTOCOL_VERSION,
        request_id: request.request_id.clone(),
        ok: false,
        result: None,
        error: Some(WorkerError {
            code: code.into(),
            message: message.into(),
            retryable,
        }),
    }
}

fn model_key(model: Option<&ModelReference>) -> Option<String> {
    model.map(|model| format!("{}:{}", model.oid, model.version))
}

fn handle(request: WorkerRequest, loaded: &Mutex<BTreeSet<String>>) -> WorkerResponse {
    if request.protocol != PROTOCOL_VERSION {
        return failure(
            &request,
            "PROTOCOL_MISMATCH",
            "unsupported worker protocol",
            false,
        );
    }
    match request.operation.as_str() {
        "health" => response(
            &request,
            Some(json!({
                "protocol": PROTOCOL_VERSION,
                "capabilities": CAPABILITIES,
                "max_message_bytes": MAX_MESSAGE_BYTES,
                "worker": "amphi-slm-worker-fixture"
            })),
        ),
        "load" => {
            let Some(key) = model_key(request.model.as_ref()) else {
                return failure(&request, "INVALID_REQUEST", "load requires a model", false);
            };
            loaded.lock().map_or_else(
                |_| {
                    failure(
                        &request,
                        "WORKER_STATE",
                        "worker state is unavailable",
                        true,
                    )
                },
                |mut models| {
                    models.insert(key.clone());
                    response(&request, Some(json!({"loaded": key})))
                },
            )
        }
        "unload" => {
            let Some(key) = model_key(request.model.as_ref()) else {
                return failure(
                    &request,
                    "INVALID_REQUEST",
                    "unload requires a model",
                    false,
                );
            };
            loaded.lock().map_or_else(
                |_| {
                    failure(
                        &request,
                        "WORKER_STATE",
                        "worker state is unavailable",
                        true,
                    )
                },
                |mut models| {
                    models.remove(&key);
                    response(&request, Some(json!({"unloaded": key})))
                },
            )
        }
        "generate" => {
            let Some(prompt) = request
                .payload
                .get("prompt")
                .and_then(serde_json::Value::as_str)
            else {
                return failure(
                    &request,
                    "INVALID_REQUEST",
                    "generate requires payload.prompt",
                    false,
                );
            };
            response(
                &request,
                Some(json!({
                    "text": format!("fixture response: {prompt}"),
                    "input_tokens": prompt.split_whitespace().count(),
                    "output_tokens": 0
                })),
            )
        }
        _ => failure(
            &request,
            "UNKNOWN_OPERATION",
            "unsupported operation",
            false,
        ),
    }
}

fn serve(mut stream: UnixStream, loaded: Arc<Mutex<BTreeSet<String>>>) {
    let Ok(frame) = read_frame(&mut stream) else {
        return;
    };
    let response = match serde_json::from_slice::<WorkerRequest>(&frame) {
        Ok(request) => handle(request, &loaded),
        Err(error) => WorkerResponse {
            protocol: PROTOCOL_VERSION,
            request_id: String::new(),
            ok: false,
            result: None,
            error: Some(WorkerError {
                code: "INVALID_JSON".into(),
                message: format!("invalid worker request: {error}"),
                retryable: false,
            }),
        },
    };
    if let Ok(encoded) = serde_json::to_vec(&response) {
        let _ = write_frame(&mut stream, &encoded);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let socket = env::args()
        .nth(1)
        .ok_or("usage: amphi-slm-worker <absolute-unix-socket>")?;
    if !socket.starts_with('/') {
        return Err("worker socket must be an absolute path".into());
    }
    if let Ok(metadata) = fs::metadata(&socket) {
        if !metadata.file_type().is_socket() {
            return Err(format!("refusing to replace non-socket path {socket}").into());
        }
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    let loaded = Arc::new(Mutex::new(BTreeSet::new()));
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let loaded = Arc::clone(&loaded);
                thread::spawn(move || serve(stream, loaded));
            }
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "worker accept error: {error}");
            }
        }
    }
    Ok(())
}
