#!/bin/sh
# Build the single-file native `rift` binary (crates/rift-cli).
# Prefers a fully static glibc binary via crt-static (needs the
# static libc/libpthread archives, libc6-dev on Debian/Ubuntu);
# falls back to the default dynamic build when static linking is
# unavailable. Either way the binary is self-contained (no Python
# interpreter) and lands at target/release/rift.
set -eu
cd "$(dirname "$0")/.."
if RUSTFLAGS="-C target-feature=+crt-static" cargo build -p rift-cli --release 2>/dev/null; then
  echo "built target/release/rift (static)"
else
  echo "static build unavailable; falling back to dynamic" >&2
  cargo build -p rift-cli --release
  echo "built target/release/rift (dynamic glibc)"
fi
ls -la target/release/rift
