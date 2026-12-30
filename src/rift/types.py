"""Tier-0 static checker: HM-lite inference + interval/length lattice +
effect & @secret-taint flow + second-class ~T escape + own-move checks.

Linear-time abstract interpretation — no solver. Anything this tier
cannot prove cheaply becomes a runtime check (Tier 1) or an opt-in
Tier-2 SMT obligation (@verify). Diagnostics are NDJSON-ready.
"""
from __future__ import annotations

import json
from collections import namedtuple
from dataclasses import dataclass, field

from .ast_nodes import Expr, FnDef, Pattern
from .lexer import Span

INF = float("inf")
ANY_I = (-10**30, 10**30)

ALL_EFFECTS = {"FS", "Net", "IO", "Log", "Clock", "Rand", "Unsafe", "Err", "Crypto", "Env"}
SINK_EFFECTS = {"IO", "Net", "FS", "Log"}
MUTATING_CAP_OPS = {"fs.write", "net.post", "http.post"}


@dataclass
class Diagnostic:
    id: str
    sym: str
    span: Span
    msg: str
    have: str = ""
    need: str = ""
    fix_ins: str = None
    fix_at: int = None
    candidates: list = None

    def to_agent(self, file: str) -> str:
        d = {"id": self.id, "loc": f"{file}:{self.span.line}:{self.span.col}",
             "sym": self.sym, "msg": self.msg, "have": self.have, "need": self.need}
        if self.fix_ins is not None:
            d["fix"] = {"line": self.span.line, "col": self.span.col,
                        "offset": self.fix_at if self.fix_at is not None else self.span.start,
                        "ins": self.fix_ins}
        if self.candidates:
            d["candidates"] = self.candidates
        return json.dumps(d, separators=(",", ":"), ensure_ascii=False)

    def human(self, file: str) -> str:
        return (f"{file}:{self.span.line}:{self.span.col}: {self.id} {self.msg}"
                + (f"  have={self.have} need={self.need}" if self.have or self.need else ""))


# Ty tuples: ('int',signed,bits) ('float',bits) ('bool',) ('str',) ('bytes',)
# ('void',) ('var',id) ('list',e) ('opt',e) ('struct',name)
# ('enum',name,(variants...)) ('refined',base,(lo,hi),min_len,name)
# ('vec',elem,n) ('any',) ('fn',params,ret)
def _ty_has_var(t) -> bool:
    """True when a checker Ty mentions a generic type variable."""
    if isinstance(t, tuple):
        if len(t) == 2 and t[0] == "var" and isinstance(t[1], int):
            return True
        return any(_ty_has_var(x) for x in t)
    if isinstance(t, list):
        return any(_ty_has_var(x) for x in t)
    return False


def ty_str(t) -> str:
    if t is None:
        return "?"
    k = t[0]
    if k == "int":
        return ("i" if t[1] else "u") + str(t[2])
    if k == "float":
        return f"f{t[1]}"
    if k in ("bool", "str", "bytes", "void", "any"):
        return "any" if k == "any" else k
    if k == "var":
        return f"'t{t[1]}"
    if k == "list":
        return f"[{ty_str(t[1])}]"
    if k == "opt":
        return f"{ty_str(t[1])}?"
    if k == "struct":
        return t[1]
    if k == "enum":
        return t[1]
    if k == "refined":
        return t[4] or ty_str(t[1])
    if k == "vec":
        return f"vec[{ty_str(t[1])}, {t[2]}]"
    if k == "mutex":
        return f"Mutex[{ty_str(t[1])}, @lvl({t[2]})]"
    if k == "task":
        return f"Task[{ty_str(t[1])}]"
    if k == "fn":
        return f"fn({', '.join(ty_str(p) for p in t[1])}) -> {ty_str(t[2])}"
    if k == "dict":
        return f"Map[{ty_str(t[1])}, {ty_str(t[2])}]"
    if k == "set":
        return f"Set[{ty_str(t[1])}]"
    if k == "result":
        return f"Result[{ty_str(t[1])}, {ty_str(t[2])}]"
    return str(t)


T_ANY = ("any",)
T_VOID = ("void",)
T_BOOL = ("bool",)
T_STR = ("str",)
T_BYTES = ("bytes",)
T_U64 = ("int", False, 64)
T_I64 = ("int", True, 64)
T_F64 = ("float", 64)

# @derive method spelling -> generated suffix / trait (see derive.py)
DERIVE_METHOD_SUFFIX = {
    "eq": "eq", "equals": "eq", "hash": "hash",
    "to_json": "to_json", "from_json": "from_json",
    "to_cli": "to_cli", "from_cli": "from_cli",
}
DERIVE_TRAIT_FOR_METHOD = {
    "eq": "Eq", "equals": "Eq", "hash": "Hash",
    "to_json": "Json", "from_json": "Json",
    "to_cli": "Cli", "from_cli": "Cli",
}
DERIVE_STATIC_METHODS = {"from_json", "from_cli"}
_JSON_PRIMS = {
    "u8": ("int", False, 8), "u16": ("int", False, 16),
    "u32": ("int", False, 32), "u64": T_U64,
    "i8": ("int", True, 8), "i16": ("int", True, 16),
    "i32": ("int", True, 32), "i64": T_I64, "int": T_I64,
    "f32": ("float", 32), "f64": T_F64, "float": T_F64,
    "bool": T_BOOL, "str": T_STR, "bytes": T_BYTES, "void": T_VOID,
}


def is_int(t) -> bool:
    return t and t[0] == "int"


def int_bounds(t):
    if t[0] == "refined" and is_int(t[1]):
        return t[2]
    if t[0] == "int":
        bits = t[2]
        return (-(1 << (bits - 1)), (1 << (bits - 1)) - 1) if t[1] else (0, (1 << bits) - 1)
    return ANY_I


def base_of(t):
    return t[1] if t and t[0] == "refined" else t


@dataclass
class ValInfo:
    ty: tuple = T_ANY
    own: str = "arc"            # arc | own | ~
    taint: str = "public"       # public | secret
    interval: tuple = None      # (lo, hi) inclusive, may use +-10**30
    lt_len_of: set = field(default_factory=set)
    min_len: int = 0
    moved: bool = False
    mutable: bool = True

    @classmethod
    def of(cls, ty, own="arc", taint="public"):
        v = cls(ty=ty, own=own, taint=taint)
        b = base_of(ty)
        if is_int(b):
            v.interval = int_bounds(ty)
        if ty and ty[0] == "refined":
            v.min_len = ty[3]
        return v

    def clone(self):
        return ValInfo(self.ty, self.own, self.taint, self.interval,
                       set(self.lt_len_of), self.min_len, self.moved, self.mutable)


def iv_join(a, b):
    if a is None:
        return b
    if b is None:
        return a
    return (min(a[0], b[0]), max(a[1], b[1]))


def iv_meet(a, b):
    if a is None:
        return b
    if b is None:
        return a
    lo, hi = max(a[0], b[0]), min(a[1], b[1])
    return (lo, hi) if lo <= hi else None


FnSig = namedtuple("FnSig", ["params", "ret", "effects", "ret_own", "decl", "err_ty"],
                   defaults=[None])
# params: [(name, Ty, own, secret)]


class Program:
    """Whole-program symbol tables shared by checker, RIR and runtime."""

    def __init__(self):
        self.structs: dict = {}     # name -> {field: Ty}
        self.struct_fields: dict = {}  # name -> [(field, Ty)]
        self.enums: dict = {}       # name -> [variants]
        self.refined: dict = {}     # name -> Ty (refined tuple)
        self.fns: dict = {}         # qualified "mod::name" -> FnSig
        self.fn_by_short: dict = {}  # name -> qualified
        self.modules: dict = {}     # module -> FileAST


def _walk(obj):
    """Yield every Expr/Stmt node under an AST fragment."""
    if obj is None:
        return
    tn = type(obj).__name__
    if tn in ("Expr", "Stmt"):
        yield obj
        for v in vars(obj).values():
            yield from _walk(v)
    elif isinstance(obj, (list, tuple)):
        for x in obj:
            yield from _walk(x)


def _root_var(expr):
    """Root variable name of a field/index/paren chain, or None."""
    while expr is not None and expr.kind in ("field", "index", "paren"):
        expr = expr.a
    if expr is not None and expr.kind == "var":
        return expr.value
    return None


