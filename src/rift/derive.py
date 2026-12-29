"""``@derive(...)`` lowering: deterministic AST-to-AST desugaring.

``prepare_program`` calls :func:`expand_derives` before signatures are
registered, so generated functions flow through the ordinary Tier-0
checker, RIR lowering, interpreter, native/WASI C backend, cache keys,
and MCP tool schemas.  Source formatting is unaffected: expansion only
mutates the in-memory program prepared for checking/execution.

Supported traits on struct types (Eq/Hash/Json also work on
payload-less enum types; Cli on enums is rejected):

- ``Eq``   -> ``Type__eq(a, b)`` and ``a.eq(b)`` / ``a.equals(b)``
- ``Hash`` -> ``Type__hash(a)`` and ``a.hash()`` (deterministic FNV-1a
  over a canonical tagged encoding; see ``Machine._hash_value``)
- ``Json`` -> ``Type__to_json(a)``, ``Type__from_json(s)``,
  ``a.to_json()``, and ``Type.from_json(s)``
- ``Cli``  -> ``Type__to_cli(a)``, ``Type__from_cli(args)``,
  ``a.to_cli()``, and ``Type.from_cli(args)``.  Tokens are
  ``--field value`` pairs (declaration order from ``to_cli``; any
  order, each field exactly once, on input).  ``None`` is returned for
  unknown/missing flags or unparseable values.

Anything else (``Sql``, unknown traits, non-struct types, collisions
with hand-written ``Type__<trait>`` functions) is an ``E180``
diagnostic rather than a silent no-op.
"""
from __future__ import annotations

import copy

from .ast_nodes import Expr, FnDef, Param, Pattern, Stmt, TyRef

SUPPORTED_TRAITS = ("Eq", "Hash", "Json", "Cli")
_CANONICAL = {t.lower(): t for t in SUPPORTED_TRAITS}

_INT_TYPES = {"u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64", "int"}
_FLOAT_TYPES = {"f32", "f64", "float"}
_PRIMITIVES = _INT_TYPES | _FLOAT_TYPES | {"bool", "str", "bytes", "void"}

# method spelling -> generated-function suffix / trait
METHOD_SUFFIX = {
    "eq": "eq",
    "equals": "eq",
    "hash": "hash",
    "to_json": "to_json",
    "from_json": "from_json",
    "to_cli": "to_cli",
    "from_cli": "from_cli",
}
TRAIT_FOR_METHOD = {
    "eq": "Eq",
    "equals": "Eq",
    "hash": "Hash",
    "to_json": "Json",
    "from_json": "Json",
    "to_cli": "Cli",
    "from_cli": "Cli",
}
STATIC_METHODS = {"from_json", "from_cli"}
INSTANCE_METHODS = {"eq", "equals", "hash", "to_json", "to_cli"}


# ------------------------------------------------------------------- AST utils
def _expr(kind, span, value=None, a=None, b=None, items=None, args=None,
          params=None, body=None):
    return Expr(kind=kind, span=span, value=value, a=a, b=b,
                items=items or [], args=args or [], params=params or [],
                body=body)


def _var(name, span):
    return _expr("var", span, name)


def _field(obj, name, span):
    return _expr("field", span, name, a=obj)


def _call(callee, args, span, typeargs=None):
    return _expr("call", span, None, a=callee, items=list(args),
                 args=list(typeargs or []))


def _dotted(name, args, span, typeargs=None):
    parts = name.split(".")
    expr = _var(parts[0], span)
    for part in parts[1:]:
        expr = _field(expr, part, span)
    return _call(expr, args, span, typeargs)


def _binop(op, a, b, span):
    return _expr("binop", span, op, a=a, b=b)


def _str(text, span):
    return _expr("str", span, text)


def _int(value, span):
    return _expr("int", span, value)


def _float(value, span):
    return _expr("float", span, value)


def _bool(value, span):
    return _expr("bool", span, value)


def _none(span):
    return _expr("none", span, None)


def _ret(expr, span):
    return Stmt(kind="ret", span=span, expr=expr)


