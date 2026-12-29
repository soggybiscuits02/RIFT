#!/bin/sh
# Rust toolchain installer for the RIFT Rust port (see RUST_PORT.md).
#
# Installs rustc + cargo + rust-std (no project dependencies: this repo
# has no Cargo.toml yet — once the M0 workspace lands, fetch its crates
# with `cargo fetch`). Two routes, tried in order:
#
#   1. rustup, from static.rust-lang.org (normal machines with internet).
#   2. npm component fallback: the sandbox this repo is developed in
#      only allows egress to github.com / registry.npmjs.org / pypi.org,
#      so static.rust-lang.org, crates.io and deb.debian.org are all
#      unreachable there. The fallback downloads the official
#      rustc/cargo/rust-std 1.88.0 components repackaged on npm under
#      @rustbin/*, verifies each tarball against the npm registry's
#      sha512 integrity metadata, and assembles them into one
#      relocatable toolchain directory (the layout rustup produces).
#
# Usage:
#   ./scripts/install-rust.sh            install (or report) the toolchain
#   ./scripts/install-rust.sh --force    reinstall even if present
#   ./scripts/install-rust.sh --help
#
# Environment:
#   RUST_VERSION   toolchain version        (default: 1.88.0)
#   RUST_DIR       npm-route install dir    (default: ~/.local/rust-$RUST_VERSION)
#   TRIPLE         target triple            (default: x86_64-unknown-linux-gnu;
#                    the npm fallback only carries that one)
#
# The toolchain is always installed OUTSIDE this repo. On the npm route
# put it on PATH with:  export PATH="$RUST_DIR/bin:$PATH"
set -eu

RUST_VERSION=${RUST_VERSION:-1.88.0}
TRIPLE=${TRIPLE:-x86_64-unknown-linux-gnu}
RUST_DIR=${RUST_DIR:-"$HOME/.local/rust-$RUST_VERSION"}

FORCE=0
for arg in "$@"; do
    case "$arg" in
        --force) FORCE=1 ;;
        -h|--help) sed -n '2,32p' "$0"; exit 0 ;;
        *) echo "install-rust.sh: unknown argument: $arg" >&2; exit 2 ;;
    esac
done

die() { echo "install-rust.sh: $*" >&2; exit 1; }

command -v python3 >/dev/null 2>&1 \
    || die "python3 not found (needed for registry integrity checks; repo needs Python >= 3.9 anyway)"
command -v curl >/dev/null 2>&1 || die "curl not found"
command -v tar >/dev/null 2>&1 || die "tar not found"

# Already have exactly this rustc? Nothing to do.
have_version() {
    command -v rustc >/dev/null 2>&1 || return 1
    [ "$(rustc --version | awk '{print $2}')" = "$RUST_VERSION" ]
}
if [ "$FORCE" = 0 ] && have_version; then
    echo "install-rust.sh: rustc/cargo $RUST_VERSION already on PATH"
    rustc --version; cargo --version
    exit 0
fi
if [ "$FORCE" = 0 ] && [ -x "$RUST_DIR/bin/rustc" ] \
        && [ "$("$RUST_DIR/bin/rustc" --version | awk '{print $2}')" = "$RUST_VERSION" ]; then
    echo "install-rust.sh: rustc/cargo $RUST_VERSION already installed at $RUST_DIR"
    "$RUST_DIR/bin/rustc" --version; "$RUST_DIR/bin/cargo" --version
    echo "put it on PATH with:  export PATH=\"$RUST_DIR/bin:\$PATH\""
    exit 0
fi

