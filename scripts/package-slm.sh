#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
output_dir=${1:-"$repo_root/build/amphi-slm-package"}

cd "$repo_root"
cargo build --release -p amphi-slm-extension -p amphi-slm-worker

target_dir=$(cargo metadata --no-deps --format-version 1 \
    | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
if [[ -z "$target_dir" ]]; then
    echo "could not determine Cargo target directory" >&2
    exit 1
fi

mkdir -p "$output_dir/extensions/amphi_slm" "$output_dir/bin" "$output_dir/systemd"
install -m 0644 packages/amphi_slm/extension.toml \
    "$output_dir/extensions/amphi_slm/extension.toml"
install -m 0644 packages/amphi_slm/amphi_slm--0.1.0.sql \
    "$output_dir/extensions/amphi_slm/amphi_slm--0.1.0.sql"
install -m 0755 "$target_dir/release/libamphi_slm_extension.so" \
    "$output_dir/extensions/amphi_slm/libamphi_slm.so"
install -m 0755 "$target_dir/release/amphi-slm-worker" \
    "$output_dir/bin/amphi-slm-worker"
install -m 0644 packages/amphi_slm/amphi-slm-worker.service.example \
    "$output_dir/systemd/amphi-slm-worker.service.example"
install -m 0644 docs/amphi-slm.md "$output_dir/amphi-slm.md"

echo "SLM package assembled at $output_dir"
