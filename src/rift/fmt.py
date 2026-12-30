"""Canonical formatter: one byte-exact text per AST.

This is an agent-economics feature, not cosmetics: deterministic
formatting maximises prompt/KV-cache reuse across turns and makes
content hashes stable. `rift fmt` is idempotent by construction.
"""
from __future__ import annotations

import json

from .ast_nodes import (Attr, EnumDef, Expr, FileAST, FnDef, Param, Pattern,
                        Stmt, TypeDef, TyRef)

_PREC = {"or": 1, "and": 2, "==": 3, "!=": 3, "<": 4, "<=": 4, ">": 4, ">=": 4,
         "+": 5, "-": 5, "*": 6, "/": 6, "%": 6, "&": 6, "^": 6, "..": 2, "..=": 2}


def _str_lit(s: str) -> str:
    if "\n" in s and '"""' not in s:
        return f'"""{s}"""'
    return json.dumps(s, ensure_ascii=False)


def format_type(ty) -> str:
    if ty is None:
        return "u64"
    prefix = ""
    if ty.own == "~":
        prefix = "~"
    elif ty.own == "own":
        prefix = "own "
    if ty.name == "list":
        inner = format_type(ty.args[0]) if ty.args else "any"
        out = f"{prefix}[{inner}]"
    elif ty.name == "enum":
        out = f"{prefix}enum[{', '.join(str(a) for a in ty.args)}]"
    elif ty.name == "vec" and len(ty.args) >= 2:
        out = f"{prefix}vec[{format_type(ty.args[0])}, {ty.args[1]}]"
    elif ty.name == "fn" and ty.args:
        params = ", ".join(format_type(a) for a in ty.args[:-1])
        out = f"{prefix}fn({params}) -> {format_type(ty.args[-1])}"
    else:
        out = prefix + ty.name
        if ty.args:
            parts = []
            for a in ty.args:
                if isinstance(a, TyRef):
                    parts.append(format_type(a))
                elif hasattr(a, "text"):
                    parts.append(a.text)
                else:
                    parts.append(str(a))
            out += f"[{', '.join(parts)}]"
    if ty.opt:
        out += "?"
    return out


def _prec(e: Expr) -> int:
    if e.kind == "binop":
        return _PREC.get(e.value, 5)
    if e.kind == "range":
        return 2
    if e.kind == "unop":
        return 7
    if e.kind in ("call", "index", "field", "opt", "force"):
        return 8
    return 9


def format_expr(e: Expr, ind: int = 0, ctx_prec: int = 0) -> str:
    out = _expr(e, ind)
    if _prec(e) < ctx_prec:
        return f"({out})"
    return out


def _expr(e: Expr, ind: int) -> str:
    k = e.kind
    sp = " " * ind
    if k == "int":
        return str(e.value)
    if k == "float":
        return repr(float(e.value))
    if k == "str":
        return _str_lit(e.value)
    if k == "bool":
        return "true" if e.value else "false"
    if k == "none":
        return "None"
    if k == "hole":
        return "???"
    if k == "var":
        return str(e.value)
    if k == "paren":
        return _expr(e.a, ind)
    if k == "old":
        inner = format_expr(e.items[0], ind) if e.items else ""
        return f"old({inner})"
    if k == "list":
        return "[" + ", ".join(format_expr(x, ind) for x in e.items) + "]"
    if k == "par":
        return "par [" + ", ".join(format_expr(x, ind) for x in e.items) + "]"
    if k == "await":
        return "await " + format_expr(e.a, ind, 8)
    if k == "dict":
        return "{" + ", ".join(
            f"{format_expr(a, ind)}: {format_expr(b, ind)}" for a, b in e.items) + "}"
    if k == "setlit":
        return "{" + ", ".join(format_expr(x, ind) for x in e.items) + "}"
    if k == "try":
        return "try " + format_expr(e.a, ind, 8)
    if k == "field":
        return f"{format_expr(e.a, ind, 8)}.{e.value}"
    if k == "index":
        return f"{format_expr(e.a, ind, 8)}[{format_expr(e.b, ind)}]"
    if k == "opt":
        return f"{format_expr(e.a, ind, 8)}?"
    if k == "force":
        return f"{format_expr(e.a, ind, 8)}!"
    if k == "unop":
        op = "not " if e.value == "!" and e.a.kind == "binop" else e.value
        return f"{op}{format_expr(e.a, ind, 7)}"
    if k == "binop":
        p = _PREC.get(e.value, 5)
        left = format_expr(e.a, ind, p)
        right_prec = p + (1 if e.value in ("-", "/", "%", "<", ">", "==", "!=") else 0)
        right = format_expr(e.b, ind, right_prec)
        return f"{left} {e.value} {right}"
    if k == "range":
        return f"{format_expr(e.a, ind, 3)}{e.value}{format_expr(e.b, ind, 3)}"
    if k == "call":
        callee = format_expr(e.a, ind, 8)
        typeargs = ""
        if e.args:
            typeargs = "[" + ", ".join(e.args) + "]"
        args = ", ".join(format_expr(x, ind) for x in e.items)
        return f"{callee}{typeargs}({args})"
    if k == "lambda":
        params = ", ".join(_param_text(p) for p in e.params)
        return f"|{params}| {format_expr(e.body, ind)}"
    if k == "match":
        return _match_text(e.a, e.items, ind)
    return "None"


