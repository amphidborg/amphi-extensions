#!/usr/bin/env bash
set -euo pipefail

core_root=${AMPHI_CORE_ROOT:?set AMPHI_CORE_ROOT to the Amphi core checkout}
package_dir=${1:-"$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/build/amphi-slm-package"}
amphi=${2:-"$core_root/build/target/release/amphi"}
ampsql=${3:-"$core_root/build/target/release/ampsql"}
model_store=${AMPHI_SLM_MODEL_STORE:?set AMPHI_SLM_MODEL_STORE to the model directory}
engine_command=${AMPHI_SLM_ENGINE_COMMAND:?set AMPHI_SLM_ENGINE_COMMAND to llama-cli}
test_backend=${AMPHI_SLM_TEST_BACKEND:-llama-cli}

python3 -I - "$core_root/scripts/sqltest.py" "$package_dir" "$amphi" "$ampsql" "$model_store" "$engine_command" "$test_backend" <<'PY'
import importlib.util
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time

sqltest_path, package_dir, amphi, ampsql, model_store, engine_command, test_backend = sys.argv[1:]
spec = importlib.util.spec_from_file_location("sqltest", sqltest_path)
sqltest = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sqltest)
root = pathlib.Path(sqltest_path).parents[1]
workdir = pathlib.Path(tempfile.mkdtemp(prefix="slm-source-e2e-", dir=root / "build"))
socket_path = "/tmp/amphi-slm-source-e2e.sock"
embedding_command = workdir / "embedding-backend.py"
embedding_command.write_text("""#!/usr/bin/env python3
import hashlib
import json
import re
import sys

payload = json.load(sys.stdin)
vectors = []
for text in payload.get("texts", []):
    vector = [0.0] * 16
    for term in re.findall(r"[A-Za-z0-9_]+", text.lower()):
        index = int(hashlib.sha256(term.encode()).hexdigest()[:8], 16) % len(vector)
        vector[index] += 1.0
    vectors.append(vector)
json.dump({"vectors": vectors}, sys.stdout)
""")
embedding_command.chmod(0o755)
worker = None

def run(cluster, sql):
    output, expired = cluster.admin(sql, timeout=90)
    if expired:
        raise SystemExit(f"timed out: {sql}")
    if output.strip().startswith("ERROR:"):
        raise SystemExit(f"SQL failed: {sql}; output={output.strip()}")
    if not output.strip() and sql.lstrip().upper().startswith("SELECT ASK"):
        raise SystemExit(f"empty SQL output: {sql}")
    return output.strip()

def parse_result(cluster, sql):
    output = run(cluster, sql)
    try:
        return json.loads(output)
    except json.JSONDecodeError as error:
        raise SystemExit(f"SQL did not return JSON: {sql}; output={output!r}") from error

def expect_error(cluster, sql, message):
    output, expired = cluster.admin(sql, timeout=90)
    if expired or message.lower() not in output.lower():
        raise SystemExit(f"expected SQL error containing {message!r}: {sql}; output={output!r}")

