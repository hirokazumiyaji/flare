#!/usr/bin/env bash
# Regenerate src/firestore/emulator/proto/ from Google's own definitions of the
# Firestore API. To update them, change GOOGLEAPIS_COMMIT and run this again.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

GOOGLEAPIS_COMMIT=376e6be375320fe2b5c3539e2de10752406fff4b

out=src/firestore/emulator/proto
tmp=$(mktemp -d); trap 'rm -rf "${tmp}"' EXIT

git init --quiet "${tmp}"
git -C "${tmp}" sparse-checkout set --no-cone /LICENSE /google/api /google/firestore/v1 /google/rpc /google/type
git -C "${tmp}" fetch --quiet --depth 1 --filter=blob:none \
  https://github.com/googleapis/googleapis "${GOOGLEAPIS_COMMIT}"
git -C "${tmp}" checkout --quiet FETCH_HEAD

rm -rf "${out}"
mkdir -p "${out}"
cp "${tmp}/LICENSE" "${out}/LICENSE"
cargo run --quiet --locked --manifest-path protos/Cargo.toml -- "${tmp}" "${out}"
