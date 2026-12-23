use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use amphi_slm_protocol::{
    PROTOCOL_VERSION, REQUIRED_RUNTIME_CAPABILITIES, health_request, send_request,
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
