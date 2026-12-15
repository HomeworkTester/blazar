#!/bin/sh
# Use the workspace-local Rust toolchain when it exists, otherwise the system one.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
toolchain="$root/../.toolchains/rust"

if [ -x "$toolchain/cargo/bin/cargo" ]; then
    export RUSTUP_HOME="$toolchain/rustup"
    export CARGO_HOME="$toolchain/cargo"
    export PATH="$CARGO_HOME/bin:$PATH"
    exec cargo "$@"
fi

if command -v cargo >/dev/null 2>&1; then
    exec cargo "$@"
fi

echo "cargo not found. Install Rust first:" >&2
echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y" >&2
exit 1
