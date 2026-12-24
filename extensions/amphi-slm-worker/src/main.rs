#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use amphi_slm_protocol::{
    MAX_MESSAGE_BYTES, ModelReference, PROTOCOL_VERSION, WorkerError, WorkerRequest,
    WorkerResponse, read_frame, write_frame,
};
use serde_json::json;

const BASE_CAPABILITIES: [&str; 4] = ["health", "load", "unload", "generate"];

#[derive(Clone, Debug)]
enum Backend {
    Fixture,
    LlamaCli { command: String },
}

#[derive(Clone, Debug)]
struct WorkerConfig {
    backend: Backend,
    model_store: Option<PathBuf>,
    embedding_command: Option<String>,
}

impl WorkerConfig {
    fn from_env() -> Result<Self, String> {
        let backend = env::var("AMPHI_SLM_WORKER_BACKEND").unwrap_or_else(|_| "llama-cli".into());
        match backend.as_str() {
            "fixture" => Ok(Self {
                backend: Backend::Fixture,
                model_store: None,
                embedding_command: env::var("AMPHI_SLM_EMBEDDING_COMMAND").ok(),
            }),
            "llama-cli" => {
                let command =
                    env::var("AMPHI_SLM_ENGINE_COMMAND").unwrap_or_else(|_| "llama-cli".into());
                let store = env::var("AMPHI_SLM_MODEL_STORE").map_err(|_| {
                    "AMPHI_SLM_MODEL_STORE is required for the llama-cli backend".to_owned()
                })?;
                let store = PathBuf::from(store);
                if !store.is_absolute() {
                    return Err("AMPHI_SLM_MODEL_STORE must be an absolute path".into());
                }
                if !store.is_dir() {
                    return Err("AMPHI_SLM_MODEL_STORE must be an existing directory".into());
                }
                Ok(Self {
                    backend: Backend::LlamaCli { command },
                    model_store: Some(store),
                    embedding_command: env::var("AMPHI_SLM_EMBEDDING_COMMAND").ok(),
                })
            }
            _ => Err(format!("unsupported AMPHI_SLM_WORKER_BACKEND: {backend}")),
        }
    }

    fn backend_name(&self) -> &'static str {
        match self.backend {
            Backend::Fixture => "fixture",
            Backend::LlamaCli { .. } => "llama-cli",
        }
    }

    fn capabilities(&self) -> Vec<&'static str> {
        let mut capabilities = BASE_CAPABILITIES.to_vec();
        if self.embedding_command.is_some() {
            capabilities.push("embed");
        }
        capabilities
    }
}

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

fn artifact_path(config: &WorkerConfig, model: &ModelReference) -> Result<PathBuf, String> {
    let root = config
        .model_store
        .as_ref()
        .ok_or_else(|| "model store is unavailable for this backend".to_owned())?;
    let uri = Path::new(&model.artifact_uri);
    if model.artifact_uri.is_empty()
        || model.artifact_uri.len() > 1024
        || uri
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("model artifact must be a relative path without . or .. components".into());
    }
    let artifact = fs::canonicalize(root.join(uri))
        .map_err(|error| format!("model artifact is unavailable: {error}"))?;
    if !artifact.starts_with(root) {
        return Err("model artifact escapes the configured model store".into());
    }
    if !fs::metadata(&artifact)
        .map_err(|error| format!("model artifact cannot be read: {error}"))?
        .is_file()
    {
        return Err("model artifact must be a regular file".into());
    }
    Ok(artifact)
}

