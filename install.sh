#!/bin/sh
# RIFT installer — installs the `rift` command from this checkout.
#
# Usage:
#   ./install.sh               user install (pip --user)
#   ./install.sh --venv DIR    create a venv at DIR and install into it
#   ./install.sh --system      install into the selected Python (CI/containers)
#
# Environment:
#   PYTHON=/path/to/python3    override interpreter discovery
#
# Requirements: Python >= 3.9 (stdlib only, no runtime dependencies).
# Optional: gcc/cc/clang (native backend), zig (WASI backend),
#           node (running WASI modules), an SMT solver (Tier-2 prove).
set -eu

cd "$(dirname "$0")"

MODE=user
VENV_DIR=""
while [ $# -gt 0 ]; do
    case "$1" in
        --venv)
            MODE=venv
            VENV_DIR=${2:?--venv needs a directory}
            shift 2
            ;;
        --user) MODE=user; shift ;;
        --system) MODE=system; shift ;;
        -h|--help)
            sed -n '2,20p' "$0"
            exit 0
            ;;
        *)
            echo "install.sh: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

# --- pick an interpreter -------------------------------------------------
PYTHON_BIN=${PYTHON:-}
if [ -z "$PYTHON_BIN" ]; then
    if command -v python3 >/dev/null 2>&1; then
        PYTHON_BIN=python3
    elif command -v python >/dev/null 2>&1; then
        PYTHON_BIN=python
    else
        echo "install.sh: python3 not found on PATH (RIFT needs Python >= 3.9)" >&2
        exit 1
    fi
fi

"$PYTHON_BIN" -c '
import sys
major, minor = sys.version_info[:2]
if (major, minor) < (3, 9):
    print(f"install.sh: Python {major}.{minor} found; RIFT needs >= 3.9", file=sys.stderr)
    sys.exit(1)
'

# --- optional tooling notices (never fatal) ------------------------------
if ! command -v gcc >/dev/null 2>&1 && ! command -v cc >/dev/null 2>&1 \
        && ! command -v clang >/dev/null 2>&1; then
    echo "install.sh: note: no C compiler found — the interpreter backend works," >&2
    echo "            but 'rift build'/'--native' need gcc, cc, or clang." >&2
fi
if ! command -v zig >/dev/null 2>&1; then
    echo "install.sh: note: zig not found — WASI builds need it (pip install ziglang)." >&2
fi

# --- install --------------------------------------------------------------
case "$MODE" in
    venv)
        "$PYTHON_BIN" -m venv "$VENV_DIR"
        PYTHON_BIN="$VENV_DIR/bin/python"
        "$PYTHON_BIN" -m pip install --quiet --upgrade pip
        "$PYTHON_BIN" -m pip install .
        RIFT_BIN="$VENV_DIR/bin/rift"
        HINT="activate it with:  . $VENV_DIR/bin/activate"
        ;;
    system)
        "$PYTHON_BIN" -m pip install .
        RIFT_BIN=$(command -v rift || echo rift)
        HINT=""
        ;;
    *)
        if [ -n "${VIRTUAL_ENV:-}" ]; then
            echo "install.sh: VIRTUAL_ENV detected — installing into $VIRTUAL_ENV" >&2
            "$PYTHON_BIN" -m pip install .
            RIFT_BIN="$VIRTUAL_ENV/bin/rift"
            HINT=""
        else
            "$PYTHON_BIN" -m pip install --user .
            RIFT_BIN="$HOME/.local/bin/rift"
            HINT="make sure ~/.local/bin is on your PATH"
        fi
        ;;
esac

# --- verify ----------------------------------------------------------------
if [ -x "$RIFT_BIN" ]; then
    "$RIFT_BIN" spec --compact >/dev/null 2>&1 || {
        echo "install.sh: installed rift failed its smoke check" >&2
        exit 1
    }
    echo "install.sh: rift installed at $RIFT_BIN"
else
    echo "install.sh: rift binary not found at $RIFT_BIN after install" >&2
    exit 1
fi
echo "try it:  rift init myapp && cd myapp && rift run main.rf"
[ -n "$HINT" ] && echo "note: $HINT"
