# amphi_slm MVP

`amphi_slm` keeps model metadata and the SQL API in Amphi. The inference engine
is an external worker connected through a local Unix socket. The extension does
not embed a tensor runtime and does not load model weights into the database
process.

## Host prerequisites

The host administrator must provide:

1. The native `amphi_slm` package, loaded with the normal external extension
   path and native loading enabled.
2. The `amphi-slm-worker` executable from this repository.
3. A worker Unix socket with an absolute path.
4. An absolute directory in `AMPHI_SLM_MODEL_STORE`.

The model store is checked when a model is registered and resolved again during
`CHECK MODEL`. It must contain the artifact and a sibling manifest named
`<artifact>.manifest.json`. The MVP manifest has this shape:

```json
{
  "manifest_version": 1,
  "format": "GGUF",
  "task": "GENERATION",
  "sha256": "<64 hexadecimal characters>",
  "size_bytes": 123,
  "tokenizer": "<non-empty identifier>"
}
```

The artifact argument is a relative path inside the configured store. `.` and
`..` components, absolute paths, symlink escapes, directories, missing files,
hash mismatches, and incompatible manifests are rejected.

## Lifecycle

```sql
CREATE EXTENSION amphi_slm;

EXTENSION slm REGISTER RUNTIME local
  SOCKET '/run/amphi/slm-worker.sock';
EXTENSION slm CHECK RUNTIME local;

EXTENSION slm REGISTER MODEL support_bot
  RUNTIME local
  ARTIFACT 'support.gguf'
  FORMAT GGUF
  TASK GENERATION;
EXTENSION slm CHECK MODEL support_bot;
EXTENSION slm PUBLISH MODEL support_bot VERSION 1;
EXTENSION slm ALTER MODEL support_bot SET ACTIVE VERSION 1;
```

`CHECK RUNTIME` validates protocol version and the required `health`, `load`,
`unload`, and `generate` capabilities. `CHECK MODEL` validates the artifact and
manifest, performs worker `load`/`unload` preflight calls, and records the
verified hash and size. `ask` only accepts a model that is ready and has an
active version.

The current Amphi function resolver exposes the installed function as
`ask(text, text, doc)`. The intended qualified spelling `slm.ask(...)` needs a
separate generic SQL function-schema resolution change and is not part of this
MVP slice.

```sql
SELECT ask(
  'support_bot',
  'How do I reset my password?',
  '{"temperature": 0.2, "max_tokens": 256}'::doc
);
```

The result is a document containing `answer`, `model`, `version`, `citations`,
`usage`, and `warnings`. A future worker transport may be remote, but the MVP
only implements the local Unix socket transport.

## Real GGUF backend

The worker defaults to the real `llama-cli` backend. A host that has
`llama-cli` installed can run the adapter without changing the database
extension:

```bash
export AMPHI_SLM_WORKER_BACKEND=llama-cli
export AMPHI_SLM_ENGINE_COMMAND=/usr/local/bin/llama-cli
export AMPHI_SLM_MODEL_STORE=/var/lib/amphi/models
amphi-slm-worker /run/amphi-slm/worker.sock
```

The deterministic fixture backend is test-only and must be selected explicitly
with `AMPHI_SLM_WORKER_BACKEND=fixture`.

The adapter invokes the configured command with `-m`, `-sys`, `-p`, `-n`,
`--temp`, and `--no-display-prompt`. `max_tokens`, `temperature`, and the
optional `system_prompt` are read from the `options` document, with
bounded/default values. The worker validates that the artifact is a regular
file inside `AMPHI_SLM_MODEL_STORE` before invoking the engine. The actual
engine executable and GGUF model are intentionally host provisioning
responsibilities; this repository does not download either one.

## Model sources and snapshots

The first data-source vertical keeps source data outside the Amphi catalog and
associates a versioned snapshot with an SLM model. Register a source with a
single read-only `SELECT` and refresh it explicitly:

```sql
EXTENSION slm REGISTER SOURCE products
    MODEL company_bot
    QUERY 'SELECT id, name, price, stock FROM catalog.products WHERE active = true';

EXTENSION slm REFRESH SOURCE products;
```

`REFRESH SOURCE` executes the query as the authenticated SQL user through the
generic extension host, enforces bounded rows and bytes, and writes an atomic
JSON snapshot below `AMPHI_SLM_MODEL_STORE`. The catalog records the snapshot
revision, row count and content hash. The worker does not connect to Amphi or
execute the source query.

Use the snapshot in `ask` by naming the source in the options document:

```sql
SELECT ask(
    'company_bot',
    'Which products have low stock?',
    '{"source":"products"}'::doc
);
```

The source is not refreshed automatically. A later refresh creates the next
revision; it does not retrain or change the model weights. `SOURCE LIVE` and
document retrieval/RAG are later extensions of this contract.

## Knowledge snapshots (RAG MVP)

A knowledge object turns a refreshed source snapshot into bounded text chunks.
The source remains the user's SQL projection; the extension owns chunking and
the external snapshot, while the worker only receives the resulting prompt.

```sql
EXTENSION slm REGISTER KNOWLEDGE product_facts
    MODEL company_bot SOURCE products CHUNK_SIZE 512 OVERLAP 64;
EXTENSION slm REFRESH KNOWLEDGE product_facts;

SELECT ask(
    'company_bot',
    'Which products have low stock?',
    '{"knowledge":"product_facts", "top_k":4}'::doc
);
```

`REFRESH KNOWLEDGE` reads the current ready source snapshot, creates a new
version under `AMPHI_SLM_MODEL_STORE/knowledge/<model>/<knowledge>/`, and
records the source revision, chunk count and content hash. It does not refresh
the source automatically. `CHUNK_SIZE` and `OVERLAP` are character limits for
this MVP; retrieval is bounded context assembly, not an embedding/vector index
yet. At ask time, the extension ranks chunks by lexical term overlap with the
question and sends up to `top_k` chunks (default 4, maximum 16); if no term
matches, it deterministically falls back to the first chunks. `ask` returns a citation such as
`{"knowledge":"product_facts","revision":1}`.

For a direct worker-to-engine smoke test that does not alter the Amphi SQLTest
database, assemble the package and run:

```bash
AMPHI_SLM_MODEL_STORE=/var/lib/amphi/models \
AMPHI_SLM_ENGINE_COMMAND=/usr/local/bin/llama-cli \
scripts/validate-slm-engine.sh build/amphi-slm-package
```

The script requires `model.gguf` and its manifest in the model store, performs
`load` and `generate` over the versioned Unix protocol, and fails if the engine
returns no text.
