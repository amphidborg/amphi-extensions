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

Each extension package also has a SQL/manifest package under `packages/` when
that package is ready for distribution.

## License

The extension source is licensed under the Apache License, Version 2.0. See
`LICENSE`.
