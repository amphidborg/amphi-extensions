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
revision; it does not retrain or change the model weights. `SOURCE LIVE` remains
a later extension of this contract.

## Knowledge snapshots (RAG MVP)

A knowledge object turns a refreshed source snapshot into bounded text chunks
and, when an embedding backend is configured, a versioned vector index. The
source remains the user's SQL projection; the extension owns the external
snapshots and combined index, while the worker owns embedding execution and
generation. Each source is refreshed independently before the knowledge
refresh.

```sql
EXTENSION slm REGISTER KNOWLEDGE product_facts
    MODEL company_bot SOURCES products,policies CHUNK_SIZE 512 OVERLAP 64;
EXTENSION slm REFRESH KNOWLEDGE product_facts;

SELECT ask(
    'company_bot',
    'Which products have low stock?',
    '{"knowledge":"product_facts", "top_k":4}'::doc
);
```

`REFRESH KNOWLEDGE` reads the current ready source snapshot, calls the external
embedding command in batches, and creates a new version under
`AMPHI_SLM_MODEL_STORE/knowledge/<model>/<knowledge>/`. It records the source
revision, chunk count and content hash. It does not refresh the source
automatically. `CHUNK_SIZE` and `OVERLAP` are character limits for this MVP.
At ask time, the extension embeds the question, ranks chunks by cosine
similarity, and sends up to `top_k` chunks (default 4, maximum 16). Legacy
snapshots without vectors use deterministic lexical fallback. `ask` returns a citation such as
`{"knowledge":"product_facts","revision":1}`.

The singular `SOURCE products` form remains supported for one source. The
`SOURCES products,policies` form stores all source dependencies and records
their individual revisions in the knowledge snapshot.

Before using a knowledge snapshot, `ask` compares those recorded revisions
with the current source revisions. If any source changed, `ask` fails with a
stale-snapshot error until `REFRESH KNOWLEDGE` runs. Repeating refresh without
source changes is a no-op and preserves the current knowledge revision. In
`FULL` mode, a changed source rebuilds the combined index. In `INCREMENTAL`
mode, chunks and vectors belonging to unchanged sources are carried forward;
only changed sources are rechunked and sent to the embedding backend. Legacy
snapshots without per-chunk source metadata fall back to a full rebuild once.

The persisted vector snapshot also stores an 8-bit sign-LSH bucket for each
chunk. Retrieval first considers the matching bucket and one-bit neighbors; if
that candidate set cannot satisfy `top_k`, it falls back to the full snapshot.
This is an approximate prefilter, not a replacement for a production HNSW/ANN
service, and makes the fallback behavior explicit.

### Knowledge refresh policy

Knowledge refresh is explicit by default. The policy is stored on the
knowledge object and can be inspected with the extension object metadata:

```sql
EXTENSION slm ALTER KNOWLEDGE product_facts SET REFRESH MODE INCREMENTAL;
EXTENSION slm ALTER KNOWLEDGE product_facts SET REFRESH EVERY '1 hour';

EXTENSION slm ALTER KNOWLEDGE product_facts DISABLE REFRESH;
EXTENSION slm ALTER KNOWLEDGE product_facts ENABLE REFRESH;
```

`FULL` is the default. In `INCREMENTAL` mode, the extension reuses the chunks
and vectors of source snapshots whose revision did not change. A legacy
knowledge snapshot without source metadata is rebuilt fully once so it can be
migrated to the current format.

`SET REFRESH EVERY` creates or updates a schedule owned by the knowledge object.
The generated schedule is visible through `sys.schedule` so operators can see
its next run and state, but it is managed by the extension. Direct
`ALTER SCHEDULE` and `DROP SCHEDULE` against that entry are rejected. Use the
knowledge commands above to change or disable it. The schedule executes the
same `EXTENSION slm REFRESH KNOWLEDGE ...` command that an administrator would
run manually.

The embedding backend is an external executable configured on the worker host:

```bash
export AMPHI_SLM_EMBEDDING_COMMAND=/usr/local/bin/amphi-embed
```

The worker writes `{"texts":["..."]}` to its stdin and expects
`{"vectors":[[0.1,0.2,...],...]}` on stdout. The command is host-provisioned;
the package does not download an embedding model. `CHECK RUNTIME` does not
require `embed`, but `REFRESH KNOWLEDGE` returns an error until this command is
available.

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