fn generate_with_llama_cli(
    config: &WorkerConfig,
    model: &ModelReference,
    prompt: &str,
    options: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Backend::LlamaCli { command } = &config.backend else {
        return Err("llama-cli backend is not selected".into());
    };
    let artifact = artifact_path(config, model)?;
    let max_tokens = options
        .get("max_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(256)
        .min(16_384);
    let temperature = options
        .get("temperature")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.2);
    let system_prompt = options
        .get("system_prompt")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("You are a helpful assistant. Answer the user's request directly. Do not change the subject or invent a different question.");
    let output = Command::new(command)
        .arg("-m")
        .arg(&artifact)
        .arg("-sys")
        .arg(system_prompt)
        .arg("-p")
        .arg(prompt)
        .arg("-n")
        .arg(max_tokens.to_string())
        .arg("--temp")
        .arg(temperature.to_string())
        .arg("--no-display-prompt")
        .arg("--simple-io")
        .arg("--single-turn")
        .arg("--no-show-timings")
        .output()
        .map_err(|error| format!("could not start llama-cli: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "llama-cli failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let raw_text = String::from_utf8(output.stdout)
        .map_err(|_| "llama-cli returned invalid UTF-8".to_owned())?
        .to_owned();
    let text = clean_engine_output(&raw_text, prompt);
    Ok(json!({
        "text": text,
        "input_tokens": prompt.split_whitespace().count(),
        "output_tokens": text.split_whitespace().count()
    }))
}

fn clean_engine_output(raw: &str, prompt: &str) -> String {
    let generated = raw
        .rfind(prompt)
        .map(|position| &raw[position + prompt.len()..])
        .unwrap_or(raw);
    generated
        .split_once("\nExiting...")
        .map_or(generated, |(text, _)| text)
        .trim()
        .to_owned()
}

fn embed_with_command(config: &WorkerConfig, texts: &[String]) -> Result<serde_json::Value, String> {
    let command = config
        .embedding_command
        .as_ref()
        .ok_or_else(|| "AMPHI_SLM_EMBEDDING_COMMAND is not configured".to_owned())?;
    if texts.is_empty() || texts.len() > 1024 {
        return Err("embed accepts between 1 and 1024 texts".into());
    }
    if texts.iter().any(|text| text.len() > 64 * 1024) {
        return Err("embed text exceeds the 64 KiB limit".into());
    }
    let input = serde_json::to_vec(&json!({"texts": texts}))
        .map_err(|error| format!("encode embed request: {error}"))?;
    let mut child = Command::new(command)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start embedding command: {error}"))?;
    child
        .stdin
        .take()
        .ok_or_else(|| "embedding command has no stdin".to_owned())?
        .write_all(&input)
        .map_err(|error| format!("write embedding request: {error}"))?;
    let output = child
        .wait_with_output()
        .map_err(|error| format!("wait for embedding command: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "embedding command failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("embedding command returned invalid JSON: {error}"))?;
    let vectors = result
        .get("vectors")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "embedding response must contain vectors".to_owned())?;
    if vectors.len() != texts.len() || vectors.is_empty() {
        return Err("embedding response vector count does not match text count".into());
    }
    let dimension = vectors[0]
        .as_array()
        .map_or(0, Vec::len);
    if !(1..=4096).contains(&dimension) {
        return Err("embedding dimension must be between 1 and 4096".into());
    }
    for vector in vectors {
        let values = vector
            .as_array()
            .ok_or_else(|| "embedding vector must be an array".to_owned())?;
        if values.len() != dimension
            || values.iter().any(|value| !value.as_f64().is_some_and(f64::is_finite))
        {
            return Err("embedding vectors must have one finite, consistent dimension".into());
        }
    }
    Ok(json!({"vectors": vectors}))
}

fn handle(
    request: WorkerRequest,
    loaded: &Mutex<BTreeSet<String>>,
    config: &WorkerConfig,
) -> WorkerResponse {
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
                "capabilities": config.capabilities(),
                "max_message_bytes": MAX_MESSAGE_BYTES,
                "worker": "amphi-slm-worker",
                "backend": config.backend_name()
            })),
        ),
        "load" => {
            let Some(key) = model_key(request.model.as_ref()) else {
                return failure(&request, "INVALID_REQUEST", "load requires a model", false);
            };
            if let Backend::LlamaCli { .. } = config.backend {
                let Some(model) = request.model.as_ref() else {
                    unreachable!()
                };
                if let Err(error) = artifact_path(config, model) {
                    return failure(&request, "MODEL_UNAVAILABLE", &error, false);
                }
            }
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
            let Some(model) = request.model.as_ref() else {
                return failure(
                    &request,
                    "INVALID_REQUEST",
                    "generate requires a model",
                    false,
                );
            };
            let result = match &config.backend {
                Backend::Fixture => Ok(json!({
                    "text": format!("fixture response: {prompt}"),
                    "input_tokens": prompt.split_whitespace().count(),
                    "output_tokens": 0
                })),
                Backend::LlamaCli { .. } => generate_with_llama_cli(
                    config,
                    model,
                    prompt,
                    request.payload.get("options").unwrap_or(&json!({})),
                ),
            };
            match result {
                Ok(result) => response(&request, Some(result)),
                Err(error) => failure(&request, "ENGINE_ERROR", &error, true),
            }
        }
        "embed" => {
            let Some(values) = request
                .payload
                .get("texts")
                .and_then(serde_json::Value::as_array)
            else {
                return failure(&request, "INVALID_REQUEST", "embed requires payload.texts", false);
            };
            let Some(texts) = values
                .iter()
                .map(serde_json::Value::as_str)
                .collect::<Option<Vec<_>>>()
                .map(|texts| texts.into_iter().map(str::to_owned).collect::<Vec<_>>())
            else {
                return failure(&request, "INVALID_REQUEST", "embed texts must be strings", false);
            };
            match embed_with_command(config, &texts) {
                Ok(result) => response(&request, Some(result)),
                Err(error) => failure(&request, "EMBEDDING_ERROR", &error, false),
            }
        }
        _ => failure(
            &request,
            "UNKNOWN_OPERATION",
            "unsupported operation",
            false,
        ),
    }
}

fn serve(mut stream: UnixStream, loaded: Arc<Mutex<BTreeSet<String>>>, config: WorkerConfig) {
    let Ok(frame) = read_frame(&mut stream) else {
        return;
    };
    let response = match serde_json::from_slice::<WorkerRequest>(&frame) {
        Ok(request) => handle(request, &loaded, &config),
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
    let config = WorkerConfig::from_env()?;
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
                let config = config.clone();
                thread::spawn(move || serve(stream, loaded, config));
            }
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "worker accept error: {error}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::clean_engine_output;

    #[test]
    fn clean_engine_output_removes_cli_banner_and_exit_marker() {
        let output = "banner\n> hello prompt\nreal answer\n\nExiting...\n";
        assert_eq!(clean_engine_output(output, "hello prompt"), "real answer");
    }

    #[test]
    fn clean_engine_output_accepts_plain_engine_text() {
        assert_eq!(
            clean_engine_output(" plain answer \n", "missing"),
            "plain answer"
        );
    }
}
