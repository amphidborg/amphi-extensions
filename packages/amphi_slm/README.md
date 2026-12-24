# amphi_slm package layout

The SLM package has two independently supervised parts:

- `extensions/amphi_slm/`: `extension.toml`, installation SQL, and
  `libamphi_slm.so`, installed below `/usr/lib/amphi/extensions`;
- `bin/amphi-slm-worker`: the external worker executable, installed in the host
  executable area and supervised by systemd, a container, or Kubernetes.

`CREATE EXTENSION amphi_slm` only installs database metadata and native entry
points. It never installs, starts, stops, or upgrades the worker process.

The repository script assembles both parts:

```bash
scripts/package-slm.sh build/amphi-slm-package
```

A host image or package manager then copies the extension directory to
`/usr/lib/amphi/extensions/amphi_slm`, the worker to
`/usr/libexec/amphi/amphi-slm-worker`, and adapts
`amphi-slm-worker.service.example` to its model-store policy. The worker must
be running before `EXTENSION slm CHECK RUNTIME ...` or `CHECK MODEL` is used.

The example service uses `/var/lib/amphi/models` as `AMPHI_SLM_MODEL_STORE` and
`/run/amphi-slm/worker.sock` as its local socket. Model files and manifests are
provisioned separately; they are not copied by `CREATE EXTENSION`.

For the real GGUF adapter, set `AMPHI_SLM_WORKER_BACKEND=llama-cli` and
`AMPHI_SLM_ENGINE_COMMAND` to the installed `llama-cli` executable. The default
The real `llama-cli` backend is the default. The `fixture` backend is reserved
for deterministic tests and must be selected explicitly. The package builder
does not download `llama-cli` or any model.

Use `scripts/validate-slm-engine.sh` for a direct real-engine smoke test. It
does not modify the SQLTest suite database.
