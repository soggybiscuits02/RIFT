"""Golden-oracle exporter for the Rust port (docs/rust-port.md M0-M1).

Regenerates tests/golden/corpus.json from the example corpus plus
targeted snippets: canonical fmt text, UTF-8 byte-span tokens,
BLAKE2b-16 store hashes, the Python ast_projection, and Tier-0
NDJSON diagnostics. The Rust implementation must reproduce this
file byte-for-byte (modulo JSON formatting) on `cargo test` day one.

Usage:
  python3 tests/export_golden.py           # rewrite corpus.json
  python3 tests/export_golden.py --check   # exit 1 if stale
"""
import json
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "src"))

from rift.ast_projection import ast_projection  # noqa: E402
from rift.fmt import format_source  # noqa: E402
from rift.lexer import LexError, lex  # noqa: E402
from rift.parser import ParseError, parse_source  # noqa: E402
from rift.store import content_hash  # noqa: E402
from rift.types import prepare_program  # noqa: E402

GOLDEN_PATH = os.path.join(ROOT, "tests", "golden", "corpus.json")

SNIPPETS = {
    "utf8.rf": (
        "# café ☃☃ comment\n"
        "fn greet() -> str:\n"
        "  ret \"salut ☃☃\"\n"
    ),
    "broken.rf": (
        "fn f(x: i64) -> i64:\n"
        "  print(x)\n"
        "  ret x\n"
    ),
    "ffi.rf": (
        "@sym(\"my_cos\")\n"
        "extern fn cos(x: f64) -> f64 !Unsafe\n"
        "\n"
        "fn main() !IO,Unsafe:\n"
        "  print(cos(0.0))\n"
    ),
    "contracts.rf": (
        "fn half(x: i64) -> i64:\n"
        "  req x > 0\n"
        "  ens res * 2 == x\n"
        "  ret x / 2\n"
    ),
    "total_shebang.rf": (
        "#!/usr/bin/env rift run\n"
        "@total(dec n)\n"
        "fn countdown(n: u64) -> u64:\n"
        "  if n == 0:\n"
        "    ret 0\n"
        "  ret countdown(n - 1)\n"
        "\n"
        "fn main() !IO:\n"
        "  print(countdown(3))\n"
    ),
}


def corpus_files():
    """(display_name, text) pairs: examples first (sorted), snippets."""
    out = []
    ex = os.path.join(ROOT, "examples")
    for name in sorted(os.listdir(ex)):
        if name.endswith(".rf"):
            with open(os.path.join(ex, name), encoding="utf-8") as fh:
                out.append((f"examples/{name}", fh.read()))
    for name in sorted(SNIPPETS):
        out.append((f"snippets/{name}", SNIPPETS[name]))
    return out


def entry_for(name, text):
    module = os.path.splitext(os.path.basename(name))[0]
    entry = {"source_hash": content_hash(text)}
    try:
        toks = lex(text)
        entry["tokens"] = [[t.kind, t.value if isinstance(t.value, str)
                             else repr(t.value),
                             t.span.start, t.span.end, t.span.line, t.span.col]
                           for t in toks]
    except LexError as e:
        entry["tokens"] = []
        entry["lex_error"] = {"id": e.code, "msg": str(e)}
    try:
        entry["fmt"] = format_source(text)
    except (ParseError, LexError) as e:
        entry["fmt"] = None
        entry["fmt_error"] = f"{type(e).__name__}: {e}"
    try:
        f = parse_source(text, module, name)
        prog, chk = prepare_program({module: f})
        entry["ast"] = ast_projection(prog)
        diags = chk.check_program()
        entry["diagnostics"] = [json.loads(d.to_agent(name)) for d in diags]
    except (ParseError, LexError) as e:
        entry["ast"] = None
        entry["parse_error"] = f"{type(e).__name__}: {e}"
        entry["diagnostics"] = []
    return entry


def build_corpus():
    files = {}
    for name, text in corpus_files():
        files[name] = entry_for(name, text)
    return {"version": 1, "files": files}


def render():
    return json.dumps(build_corpus(), ensure_ascii=False, sort_keys=True,
                      indent=1) + "\n"


def main(argv):
    if "--check" in argv:
        try:
            with open(GOLDEN_PATH, encoding="utf-8") as fh:
                current = fh.read()
        except OSError:
            print("golden corpus missing; run tests/export_golden.py")
            return 1
        if current != render():
            print("golden corpus stale; run tests/export_golden.py")
            return 1
        print("golden corpus up to date")
        return 0
    os.makedirs(os.path.dirname(GOLDEN_PATH), exist_ok=True)
    with open(GOLDEN_PATH, "w", encoding="utf-8") as fh:
        fh.write(render())
    print(f"wrote {GOLDEN_PATH}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