def _let(name, ty, expr, span, mut=False):
    return Stmt(kind="let", span=span, name=name, ty=ty, expr=expr, mut=mut)


def _assign(name, expr, span):
    return Stmt(kind="assign", span=span, target=_var(name, span), expr=expr)


def _expr_stmt(expr, span):
    return Stmt(kind="expr", span=span, expr=expr)


def _if(cond, then, els, span):
    return Stmt(kind="if", span=span, cond=cond, then=list(then),
                els=list(els or []))


def _ty(name, span, args=None, opt=False):
    return TyRef(name=name, args=list(args or []), own="", opt=opt, span=span)


def _copy_ty(ty):
    out = copy.deepcopy(ty)
    out.own = ""
    return out


def _unopt(ty):
    out = _copy_ty(ty)
    out.opt = False
    return out


def _type_spec(ty):
    """JSON type-argument text for a TyRef, e.g. ``[Item]`` / ``u64``."""
    base = _unopt(ty)
    if base.name == "list" and base.args:
        return "[" + _type_spec(base.args[0]) + "]"
    if base.name == "enum":
        return "enum"
    return base.name


def _param(name, ty, span):
    return Param(name=name, ty=ty, own="", attrs=[], span=span)


def _fn(name, pub, params, ret, body, span):
    return FnDef(name=name, pub=pub, params=params, generics=[], ret=ret,
                 effects=[], effect_span_end=0, reqs=[], enss=[], body=body,
                 attrs=[], span=span, kind="fn", title="")


# ------------------------------------------------------------------- registries
class _Registry:
    def __init__(self, files):
        self.structs = {}
        self.enums = {}
        self.aliases = {}
        for f in files.values():
            for it in f.items:
                tn = type(it).__name__
                if tn == "TypeDef" and it.kind == "struct":
                    self.structs[it.name] = it
                elif tn == "TypeDef" and it.kind == "alias":
                    self.aliases[it.name] = it
                elif tn == "EnumDef":
                    self.enums[it.name] = it

    def enum_variants(self, ty):
        if ty.name == "enum":
            return [a for a in ty.args if isinstance(a, str)]
        decl = self.enums.get(ty.name)
        return list(decl.variants) if decl else []

    def is_enum(self, ty):
        return ty.name == "enum" or ty.name in self.enums

    def cli_supported(self, ty, depth=0):
        if depth > 16:
            return False
        if ty.opt:
            return self.cli_supported(_unopt(ty), depth + 1)
        if ty.name in _PRIMITIVES:
            return ty.name != "void"
        if ty.name == "list":
            return bool(ty.args) and self.cli_supported(ty.args[0], depth + 1)
        if self.is_enum(ty):
            return bool(self.enum_variants(ty))
        if ty.name in self.structs:
            return True  # carried as one JSON token
        alias = self.aliases.get(ty.name)
        if alias is not None and alias.base is not None:
            return self.cli_supported(alias.base, depth + 1)
        return False


# ------------------------------------------------------------------- Json / Eq / Hash
def _gen_eq(typedef):
    span = typedef.span
    if getattr(typedef, "kind", "") == "enum" or type(typedef).__name__ == "EnumDef":
        expr = _binop("==", _var("a", span), _var("b", span), span)
        params = [_param("a", _ty(typedef.name, span), span),
                  _param("b", _ty(typedef.name, span), span)]
        return _fn(f"{typedef.name}__eq", typedef.pub, params,
                   _ty("bool", span), [_ret(expr, span)], span)
    expr = _bool(True, span)
    for fname, _fty in typedef.fields:
        cmp_ = _binop("==", _field(_var("a", span), fname, span),
                      _field(_var("b", span), fname, span), span)
        expr = cmp_ if expr.kind == "bool" else _binop("and", expr, cmp_, span)
    params = [_param("a", _ty(typedef.name, span), span),
              _param("b", _ty(typedef.name, span), span)]
    return _fn(f"{typedef.name}__eq", typedef.pub, params,
               _ty("bool", span), [_ret(expr, span)], span)


