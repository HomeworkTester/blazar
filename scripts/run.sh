#!/bin/sh
# Build the release binary on first use, then launch it.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary="$root/target/release/blazar"
"$root/scripts/cargo.sh" build --release
exec "$binary" "$@"
