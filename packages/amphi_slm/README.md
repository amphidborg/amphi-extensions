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
`AMPHI_SLM_ENGINE_COMMAND` to the installed `llama-cli` executable. The real
`llama-cli` backend is the default. The `fixture` backend is reserved
for deterministic tests and must be selected explicitly. The package builder
does not download `llama-cli` or any model.

The first data-source vertical supports explicit, versioned model snapshots:

```sql
EXTENSION slm REGISTER SOURCE products
    MODEL company_bot
    QUERY 'SELECT id, name, price, stock FROM catalog.products WHERE active = true';
EXTENSION slm REFRESH SOURCE products;

SELECT ask(
    'company_bot',
    'Which products have low stock?',
    '{"source":"products"}'::doc
);
```

The source query must be one read-only `SELECT`. Refresh runs it with the
authenticated SQL identity, stores a bounded snapshot under
`AMPHI_SLM_MODEL_STORE`, and does not contact the worker for SQL execution.

Use `scripts/validate-slm-engine.sh` for a direct real-engine smoke test. It
does not modify the SQLTest suite database.

For a knowledge/RAG MVP, derive chunks from a refreshed source snapshot:

```sql
EXTENSION slm REGISTER KNOWLEDGE product_facts
    MODEL company_bot SOURCES products,policies CHUNK_SIZE 512 OVERLAP 64;
EXTENSION slm REFRESH KNOWLEDGE product_facts;
SELECT ask('company_bot', 'Which products have low stock?',
           '{"knowledge":"product_facts", "top_k":4}'::doc);
```

Knowledge refresh is explicit and versioned. It creates bounded text chunks
outside the Amphi catalog. Configure `AMPHI_SLM_EMBEDDING_COMMAND` on the
worker host to build vectors during refresh. The command receives
`{"texts":[...]}` on stdin and returns `{"vectors":[[...]...]}` on stdout.
`ask` embeds the question and selects up to `top_k` chunks by cosine similarity
(default 4, maximum 16). The extension does not download the embedding model.
Snapshots persist an 8-bit sign-LSH bucket to prefilter candidates, with a full
scan fallback when the bucket neighborhood is too small; a production ANN
service remains a future option.

The knowledge snapshot records each source revision. `ask` rejects a stale
knowledge snapshot after a source refresh; repeating `REFRESH KNOWLEDGE` with
unchanged sources is a no-op. A changed source currently rebuilds the combined
index as a new revision.