def _gen_hash(typedef):
    span = typedef.span
    params = [_param("a", _ty(typedef.name, span), span)]
    body = [_ret(_call(_var("hash", span), [_var("a", span)], span), span)]
    return _fn(f"{typedef.name}__hash", typedef.pub, params,
               _ty("u64", span), body, span)


def _gen_to_json(typedef):
    span = typedef.span
    params = [_param("a", _ty(typedef.name, span), span)]
    body = [_ret(_dotted("json.encode", [_var("a", span)], span), span)]
    return _fn(f"{typedef.name}__to_json", typedef.pub, params,
               _ty("str", span), body, span)


def _gen_from_json(typedef):
    span = typedef.span
    params = [_param("s", _ty("str", span), span)]
    decode = _dotted("json.decode", [_var("s", span)], span,
                     typeargs=[typedef.name])
    body = [_ret(_expr("opt", span, "?", a=decode), span)]
    return _fn(f"{typedef.name}__from_json", typedef.pub, params,
               _ty(typedef.name, span, opt=True), body, span)


# ------------------------------------------------------------------- Cli
def _cli_default(reg, ty, span):
    if ty.opt:
        return _none(span)
    alias = reg.aliases.get(ty.name)
    if alias is not None and alias.base is not None:
        return _cli_default(reg, alias.base, span)
    if ty.name in _INT_TYPES:
        return _int(0, span)
    if ty.name in _FLOAT_TYPES:
        return _float(0.0, span)
    if ty.name == "bool":
        return _bool(False, span)
    if ty.name in ("str", "bytes"):
        return _str("", span)
    if ty.name == "list":
        return _expr("list", span, None, items=[])
    if reg.is_enum(ty):
        variants = reg.enum_variants(ty)
        return _var(variants[0], span) if variants else _none(span)
    if ty.name in reg.structs:
        decode = _dotted("json.decode", [_str("{}", span)], span,
                         typeargs=[ty.name])
        return _expr("force", span, "!", a=decode)
    return _none(span)


def _cli_assign(reg, local, ty, tok, span):
    """Statements: parse token ``tok`` into ``local`` or ``ret None``."""
    if ty.opt:
        inner = _unopt(ty)
        return [_if(_binop("==", _var(tok, span), _str("null", span), span),
                    [_assign(local, _none(span), span)],
                    _cli_assign(reg, local, inner, tok, span), span)]
    alias = reg.aliases.get(ty.name)
    if alias is not None and alias.base is not None:
        return _cli_assign(reg, local, alias.base, tok, span)
    if ty.name == "bool":
        return [
            _if(_binop("!=", _var(tok, span), _str("true", span), span),
                [_if(_binop("!=", _var(tok, span), _str("false", span), span),
                     [_ret(_none(span), span)], [], span)], [], span),
            _assign(local, _binop("==", _var(tok, span), _str("true", span), span), span),
        ]
    if reg.is_enum(ty):
        variants = reg.enum_variants(ty)

        def chain(i):
            if i >= len(variants):
                return [_ret(_none(span), span)]
            v = variants[i]
            return [_if(_binop("==", _var(tok, span), _str(v, span), span),
                        [_assign(local, _var(v, span), span)],
                        chain(i + 1), span)]

        return chain(0)
    if ty.name in ("str", "bytes"):
        return [_assign(local, _var(tok, span), span)]
    if ty.name in _INT_TYPES or ty.name in _FLOAT_TYPES:
        decode = _dotted("json.decode", [_var(tok, span)], span,
                         typeargs=[ty.name])
        return [_assign(local, _expr("opt", span, "?", a=decode), span)]
    if ty.name == "list" or ty.name in reg.structs:
        decode = _dotted("json.decode", [_var(tok, span)], span,
                         typeargs=[_type_spec(ty)])
        return [_assign(local, _expr("opt", span, "?", a=decode), span)]
    return [_ret(_none(span), span)]


def _cli_token_expr(reg, ty, expr, span):
    """Expression producing the CLI token text for a value expression."""
    if ty.opt:
        return _dotted("json.encode", [expr], span)
    alias = reg.aliases.get(ty.name)
    if alias is not None and alias.base is not None:
        return _cli_token_expr(reg, alias.base, expr, span)
    if ty.name in _PRIMITIVES or reg.is_enum(ty):
        return _call(_var("str", span), [expr], span)
    return _dotted("json.encode", [expr], span)