class Checker:
    def __init__(self, prog: Program):
        self.prog = prog
        self.diags: list[Diagnostic] = []
        self.next_var = 0
        self.subst: dict = {}
        self.proven_safe: set = set()   # span.start of proven Index exprs
        self.pattern_kinds: dict = {}   # span.start -> resolved variant-pattern kind (lowerer)
        self.fn_field_calls: set = set()  # span.start of b.f(...) fn-field calls (lowerer)
        self.slot_modes: dict = {}      # "mod::fn" -> {slot: own}
        self.cur_sym = ""
        self.cur_ret = T_VOID
        self.cur_effect_end = 0
        self.generic_map: dict = {}
        self.held_locks: list = []          # static @lvl stack (Tier-0)
        self.hole_expected = None
        self.cur_is_async = False
        self._await_stmt_ok = False
        self.mutex_levels: dict = {}        # Mutex() construction span.start -> level
        self._summary_cache: dict = {}
        self._register_builtins()

    # ------------------------------------------------------------ setup
    def _register_builtins(self):
        def sig(params, ret, effs):
            return FnSig([(f"p{i}", t, "arc", False) for i, t in enumerate(params)],
                         ret, set(effs), "arc", None)
        B = {
            "print": sig([T_ANY], T_VOID, ["IO"]),
            "log.info": sig([T_ANY], T_VOID, ["Log"]),
            "fs.read": sig([T_STR], T_STR, ["FS"]),
            "fs.write": sig([T_STR, T_ANY], T_VOID, ["FS"]),
            "fs.exists": sig([T_STR], T_BOOL, ["FS"]),
            "net.get": sig([T_STR], T_STR, ["Net"]),
            "net.post": sig([T_STR, T_ANY], T_STR, ["Net"]),
            "http.get": sig([T_STR], T_STR, ["Net"]),
            "http.post": sig([T_STR, T_ANY], T_STR, ["Net"]),
            "clock.now": sig([], T_U64, ["Clock"]),
            "rand.int": sig([T_U64, T_U64], T_U64, ["Rand"]),
            "rand.float": sig([], T_F64, ["Rand"]),
            "env": sig([T_STR], T_STR, ["IO"]),
            "json.encode": sig([T_ANY], T_STR, []),
            "json.decode": sig([T_STR], T_ANY, []),
            "len": sig([T_ANY], T_U64, []),
            "hash": sig([T_ANY], T_U64, []),
            "redact": sig([T_ANY], T_ANY, []),
            "str": sig([T_ANY], T_STR, []),
            "abort": sig([T_STR], T_VOID, ["Unsafe"]),
        }
        for name, s in B.items():
            self.prog.fns[f"std::{name}"] = s

    def fresh(self):
        v = ("var", self.next_var)
        self.next_var += 1
        return v

    def resolve(self, t):
        if t is None:
            return T_ANY
        if t[0] == "var" and t[1] in self.subst:
            return self.resolve(self.subst[t[1]])
        if t[0] == "list":
            return ("list", self.resolve(t[1]))
        if t[0] == "opt":
            return ("opt", self.resolve(t[1]))
        if t[0] == "refined":
            return ("refined", self.resolve(t[1]), t[2], t[3], t[4])
        if t[0] == "mutex":
            return ("mutex", self.resolve(t[1]), t[2])
        if t[0] == "task":
            return ("task", self.resolve(t[1]), t[2])
        if t[0] == "dict":
            return ("dict", self.resolve(t[1]), self.resolve(t[2]))
        if t[0] == "set":
            return ("set", self.resolve(t[1]))
        if t[0] == "result":
            return ("result", self.resolve(t[1]), self.resolve(t[2]))
        return t

    def diag(self, id_, sym, span, msg, have="", need="", fix_ins=None, fix_at=None,
             candidates=None):
        self.diags.append(Diagnostic(id_, sym, span, msg, have, need, fix_ins, fix_at,
                                     candidates))

    def _fn_candidates(self, module=None):
        """Did-you-mean names for E104: defined fn short names, current
        module first, deduped, capped -- the exact callable set an
        agent can pick from instead of re-hallucinating."""
        cur = module or (self.cur_sym.split("::")[0] if "::" in self.cur_sym else None)
        names = []
        seen = set()
        for q in sorted(self.prog.fns,
                        key=lambda q: (q.split("::")[0] != cur, q)):
            mod, _, short = q.rpartition("::")
            if module is not None and mod != module:
                continue
            if short not in seen:
                seen.add(short)
                names.append(short)
            if len(names) >= 64:
                break
        return names

    def _dotted_candidates(self, dotted):
        if "." in dotted:
            prefix = dotted.split(".", 1)[0]
            if prefix in self.prog.modules:
                return self._fn_candidates(prefix)
            std = sorted({q.rpartition("::")[2] for q in self.prog.fns
                          if q.startswith(f"std::{prefix}.")})
            if std:
                return std
        return self._fn_candidates()

    def _method_candidates(self, ot):
        """Valid method names on a closed user type (struct/enum):
        user fns taking it as first param + instance derive methods."""
        out = set()
        for q, sig in self.prog.fns.items():
            if sig.params and self.resolve(sig.params[0][1]) == ot:
                out.add(q.rpartition("::")[2])
        if ot[1] != "inline":
            for method in DERIVE_METHOD_SUFFIX:
                if method in DERIVE_STATIC_METHODS:
                    continue
                if self._derive_sig(ot[1], method) is not None:
                    out.add(method)
        return sorted(out)

    # ------------------------------------------------------------ types
    def tyref_to_ty(self, tr, mod_generic=None):
        if tr is None:
            return self.fresh()
        name = tr.name
        if tr.own == "~" and name == "list":
            inner = self.tyref_to_ty(tr.args[0], mod_generic) if tr.args else T_ANY
            base = ("list", inner)
            return base
        if name == "list":
            inner = self.tyref_to_ty(tr.args[0], mod_generic) if tr.args else T_ANY
            base = ("list", inner)
        elif name == "enum":
            base = ("enum", "inline", tuple(a for a in tr.args if isinstance(a, str)))
        elif name == "Mutex":
            elem = self.tyref_to_ty(tr.args[0], mod_generic) if tr.args else T_ANY
            level = 0
            for a in tr.args[1:]:
                text = getattr(a, "text", "") or ""
                if text.startswith("@lvl(") and text.endswith(")"):
                    try:
                        level = int(text[5:-1])
                    except ValueError:
                        level = 0
            base = ("mutex", elem, level)
        elif name == "Task":
            elem = self.tyref_to_ty(tr.args[0], mod_generic) if tr.args else T_ANY
            base = ("task", elem, ())
        elif name == "Map":
            kt = self.tyref_to_ty(tr.args[0], mod_generic) if len(tr.args) > 0 else T_ANY
            vt = self.tyref_to_ty(tr.args[1], mod_generic) if len(tr.args) > 1 else T_ANY
            self._check_key_ty(kt, tr.span)
            base = ("dict", kt, vt)
        elif name == "Set":
            elem = self.tyref_to_ty(tr.args[0], mod_generic) if tr.args else T_ANY
            self._check_key_ty(elem, tr.span)
            base = ("set", elem)
        elif name == "Result":
            rt = self.tyref_to_ty(tr.args[0], mod_generic) if len(tr.args) > 0 else T_ANY
            et = self.tyref_to_ty(tr.args[1], mod_generic) if len(tr.args) > 1 else T_ANY
            base = ("result", rt, et)
        elif name == "fn":
            parts = [self.tyref_to_ty(a, mod_generic) for a in tr.args
                     if type(a).__name__ == "TyRef"]
            if parts:
                base = ("fn", tuple(parts[:-1]), parts[-1])
            else:
                base = ("fn", (), T_ANY)
        elif name == "vec":
            elem = self.tyref_to_ty(tr.args[0], mod_generic) if tr.args else T_F64
            n = tr.args[1] if len(tr.args) > 1 and isinstance(tr.args[1], int) else 8
            base = ("vec", elem, n)
        elif name in ("u8", "u16", "u32", "u64"):
            base = ("int", False, int(name[1:]))
        elif name in ("i8", "i16", "i32", "i64"):
            base = ("int", True, int(name[1:]))
        elif name in ("f32", "f64"):
            base = ("float", int(name[1:]))
        elif name == "Ptr":
            base = ("ptr",)
        elif name == "bool":
            base = T_BOOL
        elif name == "str":
            base = T_STR
        elif name == "bytes":
            base = T_BYTES
        elif name == "void":
            base = T_VOID
        elif name in self.prog.refined:
            base = self.prog.refined[name]
        elif name in self.prog.enums:
            base = ("enum", name, tuple(self.prog.enums[name]))
        elif mod_generic and name in mod_generic:
            base = mod_generic[name]
        elif name in self.prog.structs:
            base = ("struct", name)
        else:
            # unknown named type: generic param or forward struct ref
            if name[:1].isupper() and len(name) <= 2:
                base = self.generic_map.setdefault(name, self.fresh())
            else:
                base = ("struct", name)
        if tr.opt:
            return ("opt", base)
        return base

    def unify(self, sym, a, b, span) -> tuple:
        a, b = self.resolve(a), self.resolve(b)
        if a == b:
            return a
        if a[0] == "any" or b[0] == "any":
            return a if b[0] == "any" else b
        if a[0] == "var":
            self.subst[a[1]] = b
            return b
        if b[0] == "var":
            self.subst[b[1]] = a
            return a
        ab, bb = base_of(a), base_of(b)
        if is_int(ab) and is_int(bb):
            return a if a[0] == "refined" else b if b[0] == "refined" else a
        if ab[0] == "float" and bb[0] == "float":
            return a
        if ab[0] == "float" and is_int(bb):
            return a
        if is_int(ab) and bb[0] == "float":
            return b
        if ab[0] == "list" and bb[0] == "list":
            return ("list", self.unify(sym, ab[1], bb[1], span))
        if ab[0] == "dict" and bb[0] == "dict":
            return ("dict", self.unify(sym, ab[1], bb[1], span),
                    self.unify(sym, ab[2], bb[2], span))
        if ab[0] == "set" and bb[0] == "set":
            return ("set", self.unify(sym, ab[1], bb[1], span))
        if ab[0] == "result" and bb[0] == "result":
            return ("result", self.unify(sym, ab[1], bb[1], span),
                    self.unify(sym, ab[2], bb[2], span))
        if ab[0] == "opt" and bb[0] == "opt":
            return ("opt", self.unify(sym, ab[1], bb[1], span))
        if ab[0] == "opt":
            return a
        if bb[0] == "opt":
            return b
        if ab[0] == "vec" and bb[0] == "vec":
            return a
        if ab[0] == "enum" and bb[0] == "enum":
            return a
        if ab[0] == "mutex" and bb[0] == "mutex":
            lvl = ab[2] or bb[2]
            if ab[2] and bb[2] and ab[2] != bb[2]:
                self.diag("E101", sym, span, "mutex lock-level mismatch",
                          have=f"@lvl({ab[2]})", need=f"@lvl({bb[2]})")
                return a
            return ("mutex", self.unify(sym, ab[1], bb[1], span), lvl)
        if ab[0] == "task" and bb[0] == "task":
            effs = tuple(sorted(set(ab[2]) | set(bb[2])))
            return ("task", self.unify(sym, ab[1], bb[1], span), effs)
        if ab[0] == "fn" and bb[0] == "fn":
            if len(ab[1]) != len(bb[1]):
                self.diag("E101", sym, span, "type mismatch",
                          have=ty_str(a), need=ty_str(b))
                return a
            ps = tuple(self.unify(sym, x, y, span) for x, y in zip(ab[1], bb[1]))
            return ("fn", ps, self.unify(sym, ab[2], bb[2], span))
        if ab[0] == "struct" and bb[0] == "struct" and ab[1] == bb[1]:
            return a
        self.diag("E101", sym, span, "type mismatch",
                  have=ty_str(a), need=ty_str(b))
        return a

    def check_refined_assign(self, sym, ann, val: ValInfo, span):
        """Plain value flowing into a refined type must be interval-provable."""
        if ann is None or ann[0] != "refined":
            return
        lo, hi = ann[2]
        if is_int(base_of(ann)) and val.interval is not None:
            if val.interval[0] < lo or val.interval[1] > hi:
                self.diag("E112", sym, span,
                          f"value range {val.interval} not provably within {ann[4] or 'refined'} [{lo}, {hi}]",
                          have=str(val.interval), need=f"{lo}..={hi}")
        if base_of(ann) == T_STR and ann[3] > 0 and val.min_len < ann[3]:
            self.diag("E112", sym, span,
                      "string length not provably > 0 for refined type",
                      have=f"len>={val.min_len}", need="len>0")

    # ------------------------------------------------------------ entry
    def _register_refined(self):
        if getattr(self, "_refined_done", False):
            return
        self._refined_done = True
        # build refined registry from alias where-clauses (ranges / len)
        for mod, f in self.prog.modules.items():
            for it in f.items:
                if type(it).__name__ == "TypeDef" and it.kind == "alias":
                    base = self.tyref_to_ty(it.base)
                    lo, hi, min_len = (int_bounds(base)[0], int_bounds(base)[1], 0) \
                        if is_int(base_of(base)) else (ANY_I[0], ANY_I[1], 0)
                    w = it.where
                    if w is not None and w.kind == "range":
                        if w.a.kind == "int":
                            lo = w.a.value
                        if w.b.kind == "int":
                            hi = w.b.value
                    elif w is not None and w.kind == "binop":
                        # _.len() > 0 style
                        if self._len_target(w) is not None:
                            op = w.value
                            k = w.b.value if w.b.kind == "int" else 0
                            if op in (">", ">="):
                                min_len = k + 1 if op == ">" else k
                        elif w.b.kind == "int" and w.a.kind == "var":
                            k = w.b.value
                            if w.value == ">":
                                lo = max(lo, k + 1)
                            elif w.value == ">=":
                                lo = max(lo, k)
                            elif w.value == "<":
                                hi = min(hi, k - 1)
                            elif w.value == "<=":
                                hi = min(hi, k)
                    self.prog.refined[it.name] = ("refined", base, (lo, hi), min_len, it.name)

    def _check_err_constraint(self, mod, decl):
        """`!Err(T)` constrains the error payload of a Result return."""
        et = getattr(decl, "err_ty", None)
        if et is None:
            return
        sym = f"{mod}::{decl.name}"
        declared = self.tyref_to_ty(et)
        sig = self.prog.fns.get(sym)
        ret = self.resolve(sig.ret) if sig else None
        if ret is None or ret[0] != "result":
            self.diag("E202", sym, decl.span,
                      "!Err(T) requires a Result[T, E] return type",
                      have=("void" if ret is None else ty_str(ret)),
                      need="Result[T, E]")
            return
        err_t = self.resolve(ret[2])
        d = self.resolve(declared)
        if err_t != d:
            self.diag("E202", sym, decl.span,
                      "!Err(T) payload differs from the Result error type",
                      have=ty_str(declared), need=ty_str(err_t))

    def check_program(self):
        self._register_refined()
        for mod, f in self.prog.modules.items():
            for it in f.items:
                if type(it).__name__ == "FnDef" and it.kind == "fn":
                    self._check_err_constraint(mod, it)
        for mod, f in self.prog.modules.items():
            for it in f.items:
                if type(it).__name__ == "FnDef" and it.kind == "fn":
                    self.check_fn(mod, it)
        for mod, f in self.prog.modules.items():
            for it in f.items:
                if type(it).__name__ == "FnDef" and it.kind in ("test", "prop", "verify"):
                    self.check_fn(mod, it)
        return self.diags

    def _check_equiv_attr(self, sym, mod, decl, a):
        # @equiv(ref): differential-equivalence declaration. Verified
        # by `rift equiv` (Tier-1 fuzz / Tier-2 prove); the checker
        # only validates that the target exists and the signatures
        # are interchangeable (same arity, equal concrete param tys).
        if not a.args:
            self.diag("E186", sym, decl.span,
                      "@equiv needs a reference function name",
                      have="missing target", need="@equiv(fn)")
            return
        if len(a.args) == 1:
            ref = a.args[0]
        elif len(a.args) == 2:
            ref = f"{a.args[0]}::{a.args[1]}"
        else:
            self.diag("E186", sym, decl.span,
                      f"malformed @equiv target '{' '.join(str(x) for x in a.args)}'",
                      have=" ".join(str(x) for x in a.args),
                      need="fn or mod::fn")
            return
        qname = ref if "::" in ref else f"{mod}::{ref}"
        if qname == sym:
            self.diag("E187", sym, decl.span,
                      "@equiv target is the function itself",
                      have=qname, need="a different fn to compare against")
            return
        ref_sig = self.prog.fns.get(qname)
        if ref_sig is None:
            self.diag("E186", sym, decl.span,
                      f"@equiv target '{qname}' not found",
                      have=qname, need="declared fn name (fn or mod::fn)")
            return
        own_sig = self.prog.fns.get(sym)
        own_params = own_sig.params if own_sig else []
        ref_params = ref_sig.params
        if len(own_params) != len(ref_params):
            self.diag("E187", sym, decl.span,
                      f"@equiv signature mismatch: '{sym}' takes "
                      f"{len(own_params)} params, '{qname}' takes {len(ref_params)}",
                      have=f"{len(own_params)} params",
                      need=f"{len(ref_params)} params")
            return
        for (on, oty, _oo, _os), (_rn, rty, _ro, _rs) in zip(own_params, ref_params):
            if _ty_has_var(oty) or _ty_has_var(rty):
                continue
            if oty != rty:
                self.diag("E187", sym, decl.span,
                          f"@equiv signature mismatch: param '{on}' is "
                          f"{ty_str(oty)} in '{sym}' but {ty_str(rty)} in '{qname}'",
                          have=ty_str(oty), need=ty_str(rty))
                return

    def check_fn(self, mod: str, decl: FnDef):
        sym = f"{mod}::{decl.name}"
        self.cur_sym = sym
        self.cur_is_async = bool(getattr(decl, "is_async", False))
        self._await_stmt_ok = False
        if self.cur_is_async and (decl.reqs or decl.enss):
            self.diag("E167", sym, decl.span,
                      "contracts (req/ens) on async fn are not supported yet; wrap the async fn in a plain fn",
                      have="req/ens on async fn", need="plain fn wrapper")
        for _c in list(decl.reqs) + list(decl.enss):
            if any(type(_n).__name__ == "Expr" and _n.kind == "await" for _n in _walk(_c)):
                self.diag("E167", sym, decl.span,
                          "await is not allowed inside req/ens contracts",
                          have="await in contract", need="plain contract expression")
                break
        for a in decl.attrs:
            if a.name == "equiv":
                self._check_equiv_attr(sym, mod, decl, a)
                break
        self.held_locks = []
        self.generic_map = {g: self.fresh() for g, _ in decl.generics}
        self.cur_effect_end = decl.effect_span_end
        # return type
        if decl.ret is None:
            ret_ty, ret_own = T_VOID, "arc"
        else:
            ret_own = "~" if decl.ret.own == "~" else "own" if decl.ret.own == "own" else "arc"
            ret_ty = self.tyref_to_ty(decl.ret, self.generic_map)
            if ret_own == "~":
                self.diag("E140", sym, decl.span,
                          "second-class borrow ~T cannot be a return type",
                          have="~T", need="T or own T", fix_ins="own T")
        self.cur_ret = ret_ty
        env: dict[str, ValInfo] = {}
        modes: dict = {}
        for p in decl.params:
            if p.ty is None:
                self.diag("E120", sym, p.span,
                          f"parameter '{p.name}' needs an explicit type (boundary signatures are explicit in RIFT)",
                          have="inferred", need="explicit type")
                ty = self.fresh()
            else:
                ty = self.tyref_to_ty(p.ty, self.generic_map)
            own = "~" if p.own == "~" else "own" if p.own == "own" else "arc"
            v = ValInfo.of(ty, own=own, taint="secret" if p.secret else "public")
            v.mutable = False
            env[p.name] = v
            modes[p.name] = own
        self._contract_ctx = "req"
        for r in decl.reqs:
            self.check_expr(r, env, set(decl.effects) if decl.kind == "fn" else set(ALL_EFFECTS))
            self.apply_predicate(r, env, True)
        self._contract_ctx = "ens"
        for e in decl.enss:
            eenv = dict(env)
            eenv["res"] = ValInfo.of(ret_ty)
            self.check_expr(e, eenv, set(decl.effects) if decl.kind == "fn" else set(ALL_EFFECTS))
        self._contract_ctx = None
        if getattr(decl, "is_extern", False):
            self._check_extern(decl, sym, ret_ty)
            self.slot_modes[sym] = modes
            self.generic_map = {}
            return
        allowed = set(ALL_EFFECTS) if decl.kind != "fn" else set(decl.effects)
        self.check_block(decl.body, env, allowed, sym)
        if self.held_locks:
            mx = max(self.held_locks)
            self.diag("E154", sym, decl.span,
                      f"lock held at fn exit ({len(self.held_locks)} @lvl({mx}) still held)",
                      have=f"@lvl({mx}) held", need="unlock before return")
        # implicit void return
        if ret_ty != T_VOID and ret_ty[0] != "opt":
            pass  # missing ret reported only when body has no ret at all is
            # intentionally Tier-0 lenient: interp returns None -> trap check.
        self.slot_modes[sym] = modes
        self.generic_map = {}

    def _check_extern(self, decl, sym, ret_ty):
        """Tier-0 rules for `extern fn`: mandatory !Unsafe gate (E201),
        FFI-marshallable types only (E101), no @secret across the
        boundary (E210), no ~T borrows (E101)."""
        if "Unsafe" not in decl.effects:
            ins = " !Unsafe" if not decl.effects else ", Unsafe"
            self.diag("E201", sym, decl.span,
                      "extern fn must declare !Unsafe (native code is outside the sandbox)",
                      have=", ".join(decl.effects) or "pure",
                      need="!Unsafe", fix_ins=ins,
                      fix_at=decl.effect_span_end)

        def ffi_base(ty):
            ty = self.resolve(ty)
            if ty[0] == "opt":
                return self.resolve(ty[1]), True
            return ty, False

        def ok_scalar(ty, allow_void=False):
            if ty[0] in ("int", "float", "bool", "str", "ptr"):
                return True
            return allow_void and ty == T_VOID

        for p in decl.params:
            if p.secret:
                self.diag("E210", sym, p.span,
                          f"@secret parameter '{p.name}' cannot cross an extern fn boundary",
                          have="@secret", need="redact(...) before the call")
            if p.own == "~":
                self.diag("E101", sym, p.span,
                          f"borrowed parameter '{p.name}' cannot cross an extern fn boundary",
                          have="~T", need="owned value")
            pty = self.tyref_to_ty(p.ty, self.generic_map) if p.ty else T_ANY
            base, is_opt = ffi_base(pty)
            if is_opt and base == T_STR:
                self.diag("E101", sym, p.span,
                          f"optional str parameter '{p.name}' is return-only at the FFI boundary",
                          have="str?", need="str")
                continue
            if not ok_scalar(base):
                self.diag("E101", sym, p.span,
                          f"parameter '{p.name}' type cannot cross an extern fn boundary",
                          have=str(base), need="i64/u64/i32/u32/f32/f64/bool/str/Ptr")
        rbase, ropt = ffi_base(ret_ty)
        if ropt and rbase not in (T_STR, ("ptr",)):
            self.diag("E101", sym, decl.span,
                      "optional return at the FFI boundary is only supported for str?/Ptr?",
                      have=str(ret_ty), need="str? or Ptr?")
        elif not ok_scalar(rbase, allow_void=True):
            self.diag("E101", sym, decl.span,
                      "return type cannot cross an extern fn boundary",
                      have=str(ret_ty), need="i64/u64/i32/u32/f32/f64/bool/str/Ptr/str?/Ptr?/void")

    # ------------------------------------------------------------ helpers
    def _len_target(self, expr):
        """Return var name if expr is `name.len()` / len(name), else None."""
        if expr.kind == "call" and expr.a is not None and expr.a.kind == "field" \
                and expr.a.value == "len" and expr.a.a.kind == "var":
            return expr.a.a.value
        if expr.kind == "var":
            return expr.value
        return None

    def _is_len_call(self, expr):
        return self._len_target(expr) is not None and expr.kind == "call"

    def apply_predicate(self, expr: Expr, env: dict, truth: bool):
        if not truth or expr is None:
            return
        if expr.kind == "binop" and expr.value == "and":
            self.apply_predicate(expr.a, env, True)
            self.apply_predicate(expr.b, env, True)
            return
        if expr.kind != "binop":
            return
        op, lhs, rhs = expr.value, expr.a, expr.b
        # i < xs.len()
        if op in ("<", "<=") and lhs.kind == "var" and self._is_len_call(rhs):
            arr = self._len_target(rhs)
            if lhs.value in env:
                env[lhs.value].lt_len_of.add(arr)
            if arr in env:
                env[arr].min_len = max(env[arr].min_len, 1)
            return
        if op in (">", ">=") and self._is_len_call(lhs) and rhs.kind == "var":
            arr = self._len_target(lhs)
            if rhs.value in env:
                env[rhs.value].lt_len_of.add(arr)
            if arr in env:
                env[arr].min_len = max(env[arr].min_len, 1)
            return
        # x.len() > k  /  len(x) > k
        if op in (">", ">=") and self._is_len_call(lhs) and rhs.kind == "int":
            arr = self._len_target(lhs)
            if arr in env:
                need = rhs.value + 1 if op == ">" else rhs.value
                env[arr].min_len = max(env[arr].min_len, need)
            return
        # integer interval narrowing: var <cmp> const (either order)
        var = k = eff_op = None
        if lhs.kind == "var" and rhs.kind == "int":
            var, k, eff_op = lhs.value, rhs.value, op
        elif rhs.kind == "var" and lhs.kind == "int":
            swap = {"<": ">", "<=": ">=", ">": "<", ">=": "<=", "==": "=="}
            var, k, eff_op = rhs.value, lhs.value, swap.get(op, op)
        if var and var in env and eff_op:
            cur = env[var].interval or ANY_I
            lo, hi = cur
            if eff_op == ">":
                lo = max(lo, k + 1)
            elif eff_op == ">=":
                lo = max(lo, k)
            elif eff_op == "<":
                hi = min(hi, k - 1)
            elif eff_op == "<=":
                hi = min(hi, k)
            elif eff_op == "==":
                lo, hi = k, k
            env[var].interval = (lo, hi)

    def lookup_var(self, env, name, span, consume=True) -> ValInfo:
        info = env.get(name)
        if info is None:
            self.diag("E102", self.cur_sym, span, f"unknown identifier '{name}'",
                      have="unbound", need="declared binding")
            return ValInfo.of(self.fresh())
        if info.moved:
            self.diag("E141", self.cur_sym, span,
                      f"use of moved `own` binding '{name}'",
                      have="moved", need="live value")
        out = info.clone()
        if consume and info.own == "own":
            info.moved = True
        return out

    # ------------------------------------------------------------ blocks
    def _record_mutex_level(self, expr, ty):
        """Remember the @lvl of a Mutex() construction from context type."""
        if expr is None or ty is None:
            return
        rt = self.resolve(ty)
        if rt and rt[0] == "mutex" and expr.kind == "call":
            self.mutex_levels[expr.span.start] = rt[2]

    def check_block(self, stmts, env, allowed, sym):
        for _bi, st in enumerate(stmts):
            k = st.kind
            self._await_stmt_ok = bool(
                self.cur_is_async and k in ("let", "assign", "ret", "expr", "assert")
                and getattr(st, "expr", None) is not None
                and st.expr.kind == "await")
            if k == "let":
                _prev_hole = self.hole_expected
                if st.ty is not None:
                    self.hole_expected = self.tyref_to_ty(st.ty, self.generic_map)
                v = self.check_expr(st.expr, env, allowed)
                self.hole_expected = _prev_hole
                ann = None
                if st.ty is not None:
                    ann = self.tyref_to_ty(st.ty, self.generic_map)
                    self.unify(sym, v.ty, ann, st.span)
                    self.check_refined_assign(sym, ann, v, st.span)
                    v.ty = ann
                    if is_int(base_of(ann)) and v.interval is None:
                        v.interval = int_bounds(ann)
                    self._record_mutex_level(st.expr, ann)
                if st.own:
                    v.own = "~" if st.own == "~" else "own"
                v.mutable = bool(st.mut)
                env[st.name] = v
            elif k == "ret":
                if st.expr is None:
                    self.unify(sym, T_VOID, self.cur_ret, st.span)
                else:
                    _prev_hole = self.hole_expected
                    self.hole_expected = self.cur_ret
                    v = self.check_expr(st.expr, env, allowed)
                    self.hole_expected = _prev_hole
                    if v.own == "~":
                        self.diag("E140", sym, st.span,
                                  "cannot return second-class ~T borrow",
                                  have="~T", need="owned value")
                    rt = self.cur_ret
                    self._record_mutex_level(st.expr, rt)
                    if rt[0] == "opt" and self.resolve(v.ty)[0] != "opt":
                        pass  # implicit Some wrap
                    else:
                        self.unify(sym, v.ty, rt, st.span)
                        self.check_refined_assign(sym, rt, v, st.span)
            elif k == "expr":
                self.check_expr(st.expr, env, allowed)
            elif k == "assert":
                v = self.check_expr(st.expr, env, allowed)
                self.unify(sym, v.ty, T_BOOL, st.span)
            elif k == "assign":
                v = self.check_expr(st.expr, env, allowed)
                if st.target.kind == "var" and st.target.value in env:
                    self._record_mutex_level(st.expr, env[st.target.value].ty)
                self.check_assign_target(st.target, v, env, allowed)
            elif k == "if":
                cv = self.check_expr(st.cond, env, allowed)
                self.unify(sym, cv.ty, T_BOOL, st.span)
                tenv = {n: i.clone() for n, i in env.items()}
                self.apply_predicate(st.cond, tenv, True)
                _save_locks = list(self.held_locks)
                self.check_block(st.then, tenv, allowed, sym)
                _then_locks = list(self.held_locks)
                self.held_locks = list(_save_locks)
                eenv = {n: i.clone() for n, i in env.items()}
                self.check_block(st.els, eenv, allowed, sym)
                # locks must be balanced within a branch; only equal
                # exit stacks survive the merge, else pre-if stack.
                self.held_locks = _then_locks if _then_locks == self.held_locks else _save_locks
                self._merge_into(env, tenv, eenv)
            elif k == "while":
                cv = self.check_expr(st.cond, env, allowed)
                self.unify(sym, cv.ty, T_BOOL, st.span)
                wenv = {n: i.clone() for n, i in env.items()}
                self.apply_predicate(st.cond, wenv, True)
                _save_locks = list(self.held_locks)
                self.check_block(st.then, wenv, allowed, sym)
                self.held_locks = _save_locks
            elif k == "for":
                _save_locks = list(self.held_locks)
                self.check_for(st, env, allowed, sym)
                self.held_locks = _save_locks
            elif k == "with":
                effs = set(allowed)
                if st.mock_eff:
                    effs.add(st.mock_eff)
                    # check mock arg dict values are plain exprs
                    if st.expr is not None and st.expr.kind == "call":
                        for a in st.expr.items:
                            self.check_expr(a, env, allowed)
                elif st.expr is not None:
                    self.check_expr(st.expr, env, allowed)
                wenv = {n: i.clone() for n, i in env.items()}
                _save_locks = list(self.held_locks)
                self.check_block(st.then, wenv, effs, sym)
                self.held_locks = _save_locks
                self._merge_into(env, wenv, env)
            elif k == "match":
                _save_locks = list(self.held_locks)
                if _bi == len(stmts) - 1 and self.cur_ret != T_VOID:
                    mv = self.check_match(st, env, allowed, sym, want_value=True)
                    self.unify(sym, mv.ty, self.cur_ret, st.span)
                else:
                    self.check_match(st, env, allowed, sym, want_value=False)
                self.held_locks = _save_locks

    def _merge_into(self, dst, a, b):
        for name in list(dst.keys()):
            ia, ib = a.get(name), b.get(name)
            if ia is None or ib is None:
                continue
            dst[name].interval = iv_join(ia.interval, ib.interval)
            dst[name].lt_len_of = ia.lt_len_of & ib.lt_len_of
            dst[name].min_len = min(ia.min_len, ib.min_len)
            dst[name].taint = "secret" if "secret" in (ia.taint, ib.taint) else "public"
            dst[name].moved = ia.moved or ib.moved

    def check_assign_target(self, target, val: ValInfo, env, allowed):
        if target.kind == "var":
            info = env.get(target.value)
            if info is not None and not info.mutable and not info.moved:
                self.diag("E121", self.cur_sym, target.span,
                          f"cannot assign to immutable binding '{target.value}'; declare it with `mut`",
                          have="let", need="mut")
            if info is None:
                self.diag("E102", self.cur_sym, target.span,
                          f"assignment to unknown '{target.value}'")
                return
            self.unify(self.cur_sym, val.ty, info.ty, target.span)
            self.check_refined_assign(self.cur_sym, info.ty, val, target.span)
        elif target.kind == "field":
            base = self.check_expr(target.a, env, allowed, consume=False)
            bt = self.resolve(base.ty)
            if bt[0] == "struct" and bt[1] in self.prog.struct_fields:
                fmap = dict(self.prog.struct_fields[bt[1]])
                if target.value in fmap:
                    self.unify(self.cur_sym, val.ty, fmap[target.value], target.span)
                    if val.own == "~":
                        self.diag("E140", self.cur_sym, target.span,
                                  "cannot store ~T borrow into a heap field",
                                  have="~T", need="owned value")
                else:
                    self.diag("E103", self.cur_sym, target.span,
                              f"'{bt[1]}' has no field '{target.value}'",
                              candidates=[f for f, _ in self.prog.struct_fields[bt[1]]])
        elif target.kind == "index":
            self.check_expr(target, env, allowed)  # bounds etc. (value discarded)

    def check_for(self, st, env, allowed, sym):
        it = st.expr
        len_arr = None
        elem_ty = T_ANY
        if it.kind == "range":
            self.check_expr(it.a, env, allowed)
            hi = self.check_expr(it.b, env, allowed)
            elem_ty = T_U64
            if self._is_len_call(it.b):
                len_arr = self._len_target(it.b)
            ev = ValInfo.of(T_U64)
            if len_arr:
                ev.lt_len_of.add(len_arr)
        else:
            v = self.check_expr(it, env, allowed)
            bt = self.resolve(v.ty)
            if bt[0] == "list":
                elem_ty = bt[1]
            elif bt[0] == "vec":
                elem_ty = bt[1]
            elif bt[0] in ("str", "bytes"):
                elem_ty = bt
            elif bt[0] == "any":
                elem_ty = self.fresh()
            else:
                self.diag("E104", sym, st.span, "for-loop iterable is not a list/range/str",
                          have=ty_str(bt), need="[T]")
        fenv = {n: i.clone() for n, i in env.items()}
        _lv = ValInfo.of(elem_ty)
        _lv.mutable = False
        fenv[st.var] = _lv
        if len_arr and len_arr in fenv:
            pass
        self.check_block(st.then, fenv, allowed, sym)
        # loop var does not escape; assignments to outer vars survive (may-assign)
        self._merge_into(env, fenv, env)

    def _pattern_resolution(self, pat, sym, st_ty, is_opt):
        """Resolve a variant pattern against the subject type.
        Returns (kind, payload_ty) with kind in {"enum", "result_ok",
        "result_err", "opt_some"} (recorded in self.pattern_kinds for
        the lowerer), or (None, None) for any/var subjects, which stay
        permissive."""
        inner = st_ty[1] if is_opt else st_ty
        v = pat.value
        if is_opt and v == "Some":
            return ("opt_some", inner)
        if inner[0] == "result" and v in ("Ok", "Err"):
            return ("result_ok", inner[1]) if v == "Ok" else ("result_err", inner[2])
        if inner[0] == "enum":
            if v not in inner[2]:
                self.diag("E111", sym, pat.span,
                          f"variant '{v}' is not part of {ty_str(inner)}",
                          have=v, need=ty_str(inner))
            return ("enum", None)
        if inner[0] in ("any", "var"):
            return (None, None)
        self.diag("E111", sym, pat.span,
                  f"match pattern '{v}' does not match subject type {ty_str(st_ty)}",
                  have=v, need=ty_str(st_ty))
        return (None, None)

    def check_match(self, st, env, allowed, sym, want_value) -> ValInfo:
        subj = self.check_expr(st.expr, env, allowed) if st.expr is not None else ValInfo.of(T_ANY)
        st_ty = self.resolve(subj.ty)
        is_opt = st_ty[0] == "opt"
        inner = st_ty[1] if is_opt else st_ty
        variants = inner[2] if inner[0] == "enum" else None
        seen_variants = set()
        has_wild = False
        result = self.fresh() if want_value else T_VOID
        for pat, payload, is_block in st.cases:
            cenv = {n: i.clone() for n, i in env.items()}
            if pat.kind == "variant":
                seen_variants.add(pat.value)
                pkind, pty = self._pattern_resolution(pat, sym, st_ty, is_opt)
                if pkind is not None:
                    self.pattern_kinds[pat.span.start] = pkind
                if pat.args:
                    if pkind in ("result_ok", "result_err", "opt_some"):
                        if len(pat.args) != 1:
                            self.diag("E111", sym, pat.span,
                                      f"variant '{pat.value}' takes exactly one payload pattern",
                                      have=str(len(pat.args)), need="1")
                        else:
                            sub = pat.args[0]
                            if sub.kind == "bind":
                                cenv[sub.value] = ValInfo.of(pty)
                            elif sub.kind != "wild":
                                self.diag("E111", sym, sub.span,
                                          "payload pattern must be a binding or '_'",
                                          have=sub.kind, need="bind or _")
                    else:
                        self.diag("E111", sym, pat.span,
                                  f"variant '{pat.value}' has no payload",
                                  have=pat.value, need="payload-less variant")
                else:
                    cenv[pat.value] = ValInfo.of(inner)
            elif pat.kind == "bind":
                cenv[pat.value] = ValInfo.of(inner)
                has_wild = True
            elif pat.kind == "wild":
                has_wild = True
            elif pat.kind == "none":
                seen_variants.add("None")
            if is_block:
                self.check_block(payload, cenv, allowed, sym)
                cval = ValInfo.of(T_VOID)
                # block-case value = last expr stmt if present (match-expr)
                if payload and payload[-1].kind == "expr":
                    cval = self.check_expr(payload[-1].expr, cenv, allowed)
            else:
                cval = self.check_expr(payload, cenv, allowed)
            if want_value:
                self.unify(sym, cval.ty, result, pat.span)
        need_list = None
        if is_opt:
            if variants:
                need_list = list(variants) + ["None"]
            elif inner[0] == "result":
                need_list = ["Ok", "Err", "None"]
            else:
                need_list = ["Some", "None"]
        elif st_ty[0] == "result":
            need_list = ["Ok", "Err"]
        elif variants:
            need_list = list(variants)
        if need_list and not has_wild:
            def covered(v):
                if v in seen_variants:
                    return True
                return is_opt and "Some" in seen_variants and v != "None"
            missing = [v for v in need_list if not covered(v)]
            if missing:
                self.diag("E110", sym, st.span,
                          f"non-exhaustive match: missing {', '.join(missing)}",
                          have=", ".join(sorted(seen_variants)) or "none",
                          need=", ".join(need_list))
        return ValInfo.of(self.resolve(result))

    # ------------------------------------------------------------ exprs
    def is_fallible(self, expr) -> bool:
        if expr.kind == "call":
            dotted = self._dotted(expr.a)
            if dotted in ("fs.read", "fs.write", "net.get", "net.post",
                          "http.get", "http.post", "json.decode"):
                return True
            sig = self._lookup_fn(dotted) if dotted else None
            if sig and sig.effects:
                return True
        return False

    def _dotted(self, expr):
        parts = []
        while expr is not None and expr.kind == "field":
            parts.append(expr.value)
            expr = expr.a
        if expr is not None and expr.kind == "var":
            parts.append(expr.value)
            return ".".join(reversed(parts))
        return None

    def _lookup_fn(self, dotted: str):
        if dotted is None:
            return None
        if dotted in self.prog.fns:
            return self.prog.fns[dotted]
        for prefix in ("std::",):
            s = self.prog.fns.get(prefix + dotted)
            if s:
                return s
        short = dotted.rsplit(".", 1)[-1]
        q = self.prog.fn_by_short.get(short)
        if q and ("." not in dotted or dotted.startswith(q.rsplit("::", 1)[0].replace("::", "."))):
            return self.prog.fns.get(q)
        if short in self.prog.fn_by_short:
            return self.prog.fns[self.prog.fn_by_short[short]]
        return None

    def _key_hashable(self, t):
        """Map/Set key admissibility: primitives, opt/refined thereof,
        any/var, and struct/enum types deriving both Eq and Hash
        (with hashable fields). Mutable containers never hash."""
        t = self.resolve(t)
        k = t[0]
        if k in ("int", "float", "bool", "str", "bytes", "any", "var"):
            return True
        if k == "opt":
            return self._key_hashable(t[1])
        if k == "refined":
            return self._key_hashable(t[1])
        if k == "enum":
            name = t[1]
            if name == "inline":
                # qualified access (Color.Red) types as inline(("Color",));
                # resolve back to the declaring enum when unambiguous
                owners = [n for n, vs in self.prog.enums.items()
                          if n in t[2] or tuple(vs) == tuple(t[2])]
                if len(owners) != 1:
                    return False
                name = owners[0]
            return (self._derive_sig(name, "eq") is not None
                    and self._derive_sig(name, "hash") is not None)
        if k == "struct":
            if (self._derive_sig(t[1], "eq") is None
                    or self._derive_sig(t[1], "hash") is None):
                return False
            return all(self._key_hashable(ft)
                       for _fn, ft in self.prog.struct_fields.get(t[1], []))
        return False

    def _check_key_ty(self, t, span):
        rt = self.resolve(t)
        if not self._key_hashable(rt):
            self.diag("E188", self.cur_sym, span,
                      f"Map/Set key type {ty_str(rt)} is not hashable "
                      f"(struct/enum keys require @derive(Eq, Hash); "
                      f"list/dict/set keys are mutable)",
                      have=ty_str(rt), need="hashable key")

    def _derive_sig(self, type_name, method):
        """Signature of the @derive-generated function for a method, or None."""
        suffix = DERIVE_METHOD_SUFFIX.get(method)
        if suffix is None or type_name is None:
            return None
        q = self.prog.fn_by_short.get(f"{type_name}__{suffix}")
        return self.prog.fns.get(q) if q else None

    def _check_derived_call(self, sig, expr, env, allowed, receiver_taint="public",
                            skip_receiver=False):
        params = list(sig.params[1:] if skip_receiver else sig.params)
        taint = receiver_taint
        for i, a in enumerate(expr.items):
            av = self.check_expr(a, env, allowed)
            if "secret" in (taint, av.taint):
                taint = "secret"
            if i < len(params):
                self.unify(self.cur_sym, av.ty, params[i][1], span_of(a, expr.span))
        return ValInfo.of(self.resolve(sig.ret), taint=taint)

    def check_expr(self, expr, env, allowed, consume=True) -> ValInfo:
        k = expr.kind
        sp = expr.span
        if k == "int":
            v = ValInfo.of(T_U64)
            v.interval = (expr.value, expr.value)
            return v
        if k == "float":
            return ValInfo.of(T_F64)
        if k == "str":
            v = ValInfo.of(T_STR)
            v.min_len = len(expr.value)
            return v
        if k == "bool":
            return ValInfo.of(T_BOOL)
        if k == "none":
            return ValInfo.of(("opt", self.fresh()))
        if k == "var":
            if expr.value in env:
                # consume only when this read is a value use; predicate
                # peeking goes through apply_predicate without checks.
                return self.lookup_var(env, expr.value, sp, consume=consume)
            if expr.value[:1].isupper():
                # bare variant (Admin) as a value: typed as its named
                # enum when the variant name is unambiguous
                owners = [n for n, vs in self.prog.enums.items() if expr.value in vs]
                if len(owners) == 1:
                    return ValInfo.of(("enum", owners[0], tuple(self.prog.enums[owners[0]])))
                return ValInfo.of(("enum", "inline", (expr.value,)))
            if expr.value == "res":
                return ValInfo.of(self.fresh())
            q = self.prog.fn_by_short.get(expr.value)
            if q:
                sig = self.prog.fns.get(q)
                if sig:
                    ptys = tuple(self.resolve(p[1]) for p in sig.params)
                    return ValInfo.of(("fn", ptys, self.resolve(sig.ret)))
            self.diag("E102", self.cur_sym, sp, f"unknown identifier '{expr.value}'",
                      have="unbound", need="declared binding")
            return ValInfo.of(self.fresh())
        if k == "paren":
            return self.check_expr(expr.a, env, allowed, consume)
        if k == "old":
            inner = expr.items[0] if expr.items else None
            if getattr(self, "_contract_ctx", None) != "ens":
                self.diag("E168", self.cur_sym, sp,
                          "old() is only allowed in ens clauses (it reads the pre-call snapshot)",
                          have="old() outside ens", need="ens old(x)")
            if inner is None:
                self.diag("E168", self.cur_sym, sp, "old() needs an argument",
                          have="old()", need="old(x)")
                return ValInfo.of(self.fresh())
            if any(type(_n).__name__ == "Expr" and _n.kind == "old" for _n in _walk(inner)):
                self.diag("E168", self.cur_sym, sp, "nested old(old(...)) is not allowed",
                          have="old(old(...))", need="old(x)")
            if inner.kind == "var":
                return self.lookup_var(env, inner.value, inner.span, consume=False)
            return self.check_expr(inner, env, allowed, consume=False)
        if k == "hole":
            expected = self.hole_expected
            exp_s = ty_str(self.resolve(expected)) if expected is not None else "?"
            cands = []
            for n in sorted(env):
                if n.startswith("__"):
                    continue
                rt = self.resolve(env[n].ty)
                if expected is None or rt == T_ANY or self.resolve(expected) == T_ANY or rt == self.resolve(expected):
                    cands.append(f"{n}: {ty_str(rt)}")
                if len(cands) >= 12:
                    break
            modname = self.cur_sym.split("::")[0]
            cand_names = [c.split(":")[0] for c in cands]
            fn_qs = sorted(self.prog.fns,
                           key=lambda q: (q.split("::")[0] != modname, q))
            for q in fn_qs:
                if len(cands) >= 24:
                    break
                sig = self.prog.fns[q]
                if any(eff not in allowed for eff in sig.effects):
                    continue
                if expected is None or self.resolve(sig.ret) == T_ANY or self.resolve(expected) == T_ANY or self.resolve(sig.ret) == self.resolve(expected):
                    cands.append(q)
                    cand_names.append(q)
            self.diag("E183", self.cur_sym, sp,
                      f"typed hole: expected {exp_s}, candidates: {', '.join(cands)}",
                      have="???", need=exp_s, candidates=cand_names)
            return ValInfo.of(T_ANY)
        if k == "list":
            elem = self.fresh()
            taint = "public"
            min_len = len(expr.items)
            for it in expr.items:
                iv = self.check_expr(it, env, allowed)
                if iv.own == "~":
                    self.diag("E140", self.cur_sym, it.span,
                              "cannot store ~T borrow in a list",
                              have="~T", need="owned value")
                taint = "secret" if "secret" in (taint, iv.taint) else "public"
                self.unify(self.cur_sym, elem, iv.ty, sp)
            v = ValInfo.of(("list", self.resolve(elem)), taint=taint)
            v.min_len = min_len
            return v
        if k == "dict":
            taint = "public"
            kt = self.fresh()
            vt = self.fresh()
            for kk, vv in expr.items:
                kv = self.check_expr(kk, env, allowed)
                vvv = self.check_expr(vv, env, allowed)
                self.unify(self.cur_sym, kv.ty, kt, kk.span)
                self.unify(self.cur_sym, vvv.ty, vt, vv.span)
                if "secret" in (kv.taint, vvv.taint):
                    taint = "secret"
            self._check_key_ty(self.resolve(kt), sp)
            v = ValInfo.of(("dict", self.resolve(kt), self.resolve(vt)), taint=taint)
            return v
        if k == "field":
            # plain field access on a value (method calls handled in call)
            base = self.check_expr(expr.a, env, allowed, consume=False)
            bt = self.resolve(base.ty)
            if bt[0] == "struct" and bt[1] in self.prog.struct_fields:
                fmap = dict(self.prog.struct_fields[bt[1]])
                if expr.value in fmap:
                    out = ValInfo.of(fmap[expr.value], taint=base.taint)
                    return out
                self.diag("E103", self.cur_sym, sp,
                          f"'{bt[1]}' has no field '{expr.value}'",
                          have=bt[1], need="known field",
                          candidates=[f for f, _ in self.prog.struct_fields[bt[1]]])
                return ValInfo.of(T_ANY, taint=base.taint)
            if bt[0] == "enum":
                return ValInfo.of(bt, taint=base.taint)
            return ValInfo.of(T_ANY, taint=base.taint)
        if k == "index":
            av = self.check_expr(expr.a, env, allowed, consume=False)
            iv = self.check_expr(expr.b, env, allowed)
            bt = self.resolve(av.ty)
            if bt[0] == "dict":
                self.unify(self.cur_sym, iv.ty, bt[1], sp)
                return ValInfo.of(bt[2], taint=av.taint)
            self.unify(self.cur_sym, iv.ty, T_U64, sp)
            safe = False
            if expr.a.kind == "var" and expr.b.kind == "var":
                idx_info = env.get(expr.b.value)
                if idx_info and expr.a.value in idx_info.lt_len_of:
                    safe = True
            if iv.interval is not None and iv.interval[0] >= 0 and iv.interval[1] < av.min_len:
                safe = True
            if bt[0] == "list" and av.min_len > 0 and iv.interval is not None \
                    and abs(iv.interval[1]) < av.min_len and iv.interval[0] >= 0:
                safe = True
            if safe:
                self.proven_safe.add(sp.start)
            else:
                self.diag("E112", self.cur_sym, sp,
                          "index bounds unproven at Tier-0; add `req i < xs.len()` or guard with if",
                          have=str(iv.interval), need="< arr.len()",
                          fix_ins="req i < xs.len()")
            elem = bt[1] if bt[0] == "list" else T_ANY
            if bt[0] == "vec":
                elem = bt[1]
            elif bt[0] in ("str", "bytes"):
                elem = bt
            out = ValInfo.of(elem, taint=av.taint)
            return out
        if k == "binop":
            lv = self.check_expr(expr.a, env, allowed)
            rv = self.check_expr(expr.b, env, allowed)
            op = expr.value
            if op in ("+", "-", "*", "/", "%"):
                if is_int(base_of(lv.ty)) or self.resolve(lv.ty)[0] == "float":
                    self.unify(self.cur_sym, lv.ty, rv.ty, sp)
                ty = self.resolve(lv.ty)
                out = ValInfo.of(ty if ty[0] != "any" else T_U64,
                                 taint="secret" if "secret" in (lv.taint, rv.taint) else "public")
                if lv.interval and rv.interval and is_int(base_of(ty)):
                    if op == "+":
                        out.interval = (lv.interval[0] + rv.interval[0], lv.interval[1] + rv.interval[1])
                    elif op == "-":
                        out.interval = (lv.interval[0] - rv.interval[1], lv.interval[1] - rv.interval[0])
                return out
            if op in ("==", "!=", "<", "<=", ">", ">=", "and", "or"):
                if op not in ("and", "or"):
                    self.unify(self.cur_sym, lv.ty, rv.ty, sp)
                return ValInfo.of(T_BOOL,
                                  taint="secret" if "secret" in (lv.taint, rv.taint) else "public")
            return ValInfo.of(T_ANY)
        if k == "unop":
            iv = self.check_expr(expr.a, env, allowed)
            if expr.value == "!":
                self.unify(self.cur_sym, iv.ty, T_BOOL, sp)
                return ValInfo.of(T_BOOL)
            return iv
        if k == "range":
            av = self.check_expr(expr.a, env, allowed)
            bv = self.check_expr(expr.b, env, allowed)
            self.unify(self.cur_sym, av.ty, T_U64, sp)
            self.unify(self.cur_sym, bv.ty, T_U64, sp)
            return ValInfo.of(("list", T_U64))
        if k == "setlit":
            taint = "public"
            et = self.fresh()
            for x in expr.items:
                xv = self.check_expr(x, env, allowed)
                self.unify(self.cur_sym, xv.ty, et, x.span)
                if xv.taint == "secret":
                    taint = "secret"
            self._check_key_ty(self.resolve(et), sp)
            return ValInfo.of(("set", self.resolve(et)), taint=taint)
        if k == "try":
            iv = self.check_expr(expr.a, env, allowed)
            it = self.resolve(iv.ty)
            if it[0] == "result":
                rt = self.resolve(self.cur_ret)
                if rt[0] == "result":
                    self.unify(self.cur_sym, it[2], rt[2], sp)
                else:
                    self.diag("E184", self.cur_sym, sp,
                              "`try` requires a Result[_, E] return type",
                              have=ty_str(rt), need="Result[_, E]")
                return ValInfo.of(it[1], taint=iv.taint)
            self.diag("E184", self.cur_sym, sp,
                      "`try` operand must be a Result[T, E]",
                      have=ty_str(it), need="Result[T, E]")
            return iv
        if k == "opt":
            inner = expr.a
            iv = self.check_expr(inner, env, allowed)
            rt = self.resolve(self.cur_ret)
            if rt[0] != "opt":
                if not self.is_fallible(inner):
                    self.diag("E131", self.cur_sym, sp,
                              "`?` propagation requires a `T?` return type",
                              have=ty_str(rt), need="T?")
                return iv
            it = self.resolve(iv.ty)
            if it[0] == "result":
                self.diag("E185", self.cur_sym, sp,
                          "`?` on Result: use `try` for Result propagation (`?` is for Option)",
                          have="Result[_, _]", need="try ...")
                return ValInfo.of(it[1], taint=iv.taint)
            if it[0] == "opt":
                return ValInfo.of(it[1], taint=iv.taint)
            return iv
        if k == "force":
            iv = self.check_expr(expr.a, env, allowed)
            it = self.resolve(iv.ty)
            if it[0] == "opt":
                return ValInfo.of(it[1], taint=iv.taint)
            return iv
        if k == "lambda":
            lenv = {n: i.clone() for n, i in env.items()}
            ptypes = []
            for p in expr.params:
                ty = self.tyref_to_ty(p.ty, self.generic_map) if p.ty else self.fresh()
                ptypes.append(ty)
                lenv[p.name] = ValInfo.of(ty, own="~" if p.own == "~" else "arc")
            _sv_async = self.cur_is_async
            self.cur_is_async = False
            bv = self.check_expr(expr.body, lenv, allowed)
            self.cur_is_async = _sv_async
            return ValInfo.of(("fn", tuple(ptypes), bv.ty))
        if k == "match":
            fake = type("S", (), {"kind": "match", "span": expr.span,
                                  "expr": expr.a, "cases": expr.items})()
            return self.check_match(fake, env, allowed, self.cur_sym, want_value=True)
        if k == "await":
            return self._check_await(expr, env, allowed)
        if k == "par":
            return self.check_par(expr, env, allowed)
        if k == "call":
            return self.check_call(expr, env, allowed)
        self.diag("E199", self.cur_sym, sp, f"unsupported expression kind '{k}'")
        return ValInfo.of(T_ANY)

    def check_call(self, expr, env, allowed) -> ValInfo:
        sp = expr.span
        callee = expr.a
        dotted = self._dotted(callee)
        # static @derive call: Type.from_json(s) / Type.from_cli(args)
        if callee.kind == "field" and callee.a.kind == "var" and \
                (callee.a.value in self.prog.structs or callee.a.value in self.prog.enums) and \
                callee.a.value not in env and \
                callee.value in DERIVE_METHOD_SUFFIX:
            tname, method = callee.a.value, callee.value
            trait = DERIVE_TRAIT_FOR_METHOD[method]
            if method not in DERIVE_STATIC_METHODS:
                self.diag("E103", self.cur_sym, sp,
                          f"'{method}' is an instance @derive({trait}) method; call it on a value",
                          have=tname, need=f"instance of {tname}")
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(T_ANY)
            sig = self._derive_sig(tname, method)
            if sig is None:
                self.diag("E103", self.cur_sym, sp,
                          f"'{tname}' does not derive {trait}; add @derive({trait}) to the type",
                          have=tname, need=f"@derive({trait})")
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(T_ANY)
            return self._check_derived_call(sig, expr, env, allowed)
        # method call: value.method(args)
        if callee.kind == "field" and dotted is None or \
                (callee.kind == "field" and callee.a.kind not in ("var", "field")):
            return self.check_method_call(expr, env, allowed)
        if callee.kind == "field":
            base_expr = callee.a
            if base_expr.kind == "var" and base_expr.value not in env and \
                    self._lookup_fn(dotted) is None and dotted.endswith(".mock"):
                # with-handler form outside `with` — treat as pure value
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(T_ANY)
            if base_expr.kind == "var" and base_expr.value in env:
                # method on a variable value
                return self.check_method_call(expr, env, allowed)
            if dotted and self._lookup_fn(dotted) is not None:
                return self.check_plain_call(expr, dotted, env, allowed)
            # could be a method on a non-var base (e.g. call result)
            return self.check_method_call(expr, env, allowed)
        if callee.kind == "var":
            name = callee.value
            if name == "Some":
                arg = self.check_expr(expr.items[0], env, allowed) if expr.items else ValInfo.of(T_ANY)
                return ValInfo.of(("opt", arg.ty), taint=arg.taint)
            if name in env and self.resolve(env[name].ty)[0] == "fn":
                fv = self.lookup_var(env, name, sp)
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                ft = self.resolve(fv.ty)
                return ValInfo.of(ft[2] if ft[0] == "fn" else T_ANY)
            if self._lookup_fn(name) is not None:
                return self.check_plain_call(expr, name, env, allowed)
            if name in env:
                fv = self.lookup_var(env, name, sp)
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(self.resolve(fv.ty))
            if name in ("Ok", "Err") and self._lookup_fn(name) is None and len(expr.items) == 1:
                av = self.check_expr(expr.items[0], env, allowed)
                if name == "Ok":
                    return ValInfo.of(("result", av.ty, self.fresh()), taint=av.taint)
                return ValInfo.of(("result", self.fresh(), av.ty), taint=av.taint)
            if name == "Mutex":
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                self.mutex_levels[sp.start] = 0
                return ValInfo.of(("mutex", T_ANY, 0))
            if name in self.prog.struct_fields:
                # positional struct construction: Item("a", 1.0)
                fields = self.prog.struct_fields[name]
                if len(expr.items) != len(fields):
                    self.diag("E128", self.cur_sym, sp,
                              f"struct '{name}' expects {len(fields)} fields, got {len(expr.items)}",
                              have=f"{len(expr.items)} args",
                              need=f"{len(fields)} args")
                for i, a in enumerate(expr.items):
                    av = self.check_expr(a, env, allowed)
                    if av.own == "~":
                        self.diag("E140", self.cur_sym, sp,
                                  "cannot store ~T borrow in a struct field",
                                  have="~T", need="owned value")
                    if i < len(fields):
                        self.unify(self.cur_sym, av.ty, fields[i][1], span_of(a, sp))
                return ValInfo.of(("struct", name))
            self.diag("E104", self.cur_sym, sp, f"unknown function '{name}'",
                      have="none", need="defined fn",
                      candidates=self._fn_candidates())
            for a in expr.items:
                self.check_expr(a, env, allowed)
            return ValInfo.of(self.fresh())
        # call on arbitrary expression (closure value, paren, ...)
        self.check_expr(callee, env, allowed)
        for a in expr.items:
            self.check_expr(a, env, allowed)
        return ValInfo.of(T_ANY)

    def check_plain_call(self, expr, dotted, env, allowed) -> ValInfo:
        sp = expr.span
        sig = self._lookup_fn(dotted)
        # json.decode[T] — type argument determines the return
        if dotted == "json.decode":
            arg = self.check_expr(expr.items[0], env, allowed) if expr.items else ValInfo.of(T_STR)
            rt = T_ANY
            if expr.args:
                tname = expr.args[0]
                if tname in self.prog.structs:
                    rt = ("struct", tname)
                elif tname in self.prog.enums:
                    rt = ("enum", tname, tuple(self.prog.enums[tname]))
                elif tname in _JSON_PRIMS:
                    rt = _JSON_PRIMS[tname]
                elif tname.startswith("[") and tname.endswith("]"):
                    inner = tname[1:-1].strip()
                    if inner in _JSON_PRIMS:
                        rt = ("list", _JSON_PRIMS[inner])
                    elif inner in self.prog.structs:
                        rt = ("list", ("struct", inner))
                    elif inner in self.prog.enums:
                        rt = ("list", ("enum", inner, tuple(self.prog.enums[inner])))
                    else:
                        rt = ("list", T_ANY)
                else:
                    rt = ("struct", tname)
            out = ValInfo.of(rt, taint=arg.taint)
            return out
        if sig is None:
            self.diag("E104", self.cur_sym, sp, f"unknown function '{dotted}'",
                      have="none", need="defined fn",
                      candidates=self._dotted_candidates(dotted))
            for a in expr.items:
                self.check_expr(a, env, allowed)
            return ValInfo.of(self.fresh())
        if len(expr.items) != len(sig.params):
            self.diag("E128", self.cur_sym, sp,
                      f"call to '{dotted}' expects {len(sig.params)} args, got {len(expr.items)}",
                      have=f"{len(expr.items)} args",
                      need=f"{len(sig.params)} args")
        for eff in sorted(sig.effects):
            if eff not in allowed and not getattr(sig.decl, "is_async", False):
                self.diag("E201", self.cur_sym, sp,
                          f"missing effect !{eff} in function signature",
                          have="pure" if not allowed else ",".join(sorted(allowed)),
                          need=f"!{eff}",
                          fix_ins=f" !{eff}", fix_at=self.cur_effect_end)
        is_sink = bool(sig.effects & SINK_EFFECTS)
        ret_taint = "public"
        # instantiate generic vars fresh per call site
        vmap: dict = {}

        def inst(t):
            if t is None:
                return T_ANY
            if t[0] == "var":
                return vmap.setdefault(t[1], self.fresh())
            if t[0] == "list":
                return ("list", inst(t[1]))
            if t[0] == "opt":
                return ("opt", inst(t[1]))
            if t[0] == "vec":
                return ("vec", inst(t[1]), t[2])
            if t[0] == "refined":
                return ("refined", inst(t[1]), t[2], t[3], t[4])
            if t[0] == "mutex":
                return ("mutex", inst(t[1]), t[2])
            if t[0] == "task":
                return ("task", inst(t[1]), t[2])
            if t[0] == "dict":
                return ("dict", inst(t[1]), inst(t[2]))
            if t[0] == "set":
                return ("set", inst(t[1]))
            if t[0] == "result":
                return ("result", inst(t[1]), inst(t[2]))
            return t

        ret_ty = inst(sig.ret)
        iparams = [(pn, inst(pt), po, ps) for (pn, pt, po, ps) in sig.params]
        for i, a in enumerate(expr.items):
            consume = True
            if i < len(iparams) and iparams[i][2] == "~" and a.kind == "var":
                consume = False  # borrowing an `own` value does not move it
            av = self.check_expr(a, env, allowed, consume=consume)
            if i < len(iparams):
                pname, pty, pown, psecret = iparams[i]
                self.unify(self.cur_sym, av.ty, pty, span_of(a, sp))
                if av.taint == "secret" and is_sink and not psecret:
                    self.diag("E210", self.cur_sym, sp,
                              f"@secret value flows into !{','.join(sorted(sig.effects))} sink '{dotted}'; wrap with redact(...)",
                              have="@secret", need="redact(...)",
                              fix_ins="redact(...)", fix_at=sp.start)
            ret_taint = "secret" if "secret" in (ret_taint, av.taint) else "public"
        if dotted == "redact":
            return ValInfo.of(self.resolve(expr.items[0].__class__ and T_ANY), taint="public") \
                if not expr.items else ValInfo.of(T_ANY, taint="public")
        if dotted == "len":
            return ValInfo.of(T_U64)
        if dotted == "env":
            ret_taint = "secret"
        out = ValInfo.of(self.resolve(ret_ty), taint=ret_taint)
        out.own = sig.ret_own
        if getattr(sig.decl, "is_async", False):
            out.ty = ("task", out.ty, tuple(sorted(sig.effects)))
            out.own = "arc"
        return out

    def check_method_call(self, expr, env, allowed) -> ValInfo:
        sp = expr.span
        callee = expr.a  # field expr
        method = callee.value
        obj_expr = callee.a
        obj = self.check_expr(obj_expr, env, allowed, consume=False)
        ot = self.resolve(obj.ty)
        taint = obj.taint
        if method in DERIVE_METHOD_SUFFIX:
            trait = DERIVE_TRAIT_FOR_METHOD[method]
            if method in DERIVE_STATIC_METHODS:
                self.diag("E103", self.cur_sym, sp,
                          f"'{method}' is a static @derive({trait}) constructor; call it as Type.{method}(...)",
                          have=ty_str(ot), need="static Type call")
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(T_ANY, taint=taint)
            sig = self._derive_sig(ot[1], method) if ot[0] == "struct" or \
                (ot[0] == "enum" and ot[1] != "inline") else None
            if sig is None:
                self.diag("E103", self.cur_sym, sp,
                          f"'{ty_str(ot)}' does not derive {trait}; add @derive({trait}) to the type",
                          have=ty_str(ot), need=f"@derive({trait})")
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(T_ANY, taint=taint)
            return self._check_derived_call(sig, expr, env, allowed,
                                            receiver_taint=taint, skip_receiver=True)
        if ot[0] == "dict":
            if method == "get":
                for i, a in enumerate(expr.items):
                    av = self.check_expr(a, env, allowed)
                    if i == 0:
                        self.unify(self.cur_sym, av.ty, ot[1], a.span)
                    elif i == 1:
                        self.unify(self.cur_sym, av.ty, ot[2], a.span)
                if len(expr.items) > 1:
                    return ValInfo.of(ot[2], taint=taint)
                return ValInfo.of(("opt", ot[2]), taint=taint)
            if method == "keys":
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(("list", ot[1]), taint=taint)
            if method == "values":
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(("list", ot[2]), taint=taint)
            if method == "contains":
                for a in expr.items:
                    av = self.check_expr(a, env, allowed)
                    self.unify(self.cur_sym, av.ty, ot[1], a.span)
                return ValInfo.of(T_BOOL, taint=taint)
            if method == "insert":
                for i, a in enumerate(expr.items):
                    av = self.check_expr(a, env, allowed)
                    if i == 0:
                        self.unify(self.cur_sym, av.ty, ot[1], a.span)
                    elif i == 1:
                        self.unify(self.cur_sym, av.ty, ot[2], a.span)
                return ValInfo.of(T_BOOL, taint=taint)
            if method == "remove":
                for a in expr.items:
                    av = self.check_expr(a, env, allowed)
                    self.unify(self.cur_sym, av.ty, ot[1], a.span)
                return ValInfo.of(T_BOOL, taint=taint)
        if ot[0] == "set":
            if method in ("contains", "remove", "insert"):
                for a in expr.items:
                    av = self.check_expr(a, env, allowed)
                    self.unify(self.cur_sym, av.ty, ot[1], a.span)
                return ValInfo.of(T_BOOL, taint=taint)
            if method == "add":
                for a in expr.items:
                    av = self.check_expr(a, env, allowed)
                    self.unify(self.cur_sym, av.ty, ot[1], a.span)
                return ValInfo.of(T_VOID, taint=taint)
            if method == "keys":
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(("list", ot[1]), taint=taint)
        if ot[0] == "result":
            if method in ("is_ok", "is_err"):
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(T_BOOL, taint=taint)
            if method == "unwrap_or":
                for a in expr.items:
                    av = self.check_expr(a, env, allowed)
                    self.unify(self.cur_sym, av.ty, ot[1], a.span)
                return ValInfo.of(ot[1], taint=taint)
        if ot[0] == "mutex":
            level = ot[2]
            if method == "lock":
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                if self.held_locks and level <= max(self.held_locks):
                    self.diag("E150", self.cur_sym, sp,
                              f"lock-order inversion: acquiring @lvl({level}) while holding @lvl({max(self.held_locks)})",
                              have=f"@lvl({level})", need=f"@lvl(>{max(self.held_locks)})")
                else:
                    self.held_locks.append(level)
                return ValInfo.of(T_VOID, taint=taint)
            if method == "unlock":
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                if not self.held_locks or self.held_locks[-1] != level:
                    top = self.held_locks[-1] if self.held_locks else "none"
                    self.diag("E150", self.cur_sym, sp,
                              f"unlock @lvl({level}) does not match the held lock stack (top: {top})",
                              have=f"@lvl({level})", need=f"@lvl({top})")
                else:
                    self.held_locks.pop()
                return ValInfo.of(T_VOID, taint=taint)
            if method == "with_lock":
                inverted = bool(self.held_locks) and level <= max(self.held_locks)
                if inverted:
                    self.diag("E150", self.cur_sym, sp,
                              f"lock-order inversion: acquiring @lvl({level}) while holding @lvl({max(self.held_locks)})",
                              have=f"@lvl({level})", need=f"@lvl(>{max(self.held_locks)})")
                else:
                    self.held_locks.append(level)
                ret = T_VOID
                for a in expr.items:
                    av = self.check_expr(a, env, allowed)
                    rt = self.resolve(av.ty)
                    if rt[0] == "fn":
                        ret = rt[2]
                if not inverted and self.held_locks and self.held_locks[-1] == level:
                    self.held_locks.pop()
                return ValInfo.of(ret, taint=taint)
            if method == "get":
                for a in expr.items:
                    self.check_expr(a, env, allowed)
                return ValInfo.of(ot[1], taint=taint)
            if method == "set":
                for a in expr.items:
                    av = self.check_expr(a, env, allowed)
                    self.unify(self.cur_sym, av.ty, ot[1], span_of(a, sp))
                return ValInfo.of(T_VOID, taint=taint)
        if ot[0] == "task" and method == "poll":
            for a in expr.items:
                self.check_expr(a, env, allowed)
            for eff in sorted(ot[2]):
                if eff not in allowed:
                    self.diag("E201", self.cur_sym, sp,
                              f"polling runs !{eff} code; missing effect !{eff} in function signature",
                              have="pure" if not allowed else ",".join(sorted(allowed)),
                              need=f"!{eff}", fix_ins=f" !{eff}", fix_at=self.cur_effect_end)
            return ValInfo.of(("opt", ot[1]), taint=taint)
        if method == "len":
            for a in expr.items:
                self.check_expr(a, env, allowed)
            v = ValInfo.of(T_U64)
            if obj.min_len:
                v.interval = (obj.min_len, ANY_I[1])
            return v
        if method in ("push", "append"):
            for a in expr.items:
                av = self.check_expr(a, env, allowed)
                if av.own == "~":
                    self.diag("E140", self.cur_sym, sp,
                              "cannot push ~T borrow into a list", have="~T", need="owned")
                taint = "secret" if "secret" in (taint, av.taint) else "public"
            return ValInfo.of(T_VOID, taint=taint)
        if method == "slice":
            for a in expr.items:
                self.check_expr(a, env, allowed)
            if ot[0] == "list":
                return ValInfo.of(("list", ot[1]), taint=taint)
            return ValInfo.of(ot if ot[0] == "str" else ("list", T_ANY), taint=taint)
        if method == "pop":
            for a in expr.items:
                self.check_expr(a, env, allowed)
            elem = ot[1] if ot[0] == "list" else T_ANY
            return ValInfo.of(("opt", elem), taint=taint)
        if method in ("filter", "map"):
            elem = ot[1] if ot[0] == "list" else self.fresh()
            lenv = {n: i.clone() for n, i in env.items()}
            lam = expr.items[0] if expr.items else None
            mapped = elem
            if lam is not None and lam.kind == "lambda" and lam.params:
                lenv[lam.params[0].name] = ValInfo.of(elem)
                bv = self.check_expr(lam.body, lenv, allowed)
                mapped = bv.ty if method == "map" else elem
            elif lam is not None:
                self.check_expr(lam, env, allowed)
            return ValInfo.of(("list", self.resolve(mapped)), taint=taint)
        if method == "sum":
            elem = ot[1] if ot[0] == "list" else T_F64
            return ValInfo.of(elem, taint=taint)
        if method == "iter":
            return ValInfo.of(ot if ot[0] == "list" else ("list", T_ANY), taint=taint)
        if method == "contains":
            for a in expr.items:
                self.check_expr(a, env, allowed)
            return ValInfo.of(T_BOOL, taint=taint)
        if method == "keys":
            return ValInfo.of(("list", T_STR), taint=taint)
        if method == "values":
            return ValInfo.of(("list", T_ANY), taint=taint)
        if method == "get":
            for a in expr.items:
                self.check_expr(a, env, allowed)
            return ValInfo.of(T_ANY, taint=taint)
        # calling a fn-typed struct field: b.f(args)
        if ot[0] == "struct":
            fmap = dict(self.prog.struct_fields.get(ot[1], []))
            if method in fmap:
                ft = self.resolve(fmap[method])
                if ft[0] == "fn":
                    self.fn_field_calls.add(sp.start)
                    for i, a in enumerate(expr.items):
                        av = self.check_expr(a, env, allowed)
                        if i < len(ft[1]):
                            self.unify(self.cur_sym, av.ty, ft[1][i], a.span)
                    return ValInfo.of(ft[2], taint=taint)
        # unknown method: on closed user types (struct/enum) an
        # unresolved method is a hallucination -- diagnose with the
        # exact valid set. Other receiver kinds stay lenient
        # (Tier-0 std growth: checker method tables lag the runtime).
        if ot[0] == "struct" or (ot[0] == "enum" and ot[1] != "inline"):
            self.diag("E104", self.cur_sym, sp,
                      f"'{ty_str(ot)}' has no method '{method}'",
                      have=ty_str(ot), need="known method",
                      candidates=self._method_candidates(ot))
        for a in expr.items:
            self.check_expr(a, env, allowed)
        return ValInfo.of(T_ANY, taint=taint)


    # ------------------------------------------------------------ par / summaries
    def _qname_of(self, dotted):
        if not dotted:
            return None
        if dotted in self.prog.fns:
            return dotted
        q = self.prog.fn_by_short.get(dotted.rsplit(".", 1)[-1])
        if q:
            return q
        s = self.prog.fns.get(f"std::{dotted}")
        return s and f"std::{dotted}" or None

    def _fn_summary(self, qname, seen=frozenset()):
        """(writes, guarded, capwrites) over parameter indexes for a fn.

        writes: params mutated unguarded; guarded: params mutated only
        while held under their own lock(); capwrites: mutating
        capability ops (fs.write/net.post/http.post) reachable.
        """
        if qname in self._summary_cache and not seen:
            return self._summary_cache[qname]
        sig = self.prog.fns.get(qname)
        decl = sig.decl if sig else None
        empty = (set(), set(), set())
        if decl is None or qname in seen:
            return empty
        seen = seen | {qname}
        pindex = {p.name: i for i, p in enumerate(decl.params)}
        # local aliases of params: let n = p  (two passes for chains)
        aliases = {}
        for _pass in range(2):
            for node in _walk(decl.body):
                if type(node).__name__ == "Stmt" and node.kind == "let" \
                        and node.expr is not None and node.expr.kind == "var":
                    root = node.expr.value
                    while root in aliases:
                        root = aliases[root]
                    if root in pindex:
                        aliases[node.name] = root
        writes, guarded, caps = set(), set(), set()
        held: set = set()

        def root_idx(expr):
            r = _root_var(expr)
            while r in aliases:
                r = aliases[r]
            return pindex.get(r) if r else None

        def mark_write(idx):
            if idx is None:
                return
            (guarded if idx in held else writes).add(idx)

        def scan_expr(e):
            if e is None:
                return
            if e.kind == "await":
                mark_write(root_idx(e.a))
                return
            if e.kind == "call":
                dotted = self._dotted(e.a)
                if dotted in MUTATING_CAP_OPS:
                    caps.add(dotted)
                if e.a.kind == "field":
                    meth = e.a.value
                    ridx = root_idx(e.a.a)
                    if meth == "lock" and ridx is not None:
                        held.add(ridx)
                    elif meth == "unlock" and ridx is not None:
                        held.discard(ridx)
                    elif meth in ("set", "push", "append"):
                        mark_write(ridx)
                    scan_expr(e.a.a)
                else:
                    q = self._qname_of(dotted or (e.a.value if e.a.kind == "var" else None))
                    if q:
                        sw, sg, sc = self._fn_summary(q, seen)
                        caps.update(sc)
                        for j, arg in enumerate(e.items):
                            ridx = root_idx(arg)
                            if ridx is None:
                                continue
                            if j in sw:
                                mark_write(ridx)
                            elif j in sg:
                                guarded.add(ridx)
                for arg in e.items:
                    scan_expr(arg)
                return
            if e.kind == "lambda":
                scan_expr(e.body)
                return
            if e.kind == "match":
                scan_expr(e.a)
                for _pat, payload, is_block in e.items:
                    if is_block:
                        scan_stmts(payload)
                    else:
                        scan_expr(payload)
                return
            if e.a is not None:
                scan_expr(e.a)
            if e.b is not None:
                scan_expr(e.b)
            for it in e.items:
                if type(it).__name__ == "Expr":
                    scan_expr(it)
                elif isinstance(it, tuple):
                    for x in it:
                        if type(x).__name__ == "Expr":
                            scan_expr(x)

        def scan_stmts(stmts):
            for st in stmts or []:
                k = st.kind
                if k == "let":
                    scan_expr(st.expr)
                elif k in ("ret", "expr", "assert"):
                    scan_expr(st.expr)
                elif k == "assign":
                    if st.target is not None and st.target.kind in ("field", "index"):
                        mark_write(root_idx(st.target))
                    scan_expr(st.expr)
                elif k == "if":
                    scan_expr(st.cond)
                    scan_stmts(st.then)
                    scan_stmts(st.els)
                elif k == "while":
                    scan_expr(st.cond)
                    scan_stmts(st.then)
                elif k == "for":
                    scan_expr(st.expr)
                    scan_stmts(st.then)
                elif k == "with":
                    scan_expr(st.expr)
                    scan_stmts(st.then)
                elif k == "match":
                    scan_expr(st.expr)
                    for _pat, payload, is_block in st.cases:
                        if is_block:
                            scan_stmts(payload)
                        else:
                            scan_expr(payload)

        scan_stmts(decl.body)
        result = (writes, guarded, caps)
        if len(seen) == 1:
            self._summary_cache[qname] = result
        return result

    def _branch_rw(self, expr, env):
        reads, writes, guarded, caps = set(), set(), set(), set()

        def rec(e, bound):
            if e is None:
                return
            k = e.kind
            if k == "var":
                if e.value in env and e.value not in bound:
                    reads.add(e.value)
                return
            if k == "lambda":
                rec(e.body, bound | {p.name for p in e.params})
                return
            if k == "match":
                rec(e.a, bound)
                for pat, payload, is_block in e.items:
                    b2 = bound | ({pat.value} if pat.kind == "bind" else set())
                    if is_block:
                        for node in _walk(payload):
                            if type(node).__name__ == "Expr":
                                rec(node, b2)
                    else:
                        rec(payload, b2)
                return
            if k == "await":
                root = _root_var(e.a)
                if root in env and root not in bound:
                    writes.add(root)
                return
            if k == "call":
                dotted = self._dotted(e.a)
                if dotted in MUTATING_CAP_OPS:
                    caps.add(dotted)
                if e.a.kind == "field":
                    meth = e.a.value
                    root = _root_var(e.a.a)
                    if root in env and root not in bound and meth in ("push", "append", "set"):
                        writes.add(root)
                    rec(e.a.a, bound)
                else:
                    q = self._qname_of(dotted or (e.a.value if e.a.kind == "var" else None))
                    if q:
                        sw, sg, sc = self._fn_summary(q)
                        caps.update(sc)
                        for j, arg in enumerate(e.items):
                            root = _root_var(arg)
                            if root is None or root not in env or root in bound:
                                continue
                            if j in sw:
                                writes.add(root)
                            elif j in sg:
                                guarded.add(root)
                for arg in e.items:
                    rec(arg, bound)
                return
            if e.a is not None:
                rec(e.a, bound)
            if e.b is not None:
                rec(e.b, bound)
            for it in e.items:
                if type(it).__name__ == "Expr":
                    rec(it, bound)
                elif isinstance(it, tuple):
                    for x in it:
                        if type(x).__name__ == "Expr":
                            rec(x, bound)

        rec(expr, set())
        reads -= writes
        reads -= guarded
        return reads, writes, guarded, caps

    def _check_await(self, expr, env, allowed) -> ValInfo:
        sp = expr.span
        operand = expr.a
        if operand is None or operand.kind != "var":
            self.diag("E167", self.cur_sym, sp,
                      "await operand must be a task variable (bind the task first)",
                      have=operand.kind if operand is not None else "none",
                      need="Task[T] variable", fix_ins="let t = ", fix_at=sp.start)
            if operand is not None:
                self.check_expr(operand, env, allowed, consume=False)
            return ValInfo.of(self.fresh())
        ov = self.check_expr(operand, env, allowed, consume=False)
        ot = self.resolve(ov.ty)
        bt = base_of(ot)
        if bt[0] != "task":
            self.diag("E167", self.cur_sym, sp,
                      f"await of non-task value of type {ty_str(ot)}",
                      have=ty_str(ot), need="Task[T]")
            return ValInfo.of(self.fresh(), taint=ov.taint)
        for eff in sorted(bt[2]):
            if eff not in allowed:
                self.diag("E201", self.cur_sym, sp,
                          f"awaiting runs !{eff} code; missing effect !{eff} in function signature",
                          have="pure" if not allowed else ",".join(sorted(allowed)),
                          need=f"!{eff}", fix_ins=f" !{eff}", fix_at=self.cur_effect_end)
        if self.cur_is_async and not self._await_stmt_ok:
            self.diag("E167", self.cur_sym, sp,
                      "await inside an async fn must be a whole statement "
                      "(let x = await t / x = await t / ret await t / bare await t); "
                      "hoist it out of the larger expression",
                      have="nested await", need="statement-position await")
        return ValInfo.of(bt[1], taint=ov.taint)

    def check_par(self, expr, env, allowed) -> ValInfo:
        sp = expr.span
        infos = [self._branch_rw(b, env) for b in expr.items]
        elem = self.fresh()
        for b in expr.items:
            _save = list(self.held_locks)
            bv = self.check_expr(b, env, allowed)
            self.held_locks = _save
            self.unify(self.cur_sym, bv.ty, elem, b.span)
        n = len(infos)
        _reported = set()
        for i in range(n):
            for j in range(n):
                if i == j:
                    continue
                bad = infos[i][1] & (infos[j][1] | infos[j][0] | infos[j][2])
                if bad:
                    v = sorted(bad)[0]
                    _key = (min(i, j), max(i, j), v)
                    if _key in _reported:
                        continue
                    _reported.add(_key)
                    self.diag("E151", self.cur_sym, sp,
                              f"par branches {i} and {j} share mutable '{v}'",
                              have=f"branch {i} writes {v}",
                              need="disjoint branches or a Mutex guard")
        for i in range(n):
            for j in range(i + 1, n):
                capbad = infos[i][3] & infos[j][3]
                if capbad:
                    op = sorted(capbad)[0]
                    self.diag("E151", self.cur_sym, sp,
                              f"par branches {i} and {j} both perform {op} (shared mutating capability)",
                              have=op, need="one writer, or sequence the calls")
        return ValInfo.of(("list", self.resolve(elem)))


