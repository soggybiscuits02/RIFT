"""Canonical AST projection: parsed program -> plain JSON-able dict.

This is the Python half of the Rust port's shadow-diff: the Rust
`#[serde(tag = "kind")]` AST serializer must produce a structurally
identical projection (see docs/rust-port.md §3.8). The projection is for
*diffing only* — never hashed (hash inputs are canonical source
bytes). Spans are [start, end, line, col] UTF-8 byte offsets,
matching the lexer/store parity rules.
"""
from __future__ import annotations

import dataclasses


def _span(span):
    if span is None:
        return None
    return [span.start, span.end, span.line, span.col]


def _proj(x):
    if dataclasses.is_dataclass(x) and not isinstance(x, type):
        d = {"kind": type(x).__name__}
        for f in dataclasses.fields(x):
            if f.name == "span":
                d["span"] = _span(getattr(x, f.name))
            else:
                d[f.name] = _proj(getattr(x, f.name))
        return d
    if isinstance(x, dict):
        return {str(k): _proj(v) for k, v in x.items()}
    if isinstance(x, (list, tuple)):
        return [_proj(i) for i in x]
    if x is None or isinstance(x, (str, int, float, bool)):
        return x
    return str(x)


def ast_projection(prog) -> dict:
    """Program -> {"kind": "Program", "modules": {name: [items]}}."""
    modules = {}
    for mod_name in sorted(prog.modules):
        f = prog.modules[mod_name]
        modules[mod_name] = [_proj(it) for it in f.items]
    return {"kind": "Program", "modules": modules}
