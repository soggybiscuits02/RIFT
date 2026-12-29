"""Tier-2 verification: RIR/AST -> SMT-LIB2 obligations for @verify
functions, checked with an external solver (z3 / bitwuzla) when one is
available on PATH. Tier-2 is strictly opt-in so `rift check` never
pays solver latency.

Honest v0.1 scope: linear integer arithmetic over params, req
consistency, and ens obligations where `ens` mentions only params
(and `res` when the body is a single top-level `ret expr`). Anything
outside the translatable subset is counted as `unsupported` rather
than silently dropped.
"""
from __future__ import annotations

import shutil
import subprocess


class _Unsupported(Exception):
    pass


def _smt_expr(expr, env, res_expr=None):
    k = expr.kind
    if k == "int":
        return str(expr.value)
    if k == "var":
        if expr.value == "res" and res_expr is not None:
            return _smt_expr(res_expr, env)
        if expr.value in env:
            return expr.value
        raise _Unsupported(expr.value)
    if k == "paren":
        return _smt_expr(expr.a, env, res_expr)
    if k == "unop":
        inner = _smt_expr(expr.a, env, res_expr)
        return f"(- {inner})" if expr.value == "-" else f"(not {inner})"
    if k == "binop":
        op = expr.value
        a = _smt_expr(expr.a, env, res_expr)
        b = _smt_expr(expr.b, env, res_expr)
        m = {"+": "+", "-": "-", "*": "*", "/": "div", "%": "mod",
             "==": "=", "!=": "distinct", "<": "<", "<=": "<=",
             ">": ">", ">=": ">=", "and": "and", "or": "or"}
        if op not in m:
            raise _Unsupported(op)
        return f"({m[op]} {a} {b})"
    raise _Unsupported(k)


def _single_ret_expr(decl):
    if len(decl.body) == 1 and decl.body[0].kind == "ret" and decl.body[0].expr is not None:
        return decl.body[0].expr
    return None


def emit_for_fn(prog, qname):
    sig = prog.fns.get(qname)
    decl = sig.decl if sig else None
    if decl is None:
        return {"symbol": qname, "error": "not found", "smt": ""}
    params = [p.name for p in decl.params]
    env = {n: n for n in params}
    res_expr = _single_ret_expr(decl)
    unsupported = 0
    lines = ["(set-logic QF_LIA)"]
    for n in params:
        lines.append(f"(declare-const {n} Int)")
    asserts = []
    for r in decl.reqs:
        try:
            asserts.append(_smt_expr(r, env))
        except _Unsupported:
            unsupported += 1
    goal_neg = []
    for e in decl.enss:
        try:
            goal_neg.append(f"(not {_smt_expr(e, env, res_expr)})")
        except _Unsupported:
            unsupported += 1
    for a in asserts:
        lines.append(f"(assert {a})")
    for g in goal_neg:
        lines.append(f"(assert {g})")
    lines.append("(check-sat)")
    has_goal = bool(goal_neg)
    return {"symbol": qname, "smt": "\n".join(lines) + "\n",
            "unsupported": unsupported, "obligations": len(asserts) + len(goal_neg),
            "has_goal": has_goal, "decl": decl}


def solve_smt(smt: str, timeout: int = 10):
    """Return (status, raw): status in proved|refuted|unknown|solver-missing."""
    solver = shutil.which("z3") or shutil.which("bitwuzla") or shutil.which("cvc5")
    if not solver:
        return "solver-missing", ""
    try:
        p = subprocess.run([solver, "-smt2", "-in"], input=smt,
                           capture_output=True, text=True, timeout=timeout)
        out = (p.stdout or "") + (p.stderr or "")
    except Exception as e:
        return "unknown", str(e)
    first = out.strip().splitlines()[0] if out.strip() else ""
    if first.startswith("unsat"):
        return "proved", out
    if first.startswith("sat"):
        return "refuted", out
    return "unknown", out


def prove_program(prog, only_marked=True):
    results = []
    for qname, sig in sorted(prog.fns.items()):
        decl = sig.decl
        if decl is None:
            continue
        attrs = {a.name: a for a in decl.attrs}
        is_verify = "verify" in attrs
        is_total = "total" in attrs
        if only_marked and not (is_verify or is_total):
            continue
        entry = emit_for_fn(prog, qname)
        status = "skipped"
        if is_verify and entry.get("smt"):
            status, _raw = solve_smt(entry["smt"])
        issues = []
        if is_total:
            dec_args = attrs["total"].args
            if "dec" not in dec_args and not dec_args:
                issues.append("E220: @total without decreasing variant (dec ...)")
                status = "failed"
        results.append({"symbol": qname, "status": status,
                        "obligations": entry.get("obligations", 0),
                        "unsupported": entry.get("unsupported", 0),
                        "has_goal": entry.get("has_goal", False),
                        "issues": issues, "smt": entry.get("smt", "")})
    return results
