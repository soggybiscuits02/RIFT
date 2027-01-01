"""Deterministic scaffolding migrators: `rift import-py`, `rift
import-ts`, `rift migrate`.

These are honest v0.1 subset transpilers: constructs inside the
documented subset convert to idiomatic RIFT; anything else becomes a
`# TODO(rift-import)` comment in place so a human/agent finishes the
translation instead of guessing silently.
"""
from __future__ import annotations

import ast as pyast
import re


# ------------------------------------------------------------------ python
_PY_TYPE = {"int": "i64", "str": "str", "float": "f64", "bool": "bool",
            "bytes": "bytes", "list": "[u64]", "dict": "dict"}


def _py_ty(node):
    if node is None:
        return "u64"
    if isinstance(node, pyast.Constant) and node.value is None:
        return "void"
    if isinstance(node, pyast.Name):
        return _PY_TYPE.get(node.id, "u64")
    if isinstance(node, pyast.Subscript):
        base = node.value
        if isinstance(base, pyast.Name) and base.id == "list":
            return f"[{_py_ty(node.slice)}]"
        return "u64"
    return "u64"


def _py_expr(node, ind):
    pad = " " * ind
    if isinstance(node, pyast.Constant):
        v = node.value
        if isinstance(v, str):
            return repr(v).replace("'", '"')
        if v is True:
            return "true"
        if v is False:
            return "false"
        if v is None:
            return "None"
        return repr(v)
    if isinstance(node, pyast.Name):
        return node.id
    if isinstance(node, pyast.BinOp):
        op = {pyast.Add: "+", pyast.Sub: "-", pyast.Mult: "*",
              pyast.Div: "/", pyast.Mod: "%", pyast.FloorDiv: "/"}.get(type(node.op))
        if op:
            return f"{_py_expr(node.left, ind)} {op} {_py_expr(node.right, ind)}"
    if isinstance(node, pyast.UnaryOp) and isinstance(node.op, pyast.USub):
        return f"-{_py_expr(node.operand, ind)}"
    if isinstance(node, pyast.BoolOp):
        op = " and " if isinstance(node.op, pyast.And) else " or "
        return op.join(_py_expr(v, ind) for v in node.values)
    if isinstance(node, pyast.Compare) and len(node.ops) == 1:
        op = {pyast.Eq: "==", pyast.NotEq: "!=", pyast.Lt: "<",
              pyast.LtE: "<=", pyast.Gt: ">", pyast.GtE: ">="}.get(type(node.ops[0]))
        if op:
            return f"{_py_expr(node.left, ind)} {op} {_py_expr(node.comparators[0], ind)}"
    if isinstance(node, pyast.Call):
        fname = node.func.id if isinstance(node.func, pyast.Name) else None
        if fname == "print":
            args = ", ".join(_py_expr(a, ind) for a in node.args)
            return f"print({args})"
        if fname in ("len", "str", "int", "float"):
            m = {"len": "len", "str": "str", "int": "i64", "float": "f64"}[fname]
            arg = _py_expr(node.args[0], ind) if node.args else "0"
            return f"{m}({arg})" if fname == "len" else arg
        if fname:
            args = ", ".join(_py_expr(a, ind) for a in node.args)
            return f"{fname}({args})"
    if isinstance(node, pyast.Attribute):
        base = _py_expr(node.value, ind)
        if node.attr == "append":
            return f"{base}.push"
        return f"{base}.{node.attr}"
    if isinstance(node, pyast.Subscript):
        return f"{_py_expr(node.value, ind)}[{_py_expr(node.slice, ind)}]"
    if isinstance(node, pyast.List):
        return "[" + ", ".join(_py_expr(e, ind) for e in node.elts) + "]"
    if isinstance(node, pyast.IfExp):
        return f"(if {_py_expr(node.test, ind)}: {_py_expr(node.body, ind)})"
    raise ValueError(f"unsupported python expression: {type(node).__name__}")


_MUTABLE_NAMES: set = set()
_BOUND_NAMES: set = set()


def _py_stmts(stmts, ind, out):
    pad = " " * ind
    for st in stmts:
        try:
            if isinstance(st, pyast.Return):
                if st.value is None:
                    out.append(f"{pad}ret")
                else:
                    out.append(f"{pad}ret {_py_expr(st.value, ind)}")
            elif isinstance(st, pyast.Assign) and len(st.targets) == 1 \
                    and isinstance(st.targets[0], pyast.Name):
                _nm = st.targets[0].id
                if _nm in _BOUND_NAMES:
                    out.append(f"{pad}{_nm} = {_py_expr(st.value, ind)}")
                else:
                    _BOUND_NAMES.add(_nm)
                    _kw = "mut" if _nm in _MUTABLE_NAMES else "let"
                    out.append(f"{pad}{_kw} {_nm} = {_py_expr(st.value, ind)}")
            elif isinstance(st, pyast.AugAssign) and isinstance(st.target, pyast.Name):
                op = {pyast.Add: "+", pyast.Sub: "-", pyast.Mult: "*"}.get(type(st.op), "+")
                name = st.target.id
                out.append(f"{pad}{name} = {name} {op} {_py_expr(st.value, ind)}")
            elif isinstance(st, pyast.Expr):
                out.append(f"{pad}{_py_expr(st.value, ind)}")
            elif isinstance(st, pyast.If):
                out.append(f"{pad}if {_py_expr(st.test, ind)}:")
                _py_stmts(st.body, ind + 2, out)
                if st.orelse:
                    out.append(f"{pad}else:")
                    _py_stmts(st.orelse, ind + 2, out)
            elif isinstance(st, pyast.For) and isinstance(st.target, pyast.Name):
                out.append(f"{pad}for {st.target.id} in {_py_expr(st.iter, ind)}:")
                _py_stmts(st.body, ind + 2, out)
            elif isinstance(st, pyast.While):
                out.append(f"{pad}while {_py_expr(st.test, ind)}:")
                _py_stmts(st.body, ind + 2, out)
            elif isinstance(st, pyast.Assert):
                out.append(f"{pad}assert {_py_expr(st.test, ind)}")
            elif isinstance(st, pyast.Pass):
                out.append(f"{pad}let _unit: u64 = 0")
            else:
                out.append(f"{pad}# TODO(rift-import): unsupported python "
                           f"{type(st).__name__} (line {st.lineno})")
        except ValueError as e:
            out.append(f"{pad}# TODO(rift-import): {e}")