def _gen_to_cli(reg, typedef):
    span = typedef.span
    params = [_param("a", _ty(typedef.name, span), span)]
    body = [_let("__cli_out", _ty("list", span, args=[_ty("str", span)]),
                 _expr("list", span, None, items=[]), span, mut=True)]
    for fname, fty in typedef.fields:
        flag = "--" + fname
        body.append(_expr_stmt(
            _call(_field(_var("__cli_out", span), "push", span),
                  [_str(flag, span)], span), span))
        fexpr = _field(_var("a", span), fname, span)
        if fty.opt:
            inner_tok = _cli_token_expr(reg, _unopt(fty), fexpr, span)
            body.append(_if(
                _binop("==", _copy_expr(fexpr), _none(span), span),
                [_expr_stmt(_call(_field(_var("__cli_out", span), "push", span),
                                  [_str("null", span)], span), span)],
                [_expr_stmt(_call(_field(_var("__cli_out", span), "push", span),
                                  [inner_tok], span), span)],
                span))
        else:
            body.append(_expr_stmt(
                _call(_field(_var("__cli_out", span), "push", span),
                      [_cli_token_expr(reg, fty, fexpr, span)], span), span))
    body.append(_ret(_var("__cli_out", span), span))
    return _fn(f"{typedef.name}__to_cli", typedef.pub, params,
               _ty("list", span, args=[_ty("str", span)]), body, span)


def _copy_expr(expr):
    return copy.deepcopy(expr)


def _gen_from_cli(reg, typedef):
    span = typedef.span
    pending = "__cli_pending"
    tok = "__cli_tok"
    body = [_let(pending, _ty("str", span), _str("", span), span, mut=True)]
    for fname, fty in typedef.fields:
        local = "__cli_" + fname
        body.append(_let(local, None, _cli_default(reg, fty, span), span, mut=True))
        body.append(_let("__cli_seen_" + fname, _ty("bool", span),
                         _bool(False, span), span, mut=True))

    def chain(i):
        if i >= len(typedef.fields):
            return [_ret(_none(span), span)]
        fname, fty = typedef.fields[i]
        flag = "--" + fname
        then = _cli_assign(reg, "__cli_" + fname, fty, tok, span)
        then.append(_assign("__cli_seen_" + fname, _bool(True, span), span))
        then.append(_assign(pending, _str("", span), span))
        return [_if(_binop("==", _var(pending, span), _str(flag, span), span),
                    then, chain(i + 1), span)]

    branches = []
    for fname, _fty in typedef.fields:
        flag = "--" + fname
        cond = _binop("==", _var(tok, span), _str(flag, span), span)
        branches.append((cond, [_assign(pending, _str(flag, span), span)]))

    def flag_chain(i):
        if i >= len(branches):
            return [_ret(_none(span), span)]
        cond, then = branches[i]
        return [_if(cond, then, flag_chain(i + 1), span)]

    loop_body = [_if(_binop("!=", _var(pending, span), _str("", span), span),
                     chain(0), flag_chain(0), span)]
    body.append(Stmt(kind="for", span=span, var=tok,
                     expr=_var("args", span), then=loop_body))
    body.append(_if(_binop("!=", _var(pending, span), _str("", span), span),
                    [_ret(_none(span), span)], [], span))
    for fname, _fty in typedef.fields:
        body.append(_if(_expr("unop", span, "!", a=_var("__cli_seen_" + fname, span)),
                        [_ret(_none(span), span)], [], span))
    ctor = _call(_var(typedef.name, span),
                 [_var("__cli_" + fname, span) for fname, _ in typedef.fields],
                 span)
    body.append(_ret(ctor, span))
    params = [_param("args", _ty("list", span, args=[_ty("str", span)]), span)]
    return _fn(f"{typedef.name}__from_cli", typedef.pub, params,
               _ty(typedef.name, span, opt=True), body, span)


