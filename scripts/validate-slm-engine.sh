#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
package_dir=${1:-"$repo_root/build/amphi-slm-package"}
model_store=${AMPHI_SLM_MODEL_STORE:?set AMPHI_SLM_MODEL_STORE to the model directory}
engine_command=${AMPHI_SLM_ENGINE_COMMAND:?set AMPHI_SLM_ENGINE_COMMAND to llama-cli}

worker="$package_dir/bin/amphi-slm-worker"
model="$model_store/model.gguf"
manifest="${model}.manifest.json"
[[ -x "$worker" ]] || { echo "missing packaged worker: $worker" >&2; exit 1; }
[[ -f "$model" ]] || { echo "missing model: $model" >&2; exit 1; }
[[ -f "$manifest" ]] || { echo "missing model manifest: $manifest" >&2; exit 1; }
if [[ "$engine_command" == */* ]]; then
    [[ -x "$engine_command" ]] || { echo "engine is not executable: $engine_command" >&2; exit 1; }
else
    command -v "$engine_command" >/dev/null || { echo "engine is not on PATH: $engine_command" >&2; exit 1; }
fi

scratch=$(mktemp -d "${TMPDIR:-/tmp}/amphi-slm-real.XXXXXX")
socket="$scratch/worker.sock"
cleanup() {
    if [[ -n "${worker_pid:-}" ]]; then
        kill "$worker_pid" 2>/dev/null || true
        wait "$worker_pid" 2>/dev/null || true
    fi
    rm -rf "$scratch"
}
trap cleanup EXIT

AMPHI_SLM_WORKER_BACKEND=llama-cli \
AMPHI_SLM_ENGINE_COMMAND="$engine_command" \
AMPHI_SLM_MODEL_STORE="$model_store" \
"$worker" "$socket" >/dev/null 2>&1 &
worker_pid=$!

python3 - "$socket" "$manifest" <<'PY'
import json
import socket
import struct
import sys
import time

socket_path, manifest_path = sys.argv[1:]
with open(manifest_path, encoding="utf-8") as file:
    manifest = json.load(file)

def request(payload):
    deadline = time.monotonic() + 5
    while True:
        try:
            stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            stream.connect(socket_path)
            break
        except FileNotFoundError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.02)
    with stream:
        encoded = json.dumps(payload).encode()
        stream.sendall(struct.pack(">I", len(encoded)) + encoded)
        length = struct.unpack(">I", stream.recv(4))[0]
        data = b""
        while len(data) < length:
            data += stream.recv(length - len(data))
        return json.loads(data)

model = {"oid": 1, "version": 1, "artifact_uri": "model.gguf", "sha256": manifest["sha256"]}
loaded = request({"protocol": 1, "request_id": "real-load", "operation": "load", "model": model, "payload": {}})
if not loaded.get("ok"):
    raise SystemExit(f"load failed: {loaded}")
result = request({
    "protocol": 1,
    "request_id": "real-generate",
    "operation": "generate",
    "model": model,
    "payload": {"prompt": "Reply with exactly: amphi slm real engine ok", "options": {"max_tokens": 32, "temperature": 0.0}},
})
if not result.get("ok"):
    raise SystemExit(f"generate failed: {result}")
text = result.get("result", {}).get("text", "").strip()
if not text:
    raise SystemExit(f"engine returned empty text: {result}")
print(json.dumps({"ok": True, "text": text}, ensure_ascii=False))
PY
