# amphi-extensions

Official open-source native extensions for Amphi.

This repository is intentionally independent of the Amphi core source. Native
packages depend on the public [`amphi-sdk`](https://github.com/amphidborg/amphi-sdk)
release and are built as `.so` artifacts by CI or by the image pipeline.

## Packages

The initial extraction contains the SDK-only packages for GIS, FTS, Audit, CSV,
GCP, OpenAI, Kubernetes, and the slugify fixture. PLAmphi remains in the core
workspace until its parser/runtime contracts no longer depend on private engine
crates.

The `amphi-pl-host` crate is the first public language-host building block. It
wraps the SDK's versioned JSON host service and has no dependency on Amphi core
or its catalog. The complete PLAmphi language package is not extracted yet.

The `amphi-pl-api` crate contains the engine-independent Rust contracts for a
procedural language: compilation sources, SQL binding, program callbacks,
transaction/control hosts, and catalog OID snapshots. It is the boundary used
by the planned public PLAmphi package; it does not expose engine Rust traits.
Its `MemCatalog` accepts only host-provided OIDs and has no OID allocator.

Each extension package also has a SQL/manifest package under `packages/` when
that package is ready for distribution.

### `amphi_slm`

The SLM MVP is split into the `amphi-slm-extension` administrative package,
the `amphi-slm-worker` process, and the versioned `amphi-slm-protocol` crate.
The database extension is an interface and policy layer; inference remains in
the worker process. See [`docs/amphi-slm.md`](docs/amphi-slm.md) for the host
requirements, model manifest, and SQL lifecycle.

## License

The extension source is licensed under the Apache License, Version 2.0. See
`LICENSE`.
