use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use amphi_slm_protocol::{
    ModelReference, PROTOCOL_VERSION, REQUIRED_RUNTIME_CAPABILITIES, WorkerRequest, health_request,
    send_request,
};

#[test]
fn worker_answers_versioned_health_over_unix_socket() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let socket = std::env::temp_dir().join(format!("amphi-slm-worker-{nonce}.sock"));
    let worker = env!("CARGO_BIN_EXE_amphi-slm-worker");
    let mut child = Command::new(worker)
        .arg(&socket)
        .env("AMPHI_SLM_WORKER_BACKEND", "fixture")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("worker starts");
    let mut stream = loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) => panic!("worker socket failed: {error}"),
        }
    };
    let response =
        send_request(&mut stream, &health_request("integration-health")).expect("health response");
    assert_eq!(response.protocol, PROTOCOL_VERSION);
    assert!(response.ok);
    let result = response.result.expect("health result");
    let capabilities = result["capabilities"].as_array().expect("capabilities");
    for required in REQUIRED_RUNTIME_CAPABILITIES {
        assert!(capabilities.iter().any(|value| value == required));
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(socket);
}

#[test]
fn llama_cli_adapter_invokes_configured_engine_command() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("amphi-slm-engine-{nonce}"));
    std::fs::create_dir_all(&root).expect("model store creates");
    std::fs::write(root.join("model.gguf"), b"fixture artifact").expect("artifact writes");
    let socket = root.join("worker.sock");
    let worker = env!("CARGO_BIN_EXE_amphi-slm-worker");
    let mut child = Command::new(worker)
        .arg(&socket)
        .env("AMPHI_SLM_WORKER_BACKEND", "llama-cli")
        .env("AMPHI_SLM_ENGINE_COMMAND", "/bin/echo")
        .env("AMPHI_SLM_MODEL_STORE", &root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("worker starts");
    let connect = || loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) => panic!("worker socket failed: {error}"),
        }
    };
    let model = ModelReference {
        oid: 42,
        version: 1,
        artifact_uri: "model.gguf".into(),
        sha256: "not-used-by-worker-adapter-test".into(),
    };
    let load = WorkerRequest {
        protocol: PROTOCOL_VERSION,
        request_id: "load-engine-test".into(),
        operation: "load".into(),
        model: Some(model.clone()),
        payload: serde_json::json!({}),
    };
    let mut stream = connect();
    assert!(send_request(&mut stream, &load).expect("load response").ok);
    let generate = WorkerRequest {
        protocol: PROTOCOL_VERSION,
        request_id: "generate-engine-test".into(),
        operation: "generate".into(),
        model: Some(model),
        payload: serde_json::json!({"prompt": "hello adapter", "options": {"max_tokens": 8}}),
    };
    let mut stream = connect();
    let response = send_request(&mut stream, &generate).expect("generate response");
    assert!(response.ok, "engine error: {:?}", response.error);
    assert!(
        response.result.expect("engine result")["text"]
            .as_str()
            .expect("engine text")
            .contains("--no-display-prompt")
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(root);
}