_GENERATORS = {
    "Eq": _gen_eq,
    "Hash": _gen_hash,
    "Json": None,  # handled specially (pair of functions)
    "Cli": None,
}


def _generated_for(reg, typedef, trait):
    span = typedef.span
    if trait == "Eq":
        return [_gen_eq(typedef)]
    if trait == "Hash":
        return [_gen_hash(typedef)]
    if trait == "Json":
        return [_gen_to_json(typedef), _gen_from_json(typedef)]
    if trait == "Cli":
        return [_gen_to_cli(reg, typedef), _gen_from_cli(reg, typedef)]
    return []  # unreachable; validated by caller


# ------------------------------------------------------------------- expansion
def expand_derives(files):
    """Append generated functions to each FileAST; return diagnostics.

    Diagnostics are ``(code, sym, span, msg, have, need)`` tuples that
    ``prepare_program`` turns into checker ``Diagnostic`` objects.
    Idempotent for a given FileAST (generated fns are recognised by a
    ``_derived`` marker attribute).
    """
    errors = []
    reg = _Registry(files)
    existing = {}
    for f in files.values():
        for it in f.items:
            if type(it).__name__ == "FnDef":
                existing.setdefault(it.name, it)

    for mod, f in sorted(files.items()):
        generated = []
        for it in list(f.items):
            derive_attrs = [a for a in getattr(it, "attrs", []) if a.name == "derive"]
            if not derive_attrs:
                continue
            sym = f"{mod}::{it.name}"
            attr = derive_attrs[0]
            traits = []
            bad = []
            for a in derive_attrs:
                for raw in a.args:
                    canon = _CANONICAL.get(str(raw).lower())
                    if canon is None:
                        bad.append(str(raw))
                    elif canon not in traits:
                        traits.append(canon)
            for raw in bad:
                errors.append((
                    "E180", sym, attr.span,
                    f"unsupported @derive({raw})",
                    raw, "Eq, Hash, Json, Cli"))
            _tn = type(it).__name__
            _is_enum = _tn == "EnumDef"
            if not ((_tn == "TypeDef" and it.kind in ("struct", "enum")) or _is_enum):
                errors.append((
                    "E180", sym, attr.span,
                    "@derive is only supported on struct and enum types",
                    _tn, "struct or enum type"))
                continue
            for trait in traits:
                if trait == "Cli" and _is_enum:
                    errors.append((
                        "E180", sym, attr.span,
                        "@derive(Cli) is not supported on enum types",
                        "Cli on enum", "Eq, Hash, Json on enums"))
                    continue
                if trait == "Cli":
                    bad_fields = [fn for fn, ft in it.fields
                                  if not reg.cli_supported(ft)]
                    if bad_fields:
                        errors.append((
                            "E180", sym, attr.span,
                            f"@derive(Cli) cannot encode field(s): {', '.join(bad_fields)}",
                            ", ".join(bad_fields),
                            "str/int/float/bool/enum/list/struct/opt fields"))
                        continue
                if trait == "Hash":
                    bad_fields = [fn for fn, ft in getattr(it, "fields", []) if ft.name == "void"]
                    if bad_fields:
                        errors.append((
                            "E180", sym, attr.span,
                            f"@derive(Hash) cannot hash field(s): {', '.join(bad_fields)}",
                            ", ".join(bad_fields), "hashable fields"))
                        continue
                fns = _generated_for(reg, it, trait)
                skip = False
                for gen in fns:
                    prev = existing.get(gen.name)
                    if prev is not None and getattr(prev, "_derived", None) == (it.name, trait):
                        continue  # already expanded (idempotent re-prepare)
                    if prev is not None:
                        errors.append((
                            "E180", sym, attr.span,
                            f"@derive({trait}) generates '{gen.name}' but it is already defined",
                            gen.name, "rename the existing function"))
                        skip = True
                        break
                if skip:
                    continue
                for gen in fns:
                    if gen.name in existing:
                        continue
                    gen._derived = (it.name, trait)
                    existing[gen.name] = gen
                    generated.append(gen)
        f.items.extend(generated)
    return errors