# --- route 1: official rustup ---------------------------------------------
RUSTUP_INIT_URL="https://static.rust-lang.org/rustup/dist/$TRIPLE/rustup-init"
if curl -fsSI --max-time 10 "$RUSTUP_INIT_URL" >/dev/null 2>&1; then
    echo "install-rust.sh: installing Rust $RUST_VERSION via rustup ($RUSTUP_INIT_URL)"
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/rustup-init" "$RUSTUP_INIT_URL"
    chmod +x "$tmp/rustup-init"
    "$tmp/rustup-init" -y --no-modify-path --profile minimal \
        --default-toolchain "$RUST_VERSION" >/dev/null
    # rustup installs into ~/.cargo/bin; source its env for this shell check
    [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
    have_version || die "rustup install did not yield rustc $RUST_VERSION"
    rustc --version; cargo --version
    echo "install-rust.sh: done (rustup route; cargo is on PATH via ~/.cargo/env)"
    exit 0
fi
echo "install-rust.sh: static.rust-lang.org unreachable — using npm @rustbin fallback"

# --- route 2: npm components ------------------------------------------------
[ "$TRIPLE" = "x86_64-unknown-linux-gnu" ] \
    || die "npm fallback only carries x86_64-unknown-linux-gnu (TRIPLE=$TRIPLE); use rustup on an open network"
[ "$(uname -m)" = "x86_64" ] \
    || die "npm fallback host must be x86_64 (got $(uname -m)); use rustup instead"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/dl" "$tmp/extract"

# Resolve tarball URL + sha512 from registry metadata, download, verify.
# (cargo's npm package version is not $RUST_VERSION, so never guess filenames.)
fetch_component() {
    comp=$1
    python3 - "$comp" "$RUST_VERSION" "$TRIPLE" <<'PY' > "$tmp/resolved.txt"
import json, sys, urllib.request
comp, ver, triple = sys.argv[1:4]
name = f"@rustbin/{comp}-{ver}-{triple}"
with urllib.request.urlopen(f"https://registry.npmjs.org/{name.replace('/', '%2F')}", timeout=30) as r:
    d = json.load(r)
v = d["versions"][d["dist-tags"]["latest"]]
print(v["dist"]["tarball"])
print(v["dist"]["integrity"])
PY
    url=$(sed -n '1p' "$tmp/resolved.txt")
    integrity=$(sed -n '2p' "$tmp/resolved.txt")
    echo "install-rust.sh: $comp <- $url"
    curl -fsSL -o "$tmp/dl/$comp.tgz" "$url"
    INTEGRITY=$integrity python3 - "$tmp/dl/$comp.tgz" <<'PY'
import base64, hashlib, os, sys
expected = os.environ["INTEGRITY"]
actual = "sha512-" + base64.b64encode(hashlib.sha512(open(sys.argv[1], "rb").read()).digest()).decode()
if actual != expected:
    print(f"install-rust.sh: integrity mismatch for {sys.argv[1]}", file=sys.stderr)
    sys.exit(1)
PY
}

for comp in rustc cargo rust-std; do
    fetch_component "$comp"
    mkdir -p "$tmp/extract/$comp"
    tar -xzf "$tmp/dl/$comp.tgz" -C "$tmp/extract/$comp"
done

# Assemble: each component is package/<comp>/** (rust-std's dir is versioned);
# merging the three trees yields a standard relocatable Rust prefix.
case "$RUST_DIR" in
    ""|"/"|"$HOME") die "refusing unsafe RUST_DIR: $RUST_DIR" ;;
esac
rm -rf "$RUST_DIR"
mkdir -p "$RUST_DIR"
cp -a "$tmp/extract/rustc/package/rustc/." "$RUST_DIR/"
cp -a "$tmp/extract/cargo/package/cargo/." "$RUST_DIR/"
std_dir=$(ls -d "$tmp"/extract/rust-std/package/rust-std-* | head -n 1)
cp -a "$std_dir/." "$RUST_DIR/"
chmod +x "$RUST_DIR"/bin/*

"$RUST_DIR/bin/rustc" --version >/dev/null || die "assembled rustc does not run"
have_rustc_version=$("$RUST_DIR/bin/rustc" --version | awk '{print $2}')
[ "$have_rustc_version" = "$RUST_VERSION" ] \
    || die "assembled toolchain is $have_rustc_version, expected $RUST_VERSION"
"$RUST_DIR/bin/rustc" --version
"$RUST_DIR/bin/cargo" --version
echo "install-rust.sh: done (npm route)"
echo "put it on PATH with:  export PATH=\"$RUST_DIR/bin:\$PATH\""
echo "note: crates.io is unreachable from sandboxes like this one, so"
echo "      'cargo fetch' for registry deps (serde, blake2, ...) must run"
echo "      on a normal host until the M0 workspace exists (RUST_PORT.md)."
