"""Runtime contract evaluator for req/ens clauses.

Tier-0 proves what the interval lattice can; the rest is enforced
here at call boundaries (and by the Tier-1 fuzzer). `old(x)` reads the
pre-call snapshot; `res` is the result value inside `ens`.
"""
from __future__ import annotations

from .runtime import RiftTrap, fmt_value


class ContractViolation(RiftTrap):
    pass


def eval_contract(expr, env: dict, sym: str, kind: str):
    try:
        v = _eval(expr, env, sym)
    except RiftTrap:
        raise
    except Exception as e:  # division, index, type errors inside contract
        raise ContractViolation(
            "E171", f"{kind} evaluation error: {e}", sym,
            detail={"kind": kind, "line": expr.span.line})
    if not v:
        raise ContractViolation(
            "E171" if kind == "req" else "E172",
            f"{kind} violated", sym,
            detail={"kind": kind, "line": expr.span.line,
                    "bindings": {k: fmt_value(x)[:80] for k, x in list(env.items())[:24]
                                 if not k.startswith("__")}})
    return v


def _eval(expr, env, sym):
    k = expr.kind
    if k in ("int", "float", "str", "bool"):
        return expr.value
    if k == "none":
        return None
    if k == "var":
        if expr.value in env:
            return env[expr.value]
        if expr.value[:1].isupper():
            return ("__enum__", expr.value)
        raise RiftTrap("E102", f"contract: unknown '{expr.value}'", sym)
    if k == "old":
        inner = expr.items[0] if expr.items else None
        old = env.get("__old__", {})
        if inner is not None and inner.kind == "var":
            return old.get(inner.value, env.get(inner.value))
        raise RiftTrap("E102", "contract: old() needs a variable", sym)
    if k == "paren":
        return _eval(expr.a, env, sym)
    if k == "list":
        return [_eval(i, env, sym) for i in expr.items]
    if k == "dict":
        return {_eval(a, env, sym): _eval(b, env, sym) for a, b in expr.items}
    if k == "field":
        obj = _eval(expr.a, env, sym)
        if isinstance(obj, dict) and expr.value in obj:
            return obj[expr.value]
        raise RiftTrap("E151", f"contract: no field '{expr.value}'", sym)
    if k == "index":
        arr = _eval(expr.a, env, sym)
        idx = _eval(expr.b, env, sym)
        return arr[idx]
    if k == "range":
        lo = _eval(expr.a, env, sym)
        hi = _eval(expr.b, env, sym)
        return list(range(int(lo), int(hi) + (1 if expr.value == "..=" else 0)))
    if k == "unop":
        v = _eval(expr.a, env, sym)
        return (not v) if expr.value == "!" else -v
    if k == "binop":
        op = expr.value
        if op == "and":
            return bool(_eval(expr.a, env, sym)) and bool(_eval(expr.b, env, sym))
        if op == "or":
            return bool(_eval(expr.a, env, sym)) or bool(_eval(expr.b, env, sym))
        a = _eval(expr.a, env, sym)
        b = _eval(expr.b, env, sym)
        if op == "+":
            return a + b
        if op == "-":
            return a - b
        if op == "*":
            return a * b
        if op == "/":
            return a / b
        if op == "%":
            return a % b
        if op == "==":
            return a == b
        if op == "!=":
            return a != b
        if op == "<":
            return a < b
        if op == "<=":
            return a <= b
        if op == ">":
            return a > b
        if op == ">=":
            return a >= b
        if op == "&":
            return a & b
        if op == "^":
            return a ^ b
        raise RiftTrap("E199", f"contract: bad op {op}", sym)
    if k == "opt":
        _eval(expr.a, env, sym)  # propagation is a no-op in contract context
        return _eval(expr.a, env, sym)
    if k == "force":
        v = _eval(expr.a, env, sym)
        if v is None:
            raise RiftTrap("E150", "contract: force-unwrap of None", sym)
        return v
    if k == "call":
        callee = expr.a
        # x.len()
        if callee.kind == "field" and callee.value == "len":
            return len(_eval(callee.a, env, sym))
        if callee.kind == "var" and callee.value == "len" and expr.items:
            return len(_eval(expr.items[0], env, sym))
        if callee.kind == "var" and callee.value == "Some" and expr.items:
            return _eval(expr.items[0], env, sym)
        if callee.kind == "field" and callee.value == "contains" and expr.items:
            return _eval(expr.items[0], env, sym) in _eval(callee.a, env, sym)
        raise RiftTrap("E104", "contract: unsupported call", sym)
    raise RiftTrap("E199", f"contract: unsupported expression '{k}'", sym)
