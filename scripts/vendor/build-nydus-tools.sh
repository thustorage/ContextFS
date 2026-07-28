#!/usr/bin/env bash
# Builds the upstream nydus-image binary used by tests to generate RAFS images.
# Mirrors scripts/spike/gate0-virtiofs.sh:28-34. Output:
#   thirdparty/nydus/target/debug/nydus-image
set -euo pipefail
cd "$(dirname "$0")/../.."
NYDUS=thirdparty/nydus
if [[ ! -d $NYDUS/rafs ]]; then
  echo "error: $NYDUS not checked out; run: git submodule update --init thirdparty/nydus" >&2
  exit 2
fi
cargo build --bin nydus-image --manifest-path "$NYDUS/Cargo.toml"
echo "built: $NYDUS/target/debug/nydus-image"