def _param_text(p: Param) -> str:
    attrs = "".join(f"@{a.name} " for a in p.attrs)
    own = "~" if p.own == "~" else "own " if p.own == "own" else ""
    ty = f": {format_type(p.ty)}" if p.ty is not None else ""
    return f"{attrs}{own}{p.name}{ty}"


def _pattern_text(pat: Pattern) -> str:
    if pat.kind == "wild":
        return "_"
    if pat.kind == "str":
        return _str_lit(pat.value)
    if pat.kind == "bool":
        return "true" if pat.value else "false"
    if pat.kind == "none":
        return "None"
    if pat.kind == "float":
        return repr(float(pat.value))
    head = str(pat.value)
    if pat.args:
        return f"{head}({', '.join(_pattern_text(a) for a in pat.args)})"
    return head


def _match_text(subject, cases, ind: int) -> str:
    pad = " " * ind
    head = f"match {format_expr(subject, ind)}:"
    lines = [head]
    for pat, payload, is_block in cases:
        cpad = " " * (ind + 2)
        if is_block:
            lines.append(f"{cpad}{_pattern_text(pat)}:")
            sub = format_stmts(payload, ind + 4)
            lines.extend(sub)
        else:
            lines.append(f"{cpad}{_pattern_text(pat)} -> {format_expr(payload, ind + 2)}")
    return "\n".join(lines)


def format_stmts(stmts, ind: int) -> list:
    lines = []
    for st in stmts:
        lines.extend(_stmt(st, ind))
    return lines


def _stmt(st: Stmt, ind: int) -> list:
    pad = " " * ind
    k = st.kind
    if k == "let":
        own = "~" if st.own == "~" else "own " if st.own == "own" else ""
        ty = f": {format_type(st.ty)}" if st.ty is not None else ""
        kw = "mut" if st.mut else "let"
        return [f"{pad}{kw} {own}{st.name}{ty} = {format_expr(st.expr, ind)}"]
    if k == "ret":
        if st.expr is None:
            return [f"{pad}ret"]
        return [f"{pad}ret {format_expr(st.expr, ind)}"]
    if k == "expr":
        return [f"{pad}{format_expr(st.expr, ind)}"]
    if k == "assert":
        return [f"{pad}assert {format_expr(st.expr, ind)}"]
    if k == "assign":
        return [f"{pad}{format_expr(st.target, ind)} = {format_expr(st.expr, ind)}"]
    if k == "if":
        lines = [f"{pad}if {format_expr(st.cond, ind)}:"]
        lines.extend(format_stmts(st.then, ind + 2))
        if st.els:
            if len(st.els) == 1 and st.els[0].kind == "if":
                sub = _stmt(st.els[0], ind)
                lines.append(f"{pad}else {sub[0][ind:]}")
                lines.extend(sub[1:])
            else:
                lines.append(f"{pad}else:")
                lines.extend(format_stmts(st.els, ind + 2))
        return lines
    if k == "while":
        lines = [f"{pad}while {format_expr(st.cond, ind)}:"]
        lines.extend(format_stmts(st.then, ind + 2))
        return lines
    if k == "for":
        lines = [f"{pad}for {st.var} in {format_expr(st.expr, ind)}:"]
        lines.extend(format_stmts(st.then, ind + 2))
        return lines
    if k == "with":
        lines = [f"{pad}with {format_expr(st.expr, ind)}:"]
        lines.extend(format_stmts(st.then, ind + 2))
        return lines
    if k == "match":
        return [pad + _match_text(st.expr, st.cases, ind)]
    return [f"{pad}# unsupported statement {k}"]