def span_of(expr, default):
    return getattr(expr, "span", default)


def prepare_program(files: dict):
    """files: {module: FileAST} -> (Program, Checker) fully registered.

    Order matters: structs/enums -> refined aliases -> struct fields ->
    fn signatures -> per-fn checking (``checker.check_program()``).
    """
    from .derive import expand_derives
    derive_errors = expand_derives(files)
    prog = Program()
    prog.modules.update(files)
    for mod, f in files.items():
        for it in f.items:
            tn = type(it).__name__
            if tn == "TypeDef" and it.kind == "struct":
                prog.structs[it.name] = {}
                prog.struct_fields[it.name] = list(it.fields)
            elif tn == "EnumDef":
                prog.enums[it.name] = list(it.variants)
    checker = Checker(prog)
    for code, sym_, span_, msg_, have_, need_ in derive_errors:
        checker.diag(code, sym_, span_, msg_, have_, need_)
    # refined alias registry (idempotent; check_program also ensures it)
    checker._register_refined()
    for name, fields in list(prog.struct_fields.items()):
        converted = [(fn, checker.tyref_to_ty(ft)) for fn, ft in fields]
        prog.struct_fields[name] = converted
        prog.structs[name] = dict(converted)
    for mod, f in files.items():
        for it in f.items:
            if type(it).__name__ == "FnDef" and it.kind == "fn":
                gmap = {g: checker.fresh() for g, _ in it.generics}
                params = []
                for p in it.params:
                    ty = checker.tyref_to_ty(p.ty, gmap) if p.ty else checker.fresh()
                    own = "~" if p.own == "~" else "own" if p.own == "own" else "arc"
                    params.append((p.name, ty, own, p.secret))
                ret = checker.tyref_to_ty(it.ret, gmap) if it.ret else T_VOID
                ret_own = "~" if it.ret and it.ret.own == "~" else "arc"
                err_ty = checker.tyref_to_ty(it.err_ty, gmap) if getattr(it, "err_ty", None) else None
                qname = f"{mod}::{it.name}"
                prog.fns[qname] = FnSig(params, ret, set(it.effects), ret_own, it, err_ty)
                prog.fn_by_short[it.name] = qname
    return prog, checker