def import_py(src: str) -> str:
    tree = pyast.parse(src)
    out = ["# generated by `rift import-py` (subset transpiler; see docs/spec.md)"]
    for node in tree.body:
        if isinstance(node, pyast.FunctionDef):
            global _MUTABLE_NAMES, _BOUND_NAMES
            _MUTABLE_NAMES = set()
            _BOUND_NAMES = {a.arg for a in node.args.args}
            for _n in pyast.walk(node):
                if isinstance(_n, pyast.AugAssign) and isinstance(_n.target, pyast.Name):
                    _MUTABLE_NAMES.add(_n.target.id)
            _seen_assign: set = set()
            for _n in pyast.walk(node):
                if isinstance(_n, pyast.Assign):
                    for _t in _n.targets:
                        if isinstance(_t, pyast.Name):
                            if _t.id in _seen_assign:
                                _MUTABLE_NAMES.add(_t.id)
                            _seen_assign.add(_t.id)
            params = ", ".join(f"{a.arg}: {_py_ty(a.annotation)}"
                               for a in node.args.args)
            ret = node.returns
            body: list = []
            _py_stmts(node.body, 2, body)
            ret_ty = f" -> {_py_ty(ret)}" if ret is not None else ""
            uses_io = any("print(" in ln for ln in body)
            eff = " !IO" if uses_io else ""
            out.append(f"fn {node.name}({params}){ret_ty}{eff}:")
            out.extend(body)
            out.append("")
        elif isinstance(node, pyast.ClassDef):
            out.append(f"# TODO(rift-import): class {node.name} -> type (manual)")
            for sub in node.body:
                if isinstance(sub, pyast.FunctionDef):
                    body = []
                    _py_stmts(sub.body, 2, body)
                    out.append(f"# method -> fn {sub.name}")
            out.append("")
        else:
            body = []
            _py_stmts([node], 0, body)
            out.extend(body)
    return "\n".join(out).rstrip() + "\n"


# ------------------------------------------------------------------ typescript
_TS_TYPE = {"string": "str", "number": "f64", "boolean": "bool",
            "int": "i64", "void": "void"}


def _ts_ty(t: str) -> str:
    t = (t or "").strip()
    if t.endswith("[]"):
        return f"[{_ts_ty(t[:-2])}]"
    return _TS_TYPE.get(t, "u64")


def import_ts(src: str) -> str:
    out = ["// generated by `rift import-ts` (subset transpiler; see docs/spec.md)"]
    fn_pat = re.compile(
        r"function\s+(\w+)\s*\(([^)]*)\)\s*(?::\s*([\w\[\]|]+))?\s*\{([^}]*)\}", re.S)
    for m in fn_pat.finditer(src):
        name, params_raw, ret_raw, body_raw = m.groups()
        params = []
        for p in params_raw.split(","):
            p = p.strip()
            if not p:
                continue
            if ":" in p:
                pn, pt = p.split(":", 1)
                params.append(f"{pn.strip()}: {_ts_ty(pt)}")
            else:
                params.append(f"{p}: u64")
        ret = f" -> {_ts_ty(ret_raw)}" if ret_raw and ret_raw != "void" else ""
        body_lines = []
        uses_io = "console.log" in body_raw
        for ln in body_raw.splitlines():
            ln = ln.strip().rstrip(";")
            if not ln:
                continue
            ln = ln.replace("console.log(", "print(")
            ln = re.sub(r"^(const|let)\s+", "let ", ln)
            if ln.startswith("return "):
                ln = "ret " + ln[len("return "):]
            elif ln == "return":
                ln = "ret"
            body_lines.append("  " + ln)
        eff = " !IO" if uses_io else ""
        out.append(f"fn {name}({', '.join(params)}){ret}{eff}:")
        out.extend(body_lines)
        out.append("")
    rest = fn_pat.sub("", src)
    for ln in rest.splitlines():
        if "=>" in ln and re.search(r"(const|let)\s+\w+\s*=", ln):
            out.append(f"# TODO(rift-import): arrow function (manual): {ln.strip()}")
    return "\n".join(out).rstrip() + "\n"


# ------------------------------------------------------------------ migrate
MIGRATIONS = {
    "0.2.0": {"println": "print", "std::io": "IO"},
}


def migrate_source(src: str, to_version: str):
    rules = MIGRATIONS.get(to_version, {})
    count = 0
    for old, new in rules.items():
        src, n = re.subn(rf"\b{re.escape(old)}\b", new, src)
        count += n
    return src, count