try:
    pathlib.Path(socket_path).unlink(missing_ok=True)
    worker_env = dict(os.environ)
    worker_env["AMPHI_SLM_WORKER_BACKEND"] = test_backend
    worker_env["AMPHI_SLM_ENGINE_COMMAND"] = engine_command
    worker_env["AMPHI_SLM_MODEL_STORE"] = model_store
    worker_env["AMPHI_SLM_EMBEDDING_COMMAND"] = str(embedding_command)
    worker = subprocess.Popen(
        [str(pathlib.Path(package_dir) / "bin" / "amphi-slm-worker"), socket_path],
        env=worker_env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    cluster_env = dict(os.environ)
    cluster_env["AMPHI_SLM_MODEL_STORE"] = model_store
    cluster = sqltest.Cluster(
        pathlib.Path(amphi),
        pathlib.Path(ampsql),
        workdir,
        extension_path=pathlib.Path(package_dir) / "extensions",
        extension_native_load=True,
    )
    cluster.env.update(cluster_env)
    try:
        for sql in [
            "CREATE EXTENSION amphi_slm;",
            "EXTENSION slm REGISTER RUNTIME local SOCKET '/tmp/amphi-slm-source-e2e.sock';",
            "EXTENSION slm CHECK RUNTIME local;",
            "EXTENSION slm REGISTER MODEL qwen RUNTIME local ARTIFACT 'model.gguf' FORMAT GGUF TASK GENERATION;",
            "EXTENSION slm CHECK MODEL qwen;",
            "EXTENSION slm PUBLISH MODEL qwen VERSION 1;",
            "EXTENSION slm ALTER MODEL qwen SET ACTIVE VERSION 1;",
            "CREATE TABLE products (id int4, name text, stock int4);",
            "INSERT INTO products VALUES (1, 'keyboard', 0), (2, 'mouse', 8);",
            "CREATE TABLE policies (topic text, body text);",
            "INSERT INTO policies VALUES ('returns', 'Products can be returned within thirty days.');",
            "EXTENSION slm REGISTER SOURCE products MODEL qwen QUERY 'SELECT id, name, stock FROM products ORDER BY id';",
            "EXTENSION slm REFRESH SOURCE products;",
            "EXTENSION slm REGISTER SOURCE policies MODEL qwen QUERY 'SELECT topic, body FROM policies ORDER BY topic';",
            "EXTENSION slm REFRESH SOURCE policies;",
            "EXTENSION slm REGISTER KNOWLEDGE product_facts MODEL qwen SOURCES products,policies CHUNK_SIZE 64 OVERLAP 8;",
            "EXTENSION slm REFRESH KNOWLEDGE product_facts;",
        ]:
            run(cluster, sql)
        snapshot_path = pathlib.Path(model_store) / "knowledge/qwen/product_facts/revision-1.json"
        for _ in range(100):
            if snapshot_path.exists() and snapshot_path.stat().st_size > 0:
                break
            time.sleep(0.01)
        knowledge_snapshot = json.loads(snapshot_path.read_text())
        if knowledge_snapshot.get("sources") != ["products", "policies"]:
            raise SystemExit(f"knowledge sources are invalid: {knowledge_snapshot}")
        if knowledge_snapshot.get("index") != {"algorithm": "lsh-sign", "bits": 8}:
            raise SystemExit(f"knowledge index metadata is invalid: {knowledge_snapshot}")
        if not knowledge_snapshot.get("chunks") or any("bucket" not in chunk for chunk in knowledge_snapshot["chunks"]):
            raise SystemExit(f"knowledge chunks have no persisted LSH bucket: {knowledge_snapshot}")
        answer = parse_result(cluster, "SELECT ask('qwen', 'Which product has no stock? Answer with the exact product name from the source.', '{\"source\":\"products\",\"temperature\":0}'::doc);")
        if "keyboard" not in answer.get("answer", "").lower():
            raise SystemExit(f"source context was not used correctly: {answer}")
        if answer.get("citations") != [{"revision": 1, "source": "products"}]:
            raise SystemExit(f"source citation is invalid: {answer}")
        knowledge = parse_result(cluster, "SELECT ask('qwen', 'Which product has no stock? Answer with the exact product name from the knowledge.', '{\"knowledge\":\"product_facts\",\"top_k\":1,\"temperature\":0}'::doc);")
        if "keyboard" not in knowledge.get("answer", "").lower():
            raise SystemExit(f"knowledge context was not used correctly: {knowledge}")
        if knowledge.get("citations") != [{"knowledge": "product_facts", "revision": 1}]:
            raise SystemExit(f"knowledge citation is invalid: {knowledge}")
        schedule_name = "slm_refresh_" + __import__("hashlib").sha256(b"product_facts").hexdigest()
        schedule_name = schedule_name[:31]
        run(cluster, "EXTENSION slm ALTER KNOWLEDGE product_facts SET REFRESH MODE FULL;")
        run(cluster, "EXTENSION slm ALTER KNOWLEDGE product_facts SET REFRESH MODE INCREMENTAL;")
        run(cluster, "EXTENSION slm ALTER KNOWLEDGE product_facts SET REFRESH EVERY '1 second';")
        schedule = run(cluster, f"SELECT name, managed_by, state FROM sys.schedule WHERE name = '{schedule_name}';")
        if schedule_name not in schedule or "null" in schedule.lower() or "1" not in schedule:
            raise SystemExit(f"managed knowledge schedule is invalid: {schedule}")
        dump_binary = root / "build/target/release/ampdump"
        dump = subprocess.run(
            [str(dump_binary), "-h", "127.0.0.1", "-p", str(cluster.port), "-U", "amphi", "-d", "amphi"],
            env=cluster.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=90,
        )
        if dump.returncode != 0:
            raise SystemExit(f"ampdump failed: {dump.stderr.strip()}")
        if f"CREATE SCHEDULE {schedule_name}" in dump.stdout:
            raise SystemExit("managed schedule was emitted as public CREATE SCHEDULE")
        if "SET REFRESH EVERY '1000000 microseconds'" not in dump.stdout:
            raise SystemExit("knowledge refresh schedule was not preserved in restore SQL")
        dump_path = workdir / "managed-schedule.sql"
        dump_path.write_text(dump.stdout)
        restore_workdir = workdir / "restore"
        restore_workdir.mkdir(parents=True, exist_ok=True)
        restored_cluster = sqltest.Cluster(
            pathlib.Path(amphi),
            pathlib.Path(ampsql),
            restore_workdir,
            extension_path=pathlib.Path(package_dir) / "extensions",
            extension_native_load=True,
        )
        restored_cluster.env.update(cluster_env)
        try:
            restore_binary = root / "build/target/release/amprestore"
            restored = subprocess.run(
                [str(restore_binary), "-h", "127.0.0.1", "-p", str(restored_cluster.port), "-U", "amphi", "-d", "amphi", "-f", str(dump_path)],
                env=restored_cluster.env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=120,
            )
            if restored.returncode != 0:
                raise SystemExit(f"amprestore failed: {restored.stderr.strip()}")
            restored_schedule = restored_cluster.admin(f"SELECT name, managed_by, state FROM sys.schedule WHERE name = '{schedule_name}';")[0]
            if schedule_name not in restored_schedule or "null" in restored_schedule.lower():
                raise SystemExit(f"restored managed schedule is invalid: {restored_schedule}")
        finally:
            restored_cluster.stop()
        expect_error(cluster, f"ALTER SCHEDULE {schedule_name} DISABLE;", "managed by an extension")
        expect_error(cluster, f"DROP SCHEDULE {schedule_name};", "managed by an extension")
        run(cluster, "EXTENSION slm ALTER KNOWLEDGE product_facts DISABLE REFRESH;")
        disabled = run(cluster, f"SELECT state FROM sys.schedule WHERE name = '{schedule_name}';")
        if "2" not in disabled:
            raise SystemExit(f"managed knowledge schedule was not disabled: {disabled}")
        run(cluster, "INSERT INTO products VALUES (3, 'monitor', 0);")
        run(cluster, "EXTENSION slm REFRESH SOURCE products;")
        expect_error(cluster, "SELECT ask('qwen', 'Which product has no stock?', '{\"knowledge\":\"product_facts\",\"top_k\":1}'::doc);", "snapshot is stale")
        run(cluster, "EXTENSION slm ALTER KNOWLEDGE product_facts ENABLE REFRESH;")
        refreshed_path = pathlib.Path(model_store) / "knowledge/qwen/product_facts/revision-2.json"
        for _ in range(1500):
            if refreshed_path.exists() and refreshed_path.stat().st_size > 0:
                break
            time.sleep(0.01)
        if not refreshed_path.exists():
            schedule_run = run(cluster, "SELECT state, error FROM sys.schedule_run ORDER BY run_id DESC LIMIT 1;")
            schedule_state = run(cluster, f"SELECT state, next_run FROM sys.schedule WHERE name = '{schedule_name}';")
            raise SystemExit(f"managed schedule did not refresh knowledge revision 2; schedule={schedule_state}; last run={schedule_run}; server-log={cluster.log_text()[-4000:]}")
        refreshed = json.loads(refreshed_path.read_text())
        if refreshed.get("revision") != 2:
            raise SystemExit(f"managed schedule created an invalid knowledge revision: {refreshed}")
        initial_policy_chunks = [chunk for chunk in knowledge_snapshot["chunks"] if chunk.get("source") == "policies"]
        refreshed_policy_chunks = [chunk for chunk in refreshed["chunks"] if chunk.get("source") == "policies"]
        initial_policy_chunks = [(chunk.get("text"), chunk.get("vector"), chunk.get("bucket")) for chunk in initial_policy_chunks]
        refreshed_policy_chunks = [(chunk.get("text"), chunk.get("vector"), chunk.get("bucket")) for chunk in refreshed_policy_chunks]
        if initial_policy_chunks != refreshed_policy_chunks:
            raise SystemExit("incremental refresh did not reuse unchanged policy chunks")
        run(cluster, "EXTENSION slm REFRESH KNOWLEDGE product_facts;")
        unchanged = json.loads(refreshed_path.read_text())
        if unchanged.get("revision") != 2:
            raise SystemExit(f"unchanged knowledge refresh created a revision: {unchanged}")
        print(json.dumps({"ok": True, "source_answer": answer["answer"], "knowledge_answer": knowledge["answer"], "knowledge_citations": knowledge["citations"]}))
    finally:
        cluster.stop()
finally:
    if worker is not None:
        worker.terminate()
        try:
            worker.wait(timeout=5)
        except subprocess.TimeoutExpired:
            worker.kill()
            worker.wait()
    pathlib.Path(socket_path).unlink(missing_ok=True)
    shutil.rmtree(workdir, ignore_errors=True)
PY