def _attr_text(a: Attr) -> str:
    if a.args:
        return f"@{a.name}(" + ", ".join(_str_lit(x) if " " in x or "\n" in x else x
                                         for x in a.args) + ")"
    return f"@{a.name}"


def format_item(it) -> str:
    lines = []
    for a in getattr(it, "attrs", []):
        lines.append(_attr_text(a))
    pub = "pub " if getattr(it, "pub", False) else ""
    tn = type(it).__name__
    if tn == "FnDef":
        if it.kind in ("test", "prop", "verify"):
            params = ""
            if it.params:
                params = "(" + ", ".join(_param_text(p) for p in it.params) + ")"
            lines.append(f'{pub}{it.kind} "{it.title or it.name}"{params}:')
            for r in it.reqs:
                lines.append(f"  req {format_expr(r, 2)}")
            for e in it.enss:
                lines.append(f"  ens {format_expr(e, 2)}")
            lines.extend(format_stmts(it.body, 2))
            return "\n".join(lines)
        generics = ""
        if it.generics:
            gs = ", ".join(f"{g}: {b}" if b else g for g, b in it.generics)
            generics = f"[{gs}]"
        params = "(" + ", ".join(_param_text(p) for p in it.params) + ")"
        ret = f" -> {format_type(it.ret)}" if it.ret is not None else ""
        eff = ""
        if it.effects:
            parts = []
            for e in it.effects:
                if e == "Err" and getattr(it, "err_ty", None) is not None:
                    parts.append(f"Err({format_type(it.err_ty)})")
                else:
                    parts.append(e)
            eff = " !" + ",".join(parts)
        _async = "async " if getattr(it, "is_async", False) else ""
        if getattr(it, "is_extern", False):
            lines.append(f"{pub}extern fn {it.name}{generics}{params}{ret}{eff}")
            return "\n".join(lines)
        lines.append(f"{pub}{_async}fn {it.name}{generics}{params}{ret}{eff}:")
        for r in it.reqs:
            lines.append(f"  req {format_expr(r, 2)}")
        for e in it.enss:
            lines.append(f"  ens {format_expr(e, 2)}")
        lines.extend(format_stmts(it.body, 2))
        return "\n".join(lines)
    if tn == "TypeDef":
        if it.kind == "struct":
            lines.append(f"{pub}type {it.name}:")
            for fname, fty in it.fields:
                lines.append(f"  {fname}: {format_type(fty)}")
        else:
            where = f" where {format_expr(it.where, 0)}" if it.where is not None else ""
            lines.append(f"{pub}type {it.name}: {format_type(it.base)}{where}")
        return "\n".join(lines)
    if tn == "EnumDef":
        lines.append(f"{pub}enum {it.name}:")
        for v in it.variants:
            lines.append(f"  {v}")
        return "\n".join(lines)
    return "\n".join(lines)


def format_file(f: FileAST) -> str:
    parts = []
    for path, tree, _sp in f.imports:
        if tree:
            parts.append(f"use {path}/{{{', '.join(tree)}}}")
        else:
            parts.append(f"use {path}")
    body = [format_item(it) for it in f.items]
    out = ""
    if parts:
        out += "\n".join(parts) + "\n"
        if body:
            out += "\n"
    out += "\n\n".join(body)
    if out and not out.endswith("\n"):
        out += "\n"
    return out


def format_source(src: str, module: str = "main") -> str:
    from .parser import parse_source
    # Preserve a shebang line so `#!/usr/bin/env rift run` scripts stay
    # directly executable after formatting.
    prefix = ""
    if src.startswith("#!"):
        nl = src.find("\n")
        if nl == -1:
            return src if src.endswith("\n") else src + "\n"
        prefix, src = src[:nl + 1], src[nl + 1:]
    return prefix + format_file(parse_source(src, module))
