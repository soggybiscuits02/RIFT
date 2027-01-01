"""Tier-2 verification: AST -> SMT-LIB2 obligations for @verify fns.

Opt-in (`rift check --prove`); Tier-0 never pays solver latency.

Modes
-----
* integer (`@verify`): QF_LIA over params, with explicit length
  variables for collections (`len__xs >= 0`, literal lengths,
  push/pop/slice length axioms — quantifier-free, no Z3 hangs).
* bitvector (`@verify(bv)`): QF_BV, 64-bit words, exact machine
  arithmetic; +,-,* emit overflow obligations (signed/unsigned
  add/sub via native 64-bit sign predicates — a 128-bit
  sign-extend comparison is ill-sorted if one side is extracted
  to 64 bits, which used to parse-fail into E232; `*` compares
  full 128-bit products), / and % emit divisor-nonzero obligations.

Obligations are checked one at a time under a 2s solver timeout:
`ens` clauses, `assert` statements, index bounds, arithmetic
overflow and division-by-zero. Outcomes map to diagnostics:
proved (unsat), E230 with a counterexample model (sat), E232 on
solver unknown/timeout — never silently "proved".

Body modelling is a straight-line symbolic execution over the AST
(let/assign/ret/assert, push/pop/slice, simple ifs). Plain calls
are summarized compositionally (v0.4 #5): the callee's `req` becomes
call-site obligations, its modelled `ens` becomes path-local
assumptions over a fresh result constrained by return-type ranges,
`old(param)` rewrites to the pre-call argument, and only mutable
collection arguments are havoc'd. Callee bodies are never examined,
so a messy callee cannot poison its callers. Anything else outside
the translatable subset (loops, struct fields) is counted as
`unsupported`, which downgrades the fn status rather than being
dropped silently. Solvers: z3/bitwuzla/cvc5 binary on
PATH, else the `z3` Python package if importable.
"""
from __future__ import annotations

import os
import re
import shutil
import subprocess

from .contracts import extract_old_args, old_key

I64_MIN = -9223372036854775808
I64_MAX = 9223372036854775807
U64_MASK = (1 << 64) - 1
TIMEOUT_MS = 2000


class _Unsupported(Exception):
    pass


# ------------------------------------------------------------------ solver
def _find_binary():
    return shutil.which("z3") or shutil.which("bitwuzla") or shutil.which("cvc5")


def solver_available():
    if _find_binary():
        return True
    try:
        import z3  # noqa: F401
        return True
    except Exception:
        return False


def _parse_smt_value(tok):
    """SMT-LIB model value -> int (raw unsigned for bitvectors)."""
    tok = tok.strip()
    if tok.startswith("#x") or tok.startswith("#b") or tok[0:1].isdigit():
        tok = tok.rstrip(")")
    if tok.startswith("#x"):
        return int(tok[2:], 16)
    if tok.startswith("#b"):
        return int(tok[2:], 2)
    if tok.startswith("(_ bv"):
        inner = tok[5:]
        num = inner.split()[0].rstrip(")")
        return int(num) & U64_MASK
    if tok.startswith("(- "):
        return -int(tok[3:].rstrip(")").strip())
    return int(tok)


def _model_pairs(text):
    """Yield (name, value_text) from get-model output."""
    out = {}
    i = 0
    while True:
        j = text.find("(define-fun", i)
        if j < 0:
            break
        s = text[j + len("(define-fun"):]
        m = re.match(r"\s+(\S+)\s+", s)
        if not m:
            break
        name = m.group(1)
        s = s[m.end():]

        def take(s):
            s = s.lstrip()
            if s.startswith("("):
                depth = 0
                k = 0
                while k < len(s):
                    if s[k] == "(":
                        depth += 1
                    elif s[k] == ")":
                        depth -= 1
                        if depth == 0:
                            return s[:k + 1], s[k + 1:]
                    k += 1
                return s, ""
            parts = s.split(None, 1)
            return parts[0], (parts[1] if len(parts) > 1 else "")

        _args, s = take(s)          # () arg list
        _sort, s = take(s)
        val, s2 = take(s)
        out[name] = val
        i = len(text) - len(s2)
    return out



def _bv_num(v):
    """BitVecNumRef -> unsigned int across z3 API versions."""
    for meth in ("as_unsigned", "as_long"):
        fn = getattr(v, meth, None)
        if fn is not None:
            try:
                return int(fn())
            except Exception:
                pass
    return int(str(v)) & U64_MASK


def solve_query(text, timeout_ms=TIMEOUT_MS):
    """Solve one query script (declares + asserts + one check-sat).

    Returns (status, model) with status in
    proved|refuted|unknown|solver-missing; model maps solver var
    names to raw ints when refuted (bitvector values unsigned)."""
    if os.environ.get("RIFT_FORCE_SMT_UNKNOWN") == "1":
        # Test/debug seam: force the E232 path deterministically.
        return "unknown", None
    binary = _find_binary()
    if binary:
        try:
            p = subprocess.run([binary, "-smt2", "-in"],
                               input=text + "\n(get-model)\n",
                               capture_output=True, text=True,
                               timeout=max(6, timeout_ms // 1000 + 4))
            out = (p.stdout or "") + (p.stderr or "")
        except Exception:
            return "unknown", None
        first = out.strip().splitlines()[0] if out.strip() else ""
        if first.startswith("unsat"):
            return "proved", None
        if first.startswith("sat"):
            model = {}
            for name, val in _model_pairs(out).items():
                try:
                    model[name] = _parse_smt_value(val)
                except Exception:
                    continue
            return "refuted", model
        return "unknown", None
    try:
        import z3
    except Exception:
        return "solver-missing", None
    lines = []
    for ln in text.splitlines():
        s = ln.strip()
        if s.startswith("(set-logic") or s.startswith("(set-option") \
                or s.startswith("(check-sat") or s.startswith("(get-model"):
            continue
        lines.append(ln)
    try:
        asserts = z3.parse_smt2_string("\n".join(lines))
        solver = z3.Solver()
        solver.set("timeout", timeout_ms)
        try:
            solver.add(asserts)
        except Exception:
            solver.add(list(asserts))
        r = solver.check()
        if r == z3.unsat:
            return "proved", None
        if r == z3.sat:
            m = solver.model()
            model = {}
            # m.decls() can be empty for parsed SMT (consts created
            # by parse_smt2_string are not registered decls), so
            # also harvest consts straight from the formula and
            # evaluate with model completion (unconstrained vars
            # otherwise vanish from the model entirely).
            consts = {}

            def _harvest(e):
                if z3.is_const(e):
                    consts[e.decl()] = e
                for c in e.children():
                    _harvest(c)

            try:
                for a in asserts:
                    _harvest(a)
            except Exception:
                pass
            for d in m.decls():
                consts.setdefault(d, None)
            for d, e in consts.items():
                try:
                    v = m.eval(d if e is None else e, model_completion=True)
                    if z3.is_bv_value(v):
                        model[d.name()] = _bv_num(v)
                    elif z3.is_int_value(v):
                        model[d.name()] = v.as_long()
                    elif z3.is_true(v):
                        model[d.name()] = 1
                    elif z3.is_false(v):
                        model[d.name()] = 0
                except Exception:
                    continue
            return "refuted", model
        return "unknown", None
    except Exception:
        return "unknown", None


def solve_smt(smt: str, timeout: int = 10):
    """Legacy helper: (status, raw) for a whole script."""
    status, _model = solve_query(smt, timeout_ms=int(timeout * 1000))
    return status, ""


# ------------------------------------------------------------------ litmus
def _lit(v, bv):
    if bv:
        return f"(_ bv{v & U64_MASK} 64)"
    return str(v)


def _ty_is_collection(ty):
    if ty is None:
        return False
    return ty.name in ("list", "str") or ty.name.startswith("[")


def _ty_signed(ty):
    n = (ty.name or "") if ty else ""
    return n in ("i64", "i32", "i16", "i8") or (n.startswith("i") and n[1:].isdigit())


def _ty_prim(ty):
    return (ty.name or "") if ty else ""


def _classify_ty(ty):
    """Summary modelling class for a resolved checker Ty tuple:
    ("int", signed) | ("bool",) | ("len",) | None (unmodeled)."""
    if not ty:
        return None
    k = ty[0]
    if k == "int":
        return ("int", bool(ty[1]))
    if k == "bool":
        return ("bool",)
    if k == "refined":
        base = ty[1]
        if base[0] == "int":
            return ("int", bool(base[1]))
        if base[0] == "str":
            return ("len",)
        return None
    if k in ("list", "str"):
        return ("len",)
    return None


class _State:
    __slots__ = ("scalar", "group_of", "group_len", "group_ver", "elem_memo",
                 "pending", "asserts", "_ret", "_poisoned")

    def __init__(self):
        self.scalar = {}      # name -> (smt, is_bool, signed)
        self.group_of = {}    # name -> gid  (collection variables)
        self.group_len = {}   # gid -> smt len expr
        self.group_ver = {}   # gid -> int (mutation version)
        self.elem_memo = {}   # (gid, idx_smt, ver) -> smt
        self.pending = []     # [(cond_smt, res_smt, res_len_smt, asserts)]
        # Path-local assumptions (callee-summary ens + result type
        # ranges + havoc lengths). Branch-local entries are wrapped
        # in (=> guard ...) at merges, so snapshots are sound in any
        # obligation context.
        self.asserts = []
        self._ret = None      # (scalar_tuple | "unknown" | None, len_smt|None)
        self._poisoned = False

    def copy(self):
        s = _State()
        s.scalar = dict(self.scalar)
        s.group_of = dict(self.group_of)
        s.group_len = dict(self.group_len)
        s.group_ver = dict(self.group_ver)
        s.elem_memo = dict(self.elem_memo)
        s.pending = list(self.pending)
        s.asserts = list(self.asserts)
        s._ret = self._ret
        s._poisoned = self._poisoned
        return s


class _SymExec:
    """Symbolic execution of one @verify fn into obligations."""

    def __init__(self, decl, bv, total_mode=False, prog=None, caller_qname=None):
        self.decl = decl
        self.bv = bv
        # v0.4 #5: prog enables compositional callee summaries (None
        # keeps the legacy behaviour — used by the @total walker).
        self.prog = prog
        self.caller_module = caller_qname.split("::", 1)[0] if caller_qname else None
        # total_mode (@total panic-freedom): plain user calls return a
        # fresh unconstrained value instead of counting unsupported, so
        # recursive fns can still get overflow/div obligations for
        # their own argument expressions. @verify keeps old behaviour.
        self.total_mode = total_mode
        self.declares = []
        self.entry_asserts = []     # len >= 0, narrow ranges, old equalities
        self.req_asserts = []
        self.obligations = []       # dicts: kind/line/msg/goal/path/fix
        self.unsupported = 0
        self._fresh_n = 0
        self._gid_n = 0
        self.old_map = {}           # old_key -> ("scalar", smt) | ("len", smt)
        self.param_meta = {}        # name -> dict(kind, signed, tyname)
        self.req_failed = False
        self._obl_on = True   # overflow/divzero obligations (body only)
        self.body_failed = False
        self.res = None             # (smt, is_bool, signed) when scalar
        self.res_len = None
        self.res_known = False

    # -------------------------------------------------------------- helpers
    def fresh(self, prefix, sort=None):
        self._fresh_n += 1
        name = f"{prefix}_{self._fresh_n}"
        sort = sort or ("(_ BitVec 64)" if self.bv else "Int")
        self.declares.append(f"(declare-const {name} {sort})")
        return name

    def new_group(self, st, len_smt):
        self._gid_n += 1
        gid = f"g{self._gid_n}"
        st.group_len[gid] = len_smt
        st.group_ver[gid] = 0
        return gid

    def declare_param(self, p):
        name = p.name
        ty = p.ty
        tyname = _ty_prim(ty)
        if _ty_is_collection(ty):
            self.param_meta[name] = {"kind": "len", "signed": False, "tyname": tyname}
            return
        if tyname == "bool":
            self.param_meta[name] = {"kind": "bool", "signed": False, "tyname": tyname}
            self.declares.append(f"(declare-const {name} Bool)")
            return
        if tyname in ("f64", "float"):
            self.param_meta[name] = {"kind": "other", "signed": False, "tyname": tyname}
            return
        signed = _ty_signed(ty)
        self.param_meta[name] = {"kind": "int", "signed": signed, "tyname": tyname}
        sort = "(_ BitVec 64)" if self.bv else "Int"
        self.declares.append(f"(declare-const {name} {sort})")
        if self.bv:
            maxs = {"u8": 255, "u16": 65535, "u32": 4294967295,
                    "i8": (127, -128), "i16": (32767, -32768),
                    "i32": (2147483647, -2147483648)}
            if tyname in ("u8", "u16", "u32"):
                self.entry_asserts.append(
                    f"(bvule {name} {_lit(maxs[tyname], True)})")
            elif tyname in maxs:
                hi, lo = maxs[tyname]
                self.entry_asserts.append(
                    f"(and (bvsle {name} {_lit(hi, True)}) (bvsge {name} {_lit(lo, True)}))")
        elif tyname in ("u8", "u16", "u32", "u64"):
            self.entry_asserts.append(f"(>= {name} 0)")

    # ------------------------------------------------------------ lengths
    def tx_len(self, expr, st, path):
        """SMT length expression for a collection expression."""
        if self.bv:
            raise _Unsupported("len in bv mode")
        k = expr.kind
        if k == "paren":
            return self.tx_len(expr.a, st, path)
        if k == "var":
            gid = st.group_of.get(expr.value)
            if gid is None:
                raise _Unsupported(f"no tracked len for {expr.value}")
            return st.group_len[gid]
        if k == "old":
            inner = expr.items[0] if expr.items else None
            hit = self.old_map.get(old_key(inner)) if inner is not None else None
            if hit and hit[0] == "len":
                return hit[1]
            raise _Unsupported("old() len")
        if k == "list":
            for it in expr.items:
                try:
                    self.tx(it, st, path)
                except _Unsupported:
                    self.unsupported += 1
            return str(len(expr.items))
        if k == "call" and expr.a is not None and expr.a.kind == "field" \
                and expr.a.value == "slice" and len(expr.items) >= 1:
            base_len = self.tx_len(expr.a.a, st, path)
            lo, _lb, _ls = self.tx(expr.items[0], st, path)
            hiv = expr.items[1] if len(expr.items) > 1 else None
            hi = self.tx(hiv, st, path)[0] if hiv is not None else base_len
            # clamped slice semantics (matches runtime): lo'/hi' clamped
            # to [0, len]; result empty when hi' <= lo'.
            lo2 = f"(ite (< {lo} 0) 0 (ite (> {lo} {base_len}) {base_len} {lo}))"
            hi2 = f"(ite (< {hi} 0) 0 (ite (> {hi} {base_len}) {base_len} {hi}))"
            return f"(ite (<= {hi2} {lo2}) 0 (- {hi2} {lo2}))"
        if k == "call" and self.prog is not None:
            resolved = self._resolve_callee(expr)
            if resolved is not None and _classify_ty(resolved[1].ret) == ("len",):
                return self._summary_call(expr, st, path, resolved, want_len=True)
        raise _Unsupported(f"len of {k}")

    # ------------------------------------------------------------ scalars
    def _obligation(self, kind, expr, goal, path, msg, fix=None, asserts=None):
        self.obligations.append({
            "kind": kind, "line": expr.span.line if expr.span else 0,
            "msg": msg, "goal": goal, "path": list(path), "fix": fix,
            "asserts": list(asserts) if asserts else []})

    def _record_overflow(self, expr, result, a, b, op, signed, path, asserts=None):
        if not self._obl_on:
            return
        if self.bv:
            zero = _lit(0, True)
            if op == "-" and not signed:
                goal = f"(bvuge {a} {b})"
                self._obligation("overflow", expr, goal, path,
                                 "arithmetic '-' may underflow u64",
                                 {"ins": "guard against 64-bit underflow (see E152)"},
                                 asserts=asserts)
                return
            bop = {"+" : "bvadd", "-": "bvsub", "*": "bvmul"}[op]
            r = f"({bop} {a} {b})"
            if signed and op == "+":
                # overflow iff same-sign operands yield opposite-sign result
                goal = (f"(not (or (and (bvslt {a} {zero}) (bvslt {b} {zero}) "
                        f"(bvsge {r} {zero})) (and (bvsge {a} {zero}) "
                        f"(bvsge {b} {zero}) (bvslt {r} {zero}))))")
            elif signed and op == "-":
                # overflow iff a>=0>b with r<0, or a<0<=b with r>=0
                goal = (f"(not (or (and (bvsge {a} {zero}) (bvslt {b} {zero}) "
                        f"(bvslt {r} {zero})) (and (bvslt {a} {zero}) "
                        f"(bvsge {b} {zero}) (bvsge {r} {zero}))))")
            elif op == "+":
                # unsigned add wraps iff the result falls below a
                goal = f"(bvuge {r} {a})"
            elif signed:
                # *: full-width 128-bit compare (extracting one side
                # to 64 bits is ill-sorted and parse-fails to E232)
                ea = f"((_ sign_extend 64) {a})"
                eb = f"((_ sign_extend 64) {b})"
                goal = f"(= ({bop} {ea} {eb}) ((_ sign_extend 64) {r}))"
            else:
                # unsigned *: high half of the zero-extended product is 0
                ea = f"((_ zero_extend 64) {a})"
                eb = f"((_ zero_extend 64) {b})"
                goal = f"(= ((_ extract 127 64) ({bop} {ea} {eb})) {zero})"
            fix = "guard against 64-bit overflow (see E152)"
        else:
            if signed:
                goal = f"(and (>= {result} {I64_MIN}) (<= {result} {I64_MAX}))"
                fix = "guard against i64 overflow (see E152)"
            elif op == "-":
                goal = f"(>= {result} 0)"
                fix = "guard against u64 underflow (see E152)"
            else:
                goal = f"(and (>= {result} 0) (<= {result} {U64_MASK}))"
                fix = "guard against u64 overflow (see E152)"
        self._obligation("overflow", expr, goal, path,
                         f"arithmetic '{op}' may overflow", {"ins": fix},
                         asserts=asserts)

    def tx(self, expr, st, path):
        """Translate a scalar expr -> (smt, is_bool, signed)."""
        k = expr.kind
        if k == "int":
            return _lit(int(expr.value), self.bv), False, int(expr.value) < 0
        if k == "bool":
            return ("true" if expr.value else "false"), True, False
        if k == "paren":
            return self.tx(expr.a, st, path)
        if k == "var":
            hit = st.scalar.get(expr.value)
            if hit is None:
                raise _Unsupported(f"untracked var {expr.value}")
            return hit
        if k == "old":
            inner = expr.items[0] if expr.items else None
            hit = self.old_map.get(old_key(inner)) if inner is not None else None
            if hit and hit[0] == "scalar":
                meta = self.param_meta.get(inner.value) if inner.kind == "var" else None
                return hit[1], False, bool(meta and meta["signed"])
            raise _Unsupported("old() scalar")
        if k == "unop":
            a, isb, signed = self.tx(expr.a, st, path)
            if expr.value == "!":
                if not isb:
                    raise _Unsupported("! on non-bool")
                return f"(not {a})", True, False
            if expr.value == "-":
                if isb:
                    raise _Unsupported("unary - on bool")
                if self.bv:
                    if signed and self._obl_on:
                        self._obligation(
                            "overflow", expr,
                            f"(not (= {a} {_lit(I64_MIN, True)}))", path,
                            "unary '-' may overflow i64 (INT_MIN)",
                            {"ins": "guard: if a == INT_MIN the negation traps (E152)"},
                            asserts=list(st.asserts))
                    return f"(bvneg {a})", False, signed
                return f"(- {a})", False, signed
            raise _Unsupported(f"unop {expr.value}")
        if k == "binop":
            return self._tx_binop(expr, st, path)
        if k == "index":
            arr = expr.a
            if arr.kind != "var" or arr.value not in st.group_of:
                raise _Unsupported("index of untracked collection")
            gid = st.group_of[arr.value]
            idx, _ib, _is = self.tx(expr.b, st, path)
            if self.bv:
                raise _Unsupported("index in bv mode")
            ln = st.group_len[gid]
            from .fmt import format_expr
            try:
                idx_txt = format_expr(expr.b, 0)
            except Exception:
                idx_txt = "idx"
            self._obligation(
                "bounds", expr,
                f"(and (>= {idx} 0) (< {idx} {ln}))", path,
                f"index {idx_txt} may be out of bounds for '{arr.value}'",
                {"ins": f"req {idx_txt} < {arr.value}.len()"},
                asserts=list(st.asserts))
            key = (gid, idx, st.group_ver.get(gid, 0))
            hit = st.elem_memo.get(key)
            if hit is None:
                hit = self.fresh("elem")
                st.elem_memo[key] = hit
            return hit, False, False
        if k == "call":
            return self._tx_call(expr, st, path)
        if k == "force":
            return self.tx(expr.a, st, path)
        raise _Unsupported(k)

    def _tx_binop(self, expr, st, path):
        op = expr.value
        a, ab, asg = self.tx(expr.a, st, path)
        b, bb, bsg = self.tx(expr.b, st, path)
        signed = asg or bsg
        if op in ("and", "or"):
            if not (ab and bb):
                raise _Unsupported(f"{op} on non-bool")
            return f"({op} {a} {b})", True, False
        if op in ("&", "|", "^", "<<", ">>"):
            if not self.bv or ab or bb:
                raise _Unsupported(f"bitwise {op} outside bv mode")
            m = {"&": "bvand", "|": "bvor", "^": "bvxor",
                 "<<": "bvshl", ">>": "bvashr" if signed else "bvlshr"}
            return f"({m[op]} {a} {b})", False, signed
        if ab or bb:
            if op == "==":
                return f"(= {a} {b})", True, False
            if op == "!=":
                return f"(distinct {a} {b})", True, False
            raise _Unsupported(f"bool {op}")
        if op in ("+", "-", "*"):
            if self.bv:
                m = {"+" : "bvadd", "-": "bvsub", "*": "bvmul"}[op]
                nat = {"+" : "+", "-": "-", "*": "*"}[op]
                res = f"({m} {a} {b})"
                self._record_overflow(expr, res, a, b, nat, signed, path,
                                      asserts=list(st.asserts))
                return res, False, signed
            m = {"+" : "+", "-": "-", "*": "*"}[op]
            res = f"({m} {a} {b})"
            self._record_overflow(expr, res, a, b, op, signed, path,
                                  asserts=list(st.asserts))
            return res, False, signed
        if op in ("/", "%"):
            zero = _lit(0, self.bv)
            if self._obl_on:
                self._obligation("divzero", expr, f"(not (= {b} {zero}))", path,
                                 f"divisor of '{op}' may be zero",
                                 {"ins": f"req the divisor of '{op}' is non-zero"},
                                 asserts=list(st.asserts))
            if self.bv:
                if signed:
                    if op == "/" and self._obl_on:
                        self._obligation(
                            "overflow", expr,
                            f"(not (and (= {a} {_lit(I64_MIN, True)}) "
                            f"(= {b} {_lit(-1, True)})))", path,
                            "signed division INT_MIN / -1 overflows",
                            {"ins": "guard INT_MIN / -1 (E152)"},
                            asserts=list(st.asserts))
                    return f"(bvsdiv {a} {b})" if op == "/" else f"(bvsrem {a} {b})", False, signed
                return f"(bvudiv {a} {b})" if op == "/" else f"(bvurem {a} {b})", False, signed
            m = "div" if op == "/" else "mod"
            return f"({m} {a} {b})", False, signed
        if op in ("==", "!=", "<", "<=", ">", ">="):
            if self.bv:
                if op == "==":
                    return f"(= {a} {b})", True, False
                if op == "!=":
                    return f"(distinct {a} {b})", True, False
                sfx = {"<": "lt", "<=": "le", ">": "gt", ">=": "ge"}[op]
                pre = "bvs" if signed else "bvu"
                return f"({pre}{sfx} {a} {b})", True, False
            m = {"==": "=", "!=": "distinct", "<": "<", "<=": "<=",
                 ">": ">", ">=": ">="}[op]
            return f"({m} {a} {b})", True, False
        raise _Unsupported(f"binop {op}")

    def _resolve_callee(self, expr):
        # (qname, FnSig) for a plain `g(args)` or dotted `mod.g(args)`
        # call in self.prog, else None. Caller-module first, then a
        # unique short-name match (checker-resolved names win).
        callee = expr.a
        if callee is None or self.prog is None:
            return None
        fns = self.prog.fns
        cands = []
        if callee.kind == "var":
            if self.caller_module:
                cands.append(f"{self.caller_module}::{callee.value}")
            cands.append(callee.value)
        elif callee.kind == "field" and callee.a is not None \
                and callee.a.kind == "var":
            cands.append(f"{callee.a.value}::{callee.value}")
            cands.append(f"std::{callee.a.value}::{callee.value}")
        for q in cands:
            sig = fns.get(q)
            if sig is not None:
                return (q, sig)
        if callee.kind == "var":
            hits = [q for q in fns if q.split("::")[-1] == callee.value]
            if len(hits) == 1:
                return (hits[0], fns[hits[0]])
        return None

    def _range_asserts(self, ty, smt):
        # Type-invariant asserts for a fresh summary result of type ty
        # (refined ranges honored in both modes; int-mode narrow and
        # 64-bit full ranges included so fresh results are usable).
        out = []
        rng = None
        if ty[0] == "refined" and ty[1][0] == "int":
            rng = (int(ty[2][0]), int(ty[2][1]))
        elif ty[0] == "int":
            signed, bits = bool(ty[1]), int(ty[2])
            if bits >= 64:
                rng = (I64_MIN, I64_MAX) if signed else (0, U64_MASK)
            elif signed:
                rng = (-(1 << (bits - 1)), (1 << (bits - 1)) - 1)
            else:
                rng = (0, (1 << bits) - 1)
        if rng is not None:
            lo, hi = rng
            if self.bv:
                if lo >= 0:
                    out.append(f"(bvule {smt} {_lit(hi, True)})")
                    if lo:
                        out.append(f"(bvuge {smt} {_lit(lo, True)})")
                else:
                    out.append(f"(and (bvsle {smt} {_lit(hi, True)}) "
                               f"(bvsge {smt} {_lit(lo, True)}))")
            else:
                out.append(f"(and (>= {smt} {lo}) (<= {smt} {hi}))")
        return out

    def _summary_call(self, expr, st, path, resolved, want_len):
        # Compositional opaque summary (v0.4 #5): prove the callee's
        # req at the call site, bind a fresh result constrained by its
        # return type, assert its modelled ens (old(param) := the
        # pre-call argument SMT), and havoc only mutable collection
        # arguments. All fallible translation happens before any
        # state mutation, so _Unsupported leaves st untouched.
        qname, sig = resolved
        decl = sig.decl
        ret_cls = _classify_ty(sig.ret)
        if ret_cls is None:
            raise _Unsupported("summary ret type")
        if want_len != (ret_cls == ("len",)):
            raise _Unsupported("summary ret kind")
        sig_params = sig.params
        args = list(expr.items or [])
        if len(args) != len(sig_params):
            raise _Unsupported("summary arity")
        param_cls = []
        for (_pn, pty, _o, _sec) in sig_params:
            pc = _classify_ty(pty)
            if pc is None:
                raise _Unsupported("summary param type")
            param_cls.append(pc)
        if self.bv and (ret_cls == ("len",)
                        or any(c == ("len",) for c in param_cls)):
            raise _Unsupported("summary len in bv mode")
        # translate arguments in the caller state (pre-call values)
        bindings = []  # [(cls, value, arg_expr)]
        for ((_pn, _pty, _o, _sec), pc, argexpr) in zip(sig_params, param_cls, args):
            if pc[0] == "len":
                bindings.append((pc, self.tx_len(argexpr, st, path), argexpr))
            elif pc[0] == "bool":
                v = self.tx(argexpr, st, path)
                if not v[1]:
                    raise _Unsupported("summary arg not bool")
                bindings.append((pc, v, argexpr))
            else:
                v = self.tx(argexpr, st, path)
                if v[1]:
                    raise _Unsupported("summary arg not int")
                bindings.append((pc, v, argexpr))
        if decl is not None and len(decl.params) == len(args):
            pnames = [pp.name for pp in decl.params]
        else:
            pnames = [pp[0] for pp in sig_params]
        # substitution environment: callee params := argument SMTs
        cst = _State()
        for pname, (pc, val, _ae) in zip(pnames, bindings):
            if pc[0] == "len":
                cst.group_of[pname] = self.new_group(cst, val)
            else:
                cst.scalar[pname] = val
        # One fresh post-call length symbol per collection param.
        # ens translation must see post-call xs.len() as THIS (the
        # callee may have mutated xs) while old(xs) still binds to
        # the pre-call argument SMT above; at apply time the same
        # symbol becomes the caller's havoced group length for var
        # arguments, so ens facts about post-call xs.len() connect.
        # (Binding ens xs.len() to the pre-call length instead would
        # turn a true ens like xs.len() == old(xs).len() + 1 into a
        # false assumption and prove anything.)
        new_asserts = []
        havoc_lens = {}
        for pname, (pc, _val, _ae) in zip(pnames, bindings):
            if pc[0] == "len":
                h = self.fresh("havoclen")
                havoc_lens[pname] = h
                new_asserts.append(f"(>= {h} 0)")
        # callee req clauses -> call-site obligations (translated now,
        # recorded at apply time; unmodelled req -> type-only summary)
        req_goals = []
        req_ok = True
        if decl is not None and decl.reqs:
            saved = self._obl_on
            self._obl_on = False
            try:
                for r in decl.reqs:
                    v, isb, _sg = self.tx(r, cst, [])
                    if not isb:
                        raise _Unsupported("req non-bool")
                    req_goals.append((r, v))
            except _Unsupported:
                req_ok = False
                req_goals = []
            finally:
                self._obl_on = saved
        # fresh result + return-type invariants
        res_tuple = None
        res_len = None
        if ret_cls == ("len",):
            res_len = self.fresh("reslen")
            new_asserts.append(f"(>= {res_len} 0)")
            if sig.ret[0] == "refined" and sig.ret[1][0] == "str" \
                    and len(sig.ret) > 3 and sig.ret[3]:
                new_asserts.append(f"(>= {res_len} {int(sig.ret[3])})")
        elif ret_cls == ("bool",):
            res_tuple = (self.fresh("res", "Bool"), True, False)
        else:
            res_smt = self.fresh("res")
            res_tuple = (res_smt, False, ret_cls[1])
            new_asserts.extend(self._range_asserts(sig.ret, res_smt))
        # modelled ens clauses -> path-local assumptions (each clause
        # skipped cleanly when it uses unmodelled constructs: fewer
        # assumes is always sound)
        if decl is not None and req_ok and decl.enss:
            est = cst.copy()
            for pname, h in havoc_lens.items():
                gid = est.group_of.get(pname)
                if gid is not None:
                    est.group_len[gid] = h
            if res_tuple is not None:
                est.scalar["res"] = res_tuple
            if res_len is not None:
                est.group_of["res"] = self.new_group(est, res_len)
            swapped = dict(self.old_map)
            for pname, (pc, val, _ae) in zip(pnames, bindings):
                key = f"var:{pname!r}"
                if pc[0] == "len":
                    swapped[key] = ("len", val)
                elif pc[0] == "int":
                    swapped[key] = ("scalar", val[0])
            # bool params intentionally absent: old(bool) is
            # unsupported, mirroring run_symexec's entry handling
            saved_map = self.old_map
            saved = self._obl_on
            self.old_map = swapped
            self._obl_on = False
            try:
                for e in decl.enss:
                    try:
                        v, isb, _sg = self.tx(e, est, [])
                        if isb:
                            new_asserts.append(v)
                    except _Unsupported:
                        pass
            finally:
                self._obl_on = saved
                self.old_map = saved_map
        # ---- apply effects (nothing fallible past here) ----
        if req_ok:
            for r, goal in req_goals:
                self._obligation(
                    "req", expr, goal, path,
                    f"call to {qname} may violate its req: {_expr_text(r)}",
                    {"ins": f"add a req ruling out the counterexample, "
                            f"or fix the argument (see {qname})"},
                    asserts=list(st.asserts))
        st.asserts.extend(new_asserts)
        # havoc only mutable/aliased (collection) var arguments,
        # reusing the ens-side post-call symbols; immutable scalar
        # arguments keep their caller facts
        for pname, (pc, _val, argexpr) in zip(pnames, bindings):
            if pc[0] == "len" and argexpr.kind == "var":
                gid = st.group_of.get(argexpr.value)
                if gid is not None:
                    st.group_len[gid] = havoc_lens[pname]
                    st.group_ver[gid] = st.group_ver.get(gid, 0) + 1
        return res_len if want_len else res_tuple

    def _tx_call(self, expr, st, path):
        callee = expr.a
        if callee is not None and callee.kind == "field":
            method = callee.value
            if method == "len":
                return self.tx_len(callee.a, st, path), False, False
            if method == "pop" and callee.a.kind == "var":
                name = callee.a.value
                gid = st.group_of.get(name)
                if gid is None:
                    raise _Unsupported("pop of untracked")
                for arg in expr.items:
                    self.tx(arg, st, path)
                ln = st.group_len[gid]
                if self.bv:
                    raise _Unsupported("pop in bv mode")
                st.group_len[gid] = f"(ite (> {ln} 0) (- {ln} 1) 0)"
                st.group_ver[gid] = st.group_ver.get(gid, 0) + 1
                return self.fresh("pop"), False, False
            if method == "push" and callee.a.kind == "var":
                self._do_push(callee.a.value, expr.items, st, path)
                raise _Unsupported("push as value")
            # other dotted shapes fall through to module summaries
        if self.prog is not None:
            resolved = self._resolve_callee(expr)
            if resolved is not None:
                return self._summary_call(expr, st, path, resolved,
                                          want_len=False)
        if self.total_mode and callee is not None and callee.kind == "var":
            for a in expr.items or []:
                self.tx(a, st, path)
            return self.fresh("call"), False, False
        raise _Unsupported("call")

    def _do_push(self, name, args, st, path):
        gid = st.group_of.get(name)
        if gid is None:
            raise _Unsupported("push of untracked")
        for arg in args:
            self.tx(arg, st, path)
        if self.bv:
            raise _Unsupported("push in bv mode")
        st.group_len[gid] = f"(+ {st.group_len[gid]} 1)"
        st.group_ver[gid] = st.group_ver.get(gid, 0) + 1

    # ------------------------------------------------------------ statements
    def _assign_value(self, name, expr, st, path):
        """Bind `name` to the value of expr (let / assign semantics)."""
        if expr.kind == "call" and expr.a is not None and expr.a.kind == "field" \
                and expr.a.value == "pop" and expr.a.a.kind == "var":
            st.group_of.pop(name, None)
            st.scalar[name] = self._tx_call(expr, st, path)
            return
        if expr.kind == "var" and expr.value in st.group_of:
            st.group_of[name] = st.group_of[expr.value]
            st.scalar.pop(name, None)
            return
        if expr.kind == "old":
            inner = expr.items[0] if expr.items else None
            hit = self.old_map.get(old_key(inner)) if inner is not None else None
            if hit and hit[0] == "scalar":
                st.scalar[name] = (hit[1], False, False)
                st.group_of.pop(name, None)
                return
        if expr.kind in ("list",) or (expr.kind == "call" and expr.a is not None
                                      and expr.a.kind == "field"
                                      and expr.a.value == "slice"):
            ln = self.tx_len(expr, st, path)
            st.group_of[name] = self.new_group(st, ln)
            st.scalar.pop(name, None)
            return
        if expr.kind == "call" and self.prog is not None:
            resolved = self._resolve_callee(expr)
            if resolved is not None and _classify_ty(resolved[1].ret) == ("len",):
                ln = self._summary_call(expr, st, path, resolved, want_len=True)
                st.group_of[name] = self.new_group(st, ln)
                st.scalar.pop(name, None)
                return
        if expr.kind == "paren":
            return self._assign_value(name, expr.a, st, path)
        # scalar path
        st.group_of.pop(name, None)
        st.scalar[name] = self.tx(expr, st, path)

    def exec_stmts(self, stmts, st, path):
        """Execute a block. Returns True when the block definitely
        returns (res/res_len set on st via self only at top level —
        callers use the returned flow marker instead)."""
        for stmt in stmts:
            r = self.exec_stmt(stmt, st, path)
            if r == "ret":
                return "ret"
        return "fall"

    def exec_stmt(self, stmt, st, path):
        k = stmt.kind
        if k == "ret":
            if stmt.expr is None:
                st._ret = (None, None)
                return "ret"
            try:
                v = self.tx(stmt.expr, st, path)
                st._ret = (v, None)
            except _Unsupported:
                try:
                    ln = self.tx_len(stmt.expr, st, path)
                    st._ret = (None, ln)
                except _Unsupported:
                    self.unsupported += 1
                    st._ret = ("unknown", None)
            return "ret"
        if k == "let":
            try:
                self._assign_value(stmt.name, stmt.expr, st, path)
            except _Unsupported:
                self.unsupported += 1
                st.scalar.pop(stmt.name, None)
                st.group_of.pop(stmt.name, None)
            return "fall"
        if k == "assign":
            tgt = stmt.target
            if tgt is not None and tgt.kind == "var":
                try:
                    self._assign_value(tgt.value, stmt.expr, st, path)
                except _Unsupported:
                    self.unsupported += 1
            elif tgt is not None and tgt.kind == "index" and tgt.a is not None \
                    and tgt.a.kind == "var":
                gid = st.group_of.get(tgt.a.value)
                if gid is not None:
                    st.group_ver[gid] = st.group_ver.get(gid, 0) + 1
                try:
                    self.tx(stmt.expr, st, path)
                    self.tx(tgt.b, st, path)
                except _Unsupported:
                    self.unsupported += 1
            else:
                try:
                    self.tx(stmt.expr, st, path)
                except _Unsupported:
                    self.unsupported += 1
            return "fall"
        if k == "expr":
            e = stmt.expr
            if e is not None and e.kind == "call" and e.a is not None \
                    and e.a.kind == "field" and e.a.value == "push" \
                    and e.a.a.kind == "var":
                try:
                    self._do_push(e.a.a.value, e.items, st, path)
                except _Unsupported:
                    self.unsupported += 1
                return "fall"
            if e is not None and e.kind == "call" and self.prog is not None:
                resolved = self._resolve_callee(e)
                if resolved is not None:
                    try:
                        self._summary_call(
                            e, st, path, resolved,
                            want_len=_classify_ty(resolved[1].ret) == ("len",))
                    except _Unsupported:
                        self.unsupported += 1
                    return "fall"
            try:
                self.tx(e, st, path)
            except _Unsupported:
                self.unsupported += 1
            return "fall"
        if k == "assert":
            try:
                cond, isb, _sg = self.tx(stmt.expr, st, path)
                if not isb:
                    raise _Unsupported("assert non-bool")
                from .fmt import format_expr
                try:
                    txt = format_expr(stmt.expr, 0)
                except Exception:
                    txt = "assert"
                self._obligation("assert", stmt.expr, cond, path,
                                 f"assert may fail: {txt}",
                                 {"ins": "prove this assert with a req, or fix the condition"},
                                 asserts=list(st.asserts))
            except _Unsupported:
                self.unsupported += 1
            return "fall"
        if k == "if":
            return self._exec_if(stmt, st, path)
        # for/while/match/with: outside the modelled subset
        self.unsupported += 1
        st._poisoned = True
        return "fall"

    def _exec_if(self, stmt, st, path):
        try:
            cond, isb, _sg = self.tx(stmt.cond, st, path)
            if not isb:
                raise _Unsupported("if non-bool")
        except _Unsupported:
            self.unsupported += 1
            return "fall"
        base_asserts = list(st.asserts)
        then_st = st.copy()
        else_st = st.copy()
        then_st._ret = None
        else_st._ret = None
        then_st._poisoned = False
        else_st._poisoned = False
        then_st.pending = []
        else_st.pending = []
        t_flow = self.exec_stmts(stmt.then, then_st, path + [cond])
        e_flow = self.exec_stmts(stmt.els, else_st, path + [f"(not {cond})"]) \
            if stmt.els else "fall"
        then_ret = getattr(then_st, "_ret", None)
        else_ret = getattr(else_st, "_ret", None)
        if t_flow == "ret" and e_flow == "ret" and then_ret and else_ret:
            st._ret = self._merge_ret_vals(cond, then_ret, else_ret)
            # ens context needs both branches' (guarded) assumptions
            _bset = set(base_asserts)
            for _a in then_st.asserts:
                if _a not in _bset:
                    st.asserts.append(f"(=> {cond} {_a})")
            for _a in else_st.asserts:
                if _a not in _bset:
                    st.asserts.append(f"(=> (not {cond}) {_a})")
            return "ret"
        if t_flow == "ret" and then_ret:
            _bset = set(base_asserts)
            _ga = [a if a in _bset else f"(=> {cond} {a})"
                   for a in then_st.asserts]
            st.pending.append((cond,) + tuple(then_ret) + (_ga,))
            self._wrap_pending(else_st, f"(not {cond})")
            # statements after the if only run on the else path:
            # thread that condition into their obligation paths.
            path.append(f"(not {cond})")
            self._adopt(st, else_st, guard=f"(not {cond})", base=base_asserts)
            return "fall"
        if e_flow == "ret" and else_ret:
            _bset = set(base_asserts)
            _ga = [a if a in _bset else f"(=> (not {cond}) {a})"
                   for a in else_st.asserts]
            st.pending.append((f"(not {cond})",) + tuple(else_ret) + (_ga,))
            self._wrap_pending(then_st, cond)
            path.append(cond)
            self._adopt(st, then_st, guard=cond, base=base_asserts)
            return "fall"
        # both fall through: merge states with ite on differing values
        self._adopt(st, self._merge_states(cond, then_st, else_st,
                                            base=base_asserts))
        return "fall"

    def _merge_ret_vals(self, cond, t, e):
        tv, tl = t
        ev, el = e
        if tv == "unknown" or ev == "unknown":
            return ("unknown", None)
        if tv is not None and ev is not None:
            if tv[1] or ev[1]:
                return (f"(ite {cond} {tv[0]} {ev[0]})", True, tv[2])
            return (f"(ite {cond} {tv[0]} {ev[0]})", False, tv[2] or ev[2])
        if tl is not None and el is not None:
            if self.bv:
                return ("unknown", None)
            return (None, f"(ite {cond} {tl} {el})")
        return ("unknown", None)

    def _wrap_pending(self, st, wrapper):
        st.pending = [((f"(and {wrapper} {c})" if c else wrapper), rv, rl, ra)
                      for (c, rv, rl, ra) in st.pending]

    def _adopt(self, dst, src, guard=None, base=None):
        dst.scalar = src.scalar
        dst.group_of = src.group_of
        dst.group_len = src.group_len
        dst.group_ver = src.group_ver
        dst.elem_memo = src.elem_memo
        dst.pending = list(dst.pending) + list(src.pending)
        if guard is None:
            dst.asserts = list(src.asserts)
        else:
            # Post-if code runs only under `guard`: wrap branch-local
            # assumptions so they stay sound in later contexts.
            base_set = set(base or [])
            dst.asserts = [a if a in base_set else f"(=> {guard} {a})"
                           for a in src.asserts]
        if getattr(src, "_poisoned", False):
            dst._poisoned = True

    def _merge_states(self, cond, t, e, base=None):
        merged = t.copy()
        # asserts: pre-branch facts stay bare; facts derived on both
        # sides stay bare; branch-local facts get their guard.
        base_set = set(base or [])
        merged_asserts = []
        for a in t.asserts:
            if a in base_set or a in e.asserts:
                merged_asserts.append(a)
            else:
                merged_asserts.append(f"(=> {cond} {a})")
        for a in e.asserts:
            if a in base_set or a in t.asserts:
                continue
            merged_asserts.append(f"(=> (not {cond}) {a})")
        merged.asserts = merged_asserts
        # scalars: ite-merge differences
        for name in set(t.scalar) | set(e.scalar):
            tv = t.scalar.get(name)
            ev = e.scalar.get(name)
            if tv == ev:
                if tv is not None:
                    merged.scalar[name] = tv
                continue
            if tv is not None and ev is not None and not tv[1] and not ev[1]:
                merged.scalar[name] = (f"(ite {cond} {tv[0]} {ev[0]})", False, tv[2] or ev[2])
                merged.group_of.pop(name, None)
            elif tv is not None and ev is not None and tv[1] and ev[1]:
                merged.scalar[name] = (f"(ite {cond} {tv[0]} {ev[0]})", True, False)
                merged.group_of.pop(name, None)
            else:
                merged.scalar.pop(name, None)
                merged.group_of.pop(name, None)
        # groups: keep only identical memberships/lengths; else drop the
        # variable from tracking (over-approximation stays sound: later
        # uses become unsupported rather than wrong).
        for name in set(t.group_of) | set(e.group_of):
            tg = t.group_of.get(name)
            eg = e.group_of.get(name)
            keep = False
            if tg is not None and eg is not None and tg == eg \
                    and t.group_len.get(tg) == e.group_len.get(eg):
                merged.group_of[name] = tg
                merged.group_len[tg] = t.group_len[tg]
                merged.group_ver[tg] = t.group_ver.get(tg, 0)
                keep = True
            if not keep:
                merged.group_of.pop(name, None)
        merged.pending = ([(f"(and {cond} {c})" if c else cond, rv, rl, ra)
                           for (c, rv, rl, ra) in t.pending] +
                          [(f"(and (not {cond}) {c})" if c else f"(not {cond})", rv, rl, ra)
                           for (c, rv, rl, ra) in e.pending])
        if getattr(t, "_poisoned", False) or getattr(e, "_poisoned", False):
            merged._poisoned = True
        return merged


def _expr_text(expr):
    try:
        from .fmt import format_expr
        return format_expr(expr, 0)
    except Exception:
        return expr.kind


def run_symexec(decl, bv, total_mode=False, prog=None, caller_qname=None):
    """Build obligations for one fn. Returns the populated _SymExec."""
    sx = _SymExec(decl, bv, total_mode=total_mode, prog=prog,
                  caller_qname=caller_qname)
    st = _State()
    st._ret = None
    st._poisoned = False
    # params
    for p in decl.params:
        sx.declare_param(p)
        meta = sx.param_meta[p.name]
        if meta["kind"] == "int":
            st.scalar[p.name] = (p.name, False, meta["signed"])
        elif meta["kind"] == "bool":
            st.scalar[p.name] = (p.name, True, False)
        elif meta["kind"] == "len":
            if bv:
                meta["kind"] = "other"
            else:
                ln = f"len__{p.name}"
                sx.declares.append(f"(declare-const {ln} Int)")
                sx.entry_asserts.append(f"(>= {ln} 0)")
                gid = sx.new_group(st, ln)
                st.group_of[p.name] = gid
    sx._obl_on = False
    # old() snapshots (entry assertions tie them to params)
    from .contracts import old_key as _ok
    for key, inner in extract_old_args(decl.enss).items():
        try:
            if inner.kind == "var" and inner.value in st.group_of:
                if bv:
                    sx.unsupported += 1
                    continue
                ov = f"len__old_{inner.value}"
                sx.declares.append(f"(declare-const {ov} Int)")
                sx.entry_asserts.append(
                    f"(= {ov} {st.group_len[st.group_of[inner.value]]})")
                sx.old_map[key] = ("len", ov)
            elif inner.kind == "var" and inner.value in st.scalar:
                ov = f"old__{inner.value}"
                sort = "(_ BitVec 64)" if bv else "Int"
                sx.declares.append(f"(declare-const {ov} {sort})")
                sx.entry_asserts.append(f"(= {ov} {st.scalar[inner.value][0]})")
                sx.old_map[key] = ("scalar", ov)
            else:
                v, isb, _sg = sx.tx(inner, st, [])
                if isb:
                    raise _Unsupported("old(bool expr)")
                ov = sx.fresh("old")
                sx.entry_asserts.append(f"(= {ov} {v})")
                sx.old_map[key] = ("scalar", ov)
        except _Unsupported:
            sx.unsupported += 1
    # reqs
    for r in decl.reqs:
        try:
            v, isb, _sg = sx.tx(r, st, [])
            if not isb:
                raise _Unsupported("req non-bool")
            sx.req_asserts.append(v)
        except _Unsupported:
            sx.unsupported += 1
            sx.req_failed = True
    sx._obl_on = True
    # body
    flow = sx.exec_stmts(decl.body, st, [])
    ret = getattr(st, "_ret", None) if flow == "ret" else None
    if getattr(st, "_poisoned", False):
        sx.body_failed = True
    # fold pending one-sided returns + final return
    candidates = list(st.pending)
    final_ret = ret
    final_path = []
    if final_ret is not None:
        candidates.append((None, final_ret[0], final_ret[1], []))
    elif flow != "ret":
        candidates.append((None, "unknown", None, []))
    if final_ret is not None and not st.pending:
        _set_res(sx, final_ret)
    elif candidates:
        # innermost-first fold: build ite chain
        cur = None
        for cond, rv, rl, _ra in reversed(candidates):
            if rv == "unknown":
                cur = ("unknown", None)
                continue
            if cur is None:
                cur = (rv, rl)
                continue
            if cond is None:
                cur = (rv, rl)
                continue
            merged_rv = None
            merged_rl = None
            if rv is not None and cur[0] is not None and rv != "unknown" and cur[0] != "unknown":
                if rv[1] or cur[0][1]:
                    merged_rv = (f"(ite {cond} {rv[0]} {cur[0][0]})", True, rv[2])
                else:
                    merged_rv = (f"(ite {cond} {rv[0]} {cur[0][0]})", False, rv[2] or cur[0][2])
            elif rl is not None and cur[1] is not None and not sx.bv:
                merged_rl = f"(ite {cond} {rl} {cur[1]})"
            else:
                merged_rv = "unknown"
            cur = (merged_rv, merged_rl)
        if cur is not None:
            _set_res(sx, cur)
    # ens obligations (need body results; skip when req modelling failed —
    # a counterexample against a weakened context would be noise)
    if decl.enss and not sx.req_failed:
        est = st.copy()
        # branch-returned paths contribute their guarded assumptions
        # (pending snapshots) alongside the final state's asserts
        for (_c, _rv, _rl, ra) in candidates:
            for a in ra:
                if a not in est.asserts:
                    est.asserts.append(a)
        if sx.res_known and sx.res is not None:
            est.scalar["res"] = sx.res
        if sx.res_known and sx.res_len is not None and not bv:
            gid = sx.new_group(est, sx.res_len)
            est.group_of["res"] = gid
        sx._obl_on = False
        for e in decl.enss:
            try:
                goal, isb, _sg = sx.tx(e, est, [])
                if not isb:
                    raise _Unsupported("ens non-bool")
                sx._obligation(
                    "ens", e, goal, [],
                    f"ens unproven: {_expr_text(e)}",
                    {"ins": "add a req ruling out the counterexample, or fix the returned value"},
                    asserts=list(est.asserts))
            except _Unsupported:
                sx.unsupported += 1
    sx.final_state = st
    return sx


def _set_res(sx, ret):
    rv, rl = ret
    if rv == "unknown":
        sx.res_known = False
        sx.unsupported += 1
        return
    sx.res_known = True
    if rv is not None:
        sx.res = rv
    if rl is not None:
        sx.res_len = rl


def _counterexample(model, sx, bv):
    out = {}
    if not model:
        return out
    for name, meta in sx.param_meta.items():
        if meta["kind"] == "int" and name in model:
            v = model[name]
            if bv and meta["signed"] and v >= (1 << 63):
                v -= 1 << 64
            out[name] = v
        elif meta["kind"] == "len" and not bv:
            ln = f"len__{name}"
            if ln in model:
                out[f"{name}_len"] = model[ln]
        elif meta["kind"] == "bool" and name in model:
            out[name] = bool(model[name])
    return out


def _query_text(sx, context_asserts, goal_neg):
    lines = [f"(set-option :timeout {TIMEOUT_MS})",
             f"(set-logic {'QF_BV' if sx.bv else 'QF_LIA'})"]
    lines.extend(sx.declares)
    for a in context_asserts:
        lines.append(f"(assert {a})")
    lines.append(f"(assert {goal_neg})")
    lines.append("(check-sat)")
    return "\n".join(lines) + "\n"


def _script_text(sx):
    lines = [f"(set-logic {'QF_BV' if sx.bv else 'QF_LIA'})"]
    lines.extend(sx.declares)
    for a in sx.entry_asserts + sx.req_asserts:
        lines.append(f"(assert {a})")
    for ob in sx.obligations:
        lines.append("(push)")
        for a in ob["path"]:
            lines.append(f"(assert {a})")
        for a in ob.get("asserts", []):
            lines.append(f"(assert {a})")
        lines.append(f"(assert (not {ob['goal']}))")
        lines.append("(check-sat)")
        lines.append("(pop)")
    return "\n".join(lines) + "\n"


def _solve_obligations(sx, bv):
    results = []
    base = list(sx.entry_asserts) + list(sx.req_asserts)
    for ob in sx.obligations:
        context = base + list(ob["path"]) + list(ob.get("asserts", []))
        text = _query_text(sx, context, f"(not {ob['goal']})")
        status, model = solve_query(text)
        entry = {"kind": ob["kind"], "line": ob["line"], "msg": ob["msg"],
                 "status": status, "fix": ob.get("fix")}
        if status == "refuted":
            entry["counterexample"] = _counterexample(model, sx, bv)
        results.append(entry)
    return results


def _aggregate(results, unsupported):
    kinds = {r["status"] for r in results}
    if "refuted" in kinds:
        return "refuted"
    if "solver-missing" in kinds:
        return "solver-missing"
    if "unknown" in kinds:
        return "unknown"
    if unsupported:
        return "unsupported"
    if results:
        return "proved"
    return "skipped"


def emit_for_fn(prog, qname):
    sig = prog.fns.get(qname)
    decl = sig.decl if sig else None
    if decl is None:
        return {"symbol": qname, "error": "not found", "smt": ""}
    attrs = {a.name: a for a in decl.attrs}
    bv = "bv" in (attrs.get("verify").args if attrs.get("verify") else [])
    sx = run_symexec(decl, bv, prog=prog, caller_qname=qname)
    return {"symbol": qname, "smt": _script_text(sx),
            "unsupported": sx.unsupported,
            "obligations": sx.obligations,
            "has_goal": any(o["kind"] == "ens" for o in sx.obligations),
            "decl": decl, "sx": sx, "bv": bv}



# --------------------------------------------------------------- @total
def _total_dec(attr):
    """Measure name from @total(dec n), @total(dec=n) or @total(n)."""
    args = list(getattr(attr, "args", []) or [])
    if "dec" in args:
        i = args.index("dec") + 1
        while i < len(args) and args[i] == "=":
            i += 1
        return args[i] if i < len(args) else None
    if len(args) == 1:
        return args[0]
    return None


def _walk_nodes(obj):
    if isinstance(obj, (list, tuple)):
        for x in obj:
            yield from _walk_nodes(x)
    elif isinstance(obj, dict):
        for x in obj.values():
            yield from _walk_nodes(x)
    elif hasattr(obj, "__dict__"):
        yield obj
        for x in vars(obj).values():
            yield from _walk_nodes(x)


def _call_name(expr):
    callee = getattr(expr, "a", None)
    if callee is not None and getattr(callee, "kind", "") == "var":
        return callee.value
    return None


def _self_calls(obj, name):
    return [n for n in _walk_nodes(obj)
            if getattr(n, "kind", "") == "call" and _call_name(n) == name]


def _assigned_names(obj):
    names = set()
    for n in _walk_nodes(obj):
        if getattr(n, "kind", "") == "let":
            names.add(n.name)
        elif getattr(n, "kind", "") == "assign" and getattr(n, "target", None) is not None \
                and n.target.kind == "var":
            names.add(n.target.value)
        elif getattr(n, "kind", "") == "for":
            names.add(n.var)
    return names


def _in_mutual_cycle(prog, decl):
    graph = {}
    for sig in prog.fns.values():
        d = sig.decl
        if d is None:
            continue
        graph[d.name] = {_call_name(n) for n in _walk_nodes(d.body)
                         if getattr(n, "kind", "") == "call" and _call_name(n)}
    start = decl.name
    # direct self-edges are fine; mutual = a path start -> ... -> start
    # through at least one other function.
    seen = set()
    stack = [c for c in graph.get(start, ()) if c != start]
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        for nxt in graph.get(cur, ()):
            if nxt == start:
                return True
            if nxt != cur:
                stack.append(nxt)
    return False


def _ascending_bound(cond, dec_name, after_expr):
    """`i < n` / `n > i` with body `i = i + k` (k>0): bound expr or None."""
    if cond is None or getattr(cond, "kind", "") != "binop":
        return None
    bound = None
    if cond.value in ("<", "<=") and getattr(cond.a, "kind", "") == "var" \
            and cond.a.value == dec_name:
        bound = cond.b
    elif cond.value in (">", ">=") and getattr(cond.b, "kind", "") == "var" \
            and cond.b.value == dec_name:
        bound = cond.a
    if bound is None or after_expr is None or after_expr.kind != "binop" \
            or after_expr.value != "+":
        return None
    for side, other in ((after_expr.a, after_expr.b), (after_expr.b, after_expr.a)):
        if side.kind == "var" and side.value == dec_name \
                and other.kind == "int" and int(other.value) > 0:
            return bound
    return None


def check_total_termination(prog, decl, dec_name):
    """Prove @total termination: every direct self-call strictly
    decreases `dec_name` (>= 0 preserved), and every while loop either
    decreases it or increases a counter toward a fixed bound.
    Mutual recursion and calls/loops the walker cannot model are
    counted unsupported (never silently proved)."""
    out = {"obligations": [], "unsupported": 0, "issues": [], "queries": [],
           "status": "skipped"}
    sx = _SymExec(decl, False)
    st = _State()
    st._ret = None
    st._poisoned = False
    for p in decl.params:
        sx.declare_param(p)
        meta = sx.param_meta[p.name]
        if meta["kind"] == "int":
            st.scalar[p.name] = (p.name, False, meta["signed"])
        elif meta["kind"] == "bool":
            st.scalar[p.name] = (p.name, True, False)
        elif meta["kind"] == "len":
            ln = f"len__{p.name}"
            sx.declares.append(f"(declare-const {ln} Int)")
            sx.entry_asserts.append(f"(>= {ln} 0)")
            gid = sx.new_group(st, ln)
            st.group_of[p.name] = gid
    dec_meta = sx.param_meta.get(dec_name)
    dec_index = next((i for i, p in enumerate(decl.params) if p.name == dec_name), None)
    if dec_meta is None or dec_meta["kind"] not in ("int", "len"):
        # a local counter (mut i = 0; while i < n: i = i + 1) is a valid
        # loop measure; recursion measures must be parameters (the
        # after-value comes from the call argument).
        is_local = dec_index is None and any(
            getattr(n, "kind", "") == "let" and getattr(n, "name", "") == dec_name
            for n in _walk_nodes(decl.body))
        if is_local:
            dec_meta = {"kind": "local", "signed": False}
        else:
            out["issues"].append(
                f"E220: @total dec '{dec_name}' must name an int/list parameter "
                f"or a local counter variable")
            out["status"] = "failed"
            return out
    for r in decl.reqs:
        try:
            v, isb, _sg = sx.tx(r, st, [])
            if not isb:
                raise _Unsupported("req non-bool")
            sx.req_asserts.append(v)
        except _Unsupported:
            out["unsupported"] += 1
    if _in_mutual_cycle(prog, decl):
        out["unsupported"] += 1
        out["issues"].append(
            "E221: @total does not support mutual recursion (direct self-calls only)")

    def measure(state):
        if dec_meta["kind"] == "len":
            gid = state.group_of.get(dec_name)
            if gid is None:
                raise _Unsupported(f"no len for {dec_name}")
            return state.group_len[gid]
        hit = state.scalar.get(dec_name)
        if hit is None:
            raise _Unsupported(f"untracked measure {dec_name}")
        return hit[0]

    def solve_goal(goal, line, msg, path):
        text = _query_text(sx, sx.entry_asserts + sx.req_asserts + list(path),
                           f"(not {goal})")
        out["queries"].append(text)
        status, model = solve_query(text)
        entry = {"kind": "termination", "line": line, "msg": msg, "status": status}
        if status == "refuted":
            entry["counterexample"] = _counterexample(model, sx, False)
        out["obligations"].append(entry)

    def check_call(call, state, path):
        if dec_index is None:
            # local measure: the recursive after-value cannot be read
            # from the call arguments without a parameter measure.
            out["unsupported"] += 1
            return
        if dec_index >= len(call.items or []):
            out["unsupported"] += 1
            return
        arg = call.items[dec_index]
        try:
            before = measure(state)
            if dec_meta["kind"] == "len":
                after = sx.tx_len(arg, state, path)
            else:
                after = sx.tx(arg, state, path)[0]
        except _Unsupported:
            out["unsupported"] += 1
            return
        goal = f"(and (>= {before} 0) (>= {after} 0) (< {after} {before}))"
        solve_goal(goal, call.span.line if call.span else 0,
                   f"@total: recursive call must strictly decrease dec {dec_name} "
                   f"and keep it >= 0", path)

    def poison(state, names):
        for nm in names:
            state.scalar.pop(nm, None)
            state.group_of.pop(nm, None)

    def _block_returns(stmts):
        for s in stmts or []:
            if s.kind == "ret":
                return True
            if s.kind == "if" and s.els and _block_returns(s.then) and _block_returns(s.els):
                return True
        return False

    def _adopt_into(state, src):
        state.scalar = dict(src.scalar)
        state.group_of = dict(src.group_of)
        state.group_len = dict(src.group_len)
        state.group_ver = dict(src.group_ver)

    def walk(stmts, state, path):
        for stmt in stmts or []:
            k = stmt.kind
            if k == "let":
                try:
                    sx._assign_value(stmt.name, stmt.expr, state, path)
                except _Unsupported:
                    out["unsupported"] += 1
                    poison(state, {stmt.name})
            elif k == "assign" and stmt.target is not None and stmt.target.kind == "var":
                try:
                    sx._assign_value(stmt.target.value, stmt.expr, state, path)
                except _Unsupported:
                    out["unsupported"] += 1
                    poison(state, {stmt.target.value})
            elif k in ("ret", "expr", "assert"):
                for c in _self_calls(stmt.expr, decl.name):
                    check_call(c, state, path)
            elif k == "if":
                try:
                    cond, isb, _sg = sx.tx(stmt.cond, state, path)
                    if not isb:
                        raise _Unsupported("if non-bool")
                except _Unsupported:
                    out["unsupported"] += 1
                    continue
                then_st, else_st = state.copy(), state.copy()
                walk(stmt.then, then_st, path + [cond])
                walk(stmt.els, else_st, path + [f"(not {cond})"])
                then_ret = _block_returns(stmt.then)
                else_ret = _block_returns(stmt.els) if stmt.els else False
                if then_ret and else_ret:
                    return
                if then_ret:
                    _adopt_into(state, else_st)
                    path = path + [f"(not {cond})"]
                    continue
                if else_ret:
                    _adopt_into(state, then_st)
                    path = path + [cond]
                    continue
                for nm in list(state.scalar):
                    if then_st.scalar.get(nm) != else_st.scalar.get(nm):
                        state.scalar.pop(nm, None)
                for nm in list(state.group_of):
                    if then_st.group_of.get(nm) != else_st.group_of.get(nm):
                        state.group_of.pop(nm, None)
            elif k == "while":
                _check_loop(stmt, state, path)
            elif k in ("for", "match", "with"):
                if _self_calls(stmt, decl.name):
                    out["unsupported"] += 1
                poison(state, _assigned_names(stmt))
            else:
                if _self_calls(stmt, decl.name):
                    out["unsupported"] += 1

    def _check_loop(stmt, state, path):
        if _self_calls(stmt.then, decl.name):
            out["unsupported"] += 1
            poison(state, _assigned_names(stmt.then))
            return
        try:
            cond, isb, _sg = sx.tx(stmt.cond, state, path)
            if not isb:
                raise _Unsupported("while non-bool")
            before = measure(state)
        except _Unsupported:
            out["unsupported"] += 1
            poison(state, _assigned_names(stmt.then))
            return
        lst = state.copy()
        after_expr = None
        assigned_dec = False
        ok = True
        for s in stmt.then or []:
            if s.kind == "assign" and s.target is not None and s.target.kind == "var":
                try:
                    sx._assign_value(s.target.value, s.expr, lst, path + [cond])
                except _Unsupported:
                    out["unsupported"] += 1
                    ok = False
                    break
                if s.target.value == dec_name:
                    assigned_dec = True
                    after_expr = s.expr
            elif s.kind == "let":
                try:
                    sx._assign_value(s.name, s.expr, lst, path + [cond])
                except _Unsupported:
                    out["unsupported"] += 1
                    ok = False
                    break
            elif dec_name in _assigned_names(s):
                out["unsupported"] += 1
                ok = False
                break
        if ok:
            try:
                after = measure(lst)
            except _Unsupported:
                out["unsupported"] += 1
                ok = False
        if ok:
            bound_expr = _ascending_bound(stmt.cond, dec_name, after_expr) \
                if dec_meta["kind"] in ("int", "local") else None
            line = stmt.span.line if stmt.span else 0
            if bound_expr is not None:
                try:
                    bound = sx.tx(bound_expr, state, path)[0]
                    goal = (f"(and (> {after} {before}) (>= (- {bound} {after}) 0) "
                            f"(< (- {bound} {after}) (- {bound} {before})))")
                    solve_goal(goal, line,
                               f"@total: loop counter {dec_name} must increase "
                               f"toward its bound every iteration", path + [cond])
                except _Unsupported:
                    out["unsupported"] += 1
            elif dec_meta["kind"] in ("int", "local") and not assigned_dec:
                out["unsupported"] += 1
            else:
                goal = f"(and (>= {before} 0) (>= {after} 0) (< {after} {before}))"
                solve_goal(goal, line,
                           f"@total: while loop must strictly decrease dec "
                           f"{dec_name} every iteration", path + [cond])
        poison(state, _assigned_names(stmt.then))

    walk(decl.body, st, [])
    kinds = {o["status"] for o in out["obligations"]}
    if out["issues"]:
        out["status"] = "failed"
    elif "refuted" in kinds:
        out["status"] = "refuted"
    elif "solver-missing" in kinds:
        out["status"] = "solver-missing"
    elif "unknown" in kinds:
        out["status"] = "unknown"
    elif out["unsupported"]:
        out["status"] = "unsupported"
    else:
        out["status"] = "proved"
    return out

def _equiv_ref_qname(mod, decl):
    """Resolve a decl's @equiv attr to a qualified fn name (mirrors
    checker validation in types.py). None when absent/malformed."""
    for a in decl.attrs:
        if a.name != "equiv":
            continue
        if len(a.args) == 1:
            ref = a.args[0]
        elif len(a.args) == 2:
            ref = f"{a.args[0]}::{a.args[1]}"
        else:
            return None
        return ref if "::" in ref else f"{mod}::{ref}"
    return None


def _rename_param_vars(node, mapping):
    """Deep-walk an AST copy, renaming Var nodes per mapping."""
    if isinstance(node, list):
        for x in node:
            _rename_param_vars(x, mapping)
        return
    if isinstance(node, tuple):
        for x in node:
            _rename_param_vars(x, mapping)
        return
    if hasattr(node, "__dict__"):
        if type(node).__name__ == "Expr" and getattr(node, "kind", None) == "var" \
                and getattr(node, "value", None) in mapping:
            node.value = mapping[node.value]
        for v in vars(node).values():
            _rename_param_vars(v, mapping)


def _uniquify_smt_names(texts, taken, keep):
    """Rename solver consts in `texts` that collide with `taken`
    (same fresh-var names from a second symexec run) by appending
    '__n'; names in `keep` (shared params) are left alone."""
    import re as _re
    out = list(texts)
    for name in sorted(taken - keep):
        pat = _re.compile(r"(?<![A-Za-z0-9_])" + _re.escape(name) +
                          r"(?![A-Za-z0-9_])")
        new = name + "__n"
        out = [pat.sub(new, t) for t in out]
    return out


def prove_equiv(prog, old_q, new_q, bv=False):
    """Tier-2 differential equivalence for one pair.

    Symbolically executes both fns over shared inputs (the new fn's
    params renamed to the old fn's), then asks the solver for a
    model satisfying both reqs with old(x) != new(x). UNSAT proves
    value-equivalence on the modelled subset (scalar/bool results
    where both reqs hold; body traps and collection contents are
    outside the model — Tier-1 fuzz covers those). SAT yields a
    concrete counterexample. Returns a dict with status in
    proved|refuted|unknown|unsupported|solver-missing.
    """
    out = {"old": old_q, "new": new_q, "status": "unknown",
           "counterexample": None, "unsupported": 0}
    if not solver_available():
        out["status"] = "solver-missing"
        return out
    decls = {}
    for q in (old_q, new_q):
        sig = prog.fns.get(q)
        decls[q] = sig.decl if sig else None
    old_decl, new_decl = decls[old_q], decls[new_q]
    if old_decl is None or new_decl is None:
        out["status"] = "unsupported"
        return out
    if len(old_decl.params) != len(new_decl.params):
        out["status"] = "unsupported"
        return out
    import copy
    nd = copy.deepcopy(new_decl)
    mapping = {}
    for op, np_ in zip(old_decl.params, nd.params):
        mapping[np_.name] = op.name
        np_.name = op.name
    _rename_param_vars(nd, mapping)
    try:
        sxo = run_symexec(old_decl, bv, prog=prog, caller_qname=old_q)
        sxn = run_symexec(nd, bv, prog=prog, caller_qname=new_q)
    except Exception:
        out["status"] = "unsupported"
        return out
    out["unsupported"] = sxo.unsupported + sxn.unsupported
    if sxo.res is None or sxn.res is None or not sxo.res_known or not sxn.res_known:
        out["status"] = "unsupported"
        return out
    if bool(sxo.res[1]) != bool(sxn.res[1]):
        out["status"] = "unsupported"
        return out
    if sxo.res_len is not None or sxn.res_len is not None:
        out["status"] = "unsupported"
        return out
    # Merge solver contexts: drop the new run's re-declares of the
    # shared params, uniquify its fresh consts against the old run's.
    shared = {p.name for p in old_decl.params}
    shared |= {f"len__{p.name}" for p in old_decl.params}
    drop_prefixes = tuple(f"(declare-const {p} " for p in shared)
    n_declares = [d for d in sxn.declares if not d.startswith(drop_prefixes)]
    decl_re = re.compile(r"\(declare-const\s+(\S+)")
    old_names = set()
    for d in sxo.declares:
        m = decl_re.search(d)
        if m:
            old_names.add(m.group(1))
    n_asserts = list(sxn.final_state.asserts)
    new_texts = (list(n_declares) + list(sxn.entry_asserts) + n_asserts
                 + list(sxn.req_asserts))
    new_texts = _uniquify_smt_names(new_texts, old_names, shared)
    _cut = len(n_declares) + len(sxn.entry_asserts) + len(n_asserts)
    n_declares, n_entry, n_req = (new_texts[:len(n_declares)],
                                  new_texts[len(n_declares):_cut],
                                  new_texts[_cut:])
    n_res = _uniquify_smt_names([sxn.res[0]], old_names, shared)[0]
    lines = [f"(set-option :timeout {TIMEOUT_MS})",
             f"(set-logic {'QF_BV' if bv else 'QF_LIA'})"]
    lines.extend(sxo.declares)
    lines.extend(n_declares)
    for a in (list(sxo.entry_asserts) + list(sxo.req_asserts)
              + list(sxo.final_state.asserts) + n_entry + n_req):
        lines.append(f"(assert {a})")
    goal = f"(= {sxo.res[0]} {n_res})"
    lines.append(f"(assert (not {goal}))")
    lines.append("(check-sat)")
    status, model = solve_query("\n".join(lines) + "\n")
    out["status"] = status
    if status == "refuted":
        cx = _counterexample(model, sxo, bv)
        out["counterexample"] = cx
        out["counterexample_args"] = [cx.get(p.name) for p in old_decl.params]
    elif status == "proved" and out["unsupported"]:
        out["status"] = "unsupported"
    return out


def proven_results(prog):
    """Tier-2 results for @verify/@total fns, or [] when no solver is
    available (callers then simply get no proof-driven elision)."""
    if not solver_available():
        return []
    return prove_program(prog, only_marked=True)


FUZZ_FALLBACK_ITERATIONS = 256
_FUZZ_SUPPORTED_TYS = {"int", "refined", "bool", "str", "bytes", "list",
                       "dict", "set", "result", "opt", "enum", "struct",
                       "vec", "float"}


def _fuzz_value_json(v):
    if isinstance(v, tuple):
        return [_fuzz_value_json(x) for x in v]
    if isinstance(v, list):
        return [_fuzz_value_json(x) for x in v]
    if isinstance(v, dict):
        return {str(k): _fuzz_value_json(x) for k, x in v.items()}
    return v


def _fuzz_gen(ty, rng, prog, depth=0):
    # gen_value with wide ints recentered around 0 a third of the
    # time (mirrors equiv._equiv_gen): gen_value's window is
    # anchored at the type's lo bound, so reqs like x >= 0 on i64
    # would never be exercised.
    from .fuzz import _bounds, gen_value
    if ty and ty[0] == "int":
        if rng.random() < 0.35:
            lo, hi = _bounds(ty)
            return max(lo, min(hi, rng.randint(-100, 100)))
    elif ty and ty[0] == "refined" and ty[1][0] == "int":
        if rng.random() < 0.35:
            lo, hi = ty[2]
            nlo, nhi = max(lo, -100), min(hi, 100)
            if nlo <= nhi:
                return rng.randint(nlo, nhi)
    return gen_value(ty, rng, prog, depth)


def _fuzz_run(prog, qname, decl, param_tys, make_machine):
    # run_prop-shaped loop targeting FUZZ_FALLBACK_ITERATIONS
    # *executed* (req-satisfying) cases within an attempt budget.
    # Returns {"ok", "executed", "skipped", and on failure
    # "values"/"error"} with the counterexample delta-shrunk.
    import random
    from .fuzz import _reqs_hold, _shrink
    from .runtime import RiftTrap
    rng = random.Random(0)
    machine = make_machine(0)
    executed = 0
    skipped = 0
    attempts = 0
    while executed < FUZZ_FALLBACK_ITERATIONS and attempts < 8192:
        attempts += 1
        args = [_fuzz_gen(param_tys[i] if i < len(param_tys) else ("any",),
                          rng, prog)
                for i in range(len(decl.params))]
        env = {prm.name: v for prm, v in zip(decl.params, args)}
        try:
            if not _reqs_hold(decl, env, qname):
                skipped += 1
                continue
        except RiftTrap:
            skipped += 1
            continue
        executed += 1
        try:
            machine.call_checked(qname, args)
        except RiftTrap as trap:
            if trap.code == "E171" and trap.detail.get("kind") == "req":
                executed -= 1
                skipped += 1
                continue
            if trap.code in ("E901", "E902", "E163", "E903"):
                # Resource/capability trap (fuel, memory, call
                # depth): an execution-model artifact, never a
                # contract counterexample — count as skipped and
                # keep sampling (e.g. deep-but-terminating @total
                # recursion). @total termination itself is never
                # affected by fuzzing either way.
                executed -= 1
                skipped += 1
                continue
            counter = _shrink(make_machine, prog, qname, decl, param_tys,
                              args, trap)
            return {"ok": False, "executed": executed, "skipped": skipped,
                    "values": counter[0],
                    "error": f"{trap.code}: {trap.msg}"}
    return {"ok": executed > 0, "executed": executed, "skipped": skipped}


def _fuzz_safety_fallback(prog, qname, decl, make_machine):
    # Tier-1 prop-fuzz fallback after SMT unknown (E232): a found
    # counterexample is a real refutation; a clean run is only ever
    # "unproved_fuzz_ok" (never "proved", so it can never elide
    # checks in cgen — only SMT unsat does that). @total termination
    # is untouched. Returns (payload, counterexample_or_None, error).
    effects = set(getattr(decl, "effects", []) or [])
    bad = sorted(effects - {"IO"})
    if bad:
        return ({"skipped": True,
                 "reason": "unmocked effects: " + ", ".join(bad)}, None, None)
    sig = prog.fns.get(qname)
    param_tys = [pty for (_n, pty, _o, _s) in sig.params] if sig else []
    for ty in param_tys:
        if not ty or ty[0] not in _FUZZ_SUPPORTED_TYS:
            return ({"skipped": True,
                     "reason": "unsupported param type for fuzzing"}, None, None)
    param_tys = list(param_tys) + [("any",)] * max(0, len(decl.params) - len(param_tys))
    try:
        res = _fuzz_run(prog, qname, decl, param_tys, make_machine)
    except Exception as ex:
        return ({"skipped": True, "reason": f"fuzz error: {ex}"}, None, None)
    executed = int(res.get("executed", 0))
    skipped_n = int(res.get("skipped", 0))
    if res.get("ok"):
        if executed <= 0:
            return ({"skipped": True,
                     "reason": "no req-satisfying inputs generated",
                     "cases": 0}, None, None)
        return ({"cases": executed, "skipped": skipped_n,
                 "passed": True}, None, None)
    if executed <= 0 and not res.get("values"):
        return ({"skipped": True,
                 "reason": "no req-satisfying inputs generated",
                 "cases": 0}, None, None)
    cx = {}
    values = res.get("values") or []
    for i, prm in enumerate(decl.params):
        if i < len(values):
            cx[prm.name] = _fuzz_value_json(values[i])
    return ({"cases": executed, "skipped": skipped_n, "passed": False}, cx,
            str(res.get("error", "fuzz counterexample")))

def prove_program(prog, only_marked=True, make_machine=None):
    results = []
    for qname, sig in sorted(prog.fns.items()):
        decl = sig.decl
        if decl is None:
            continue
        attrs = {a.name: a for a in decl.attrs}
        is_verify = "verify" in attrs
        is_total = "total" in attrs
        is_equiv = "equiv" in attrs
        if only_marked and not (is_verify or is_total or is_equiv):
            continue
        issues = []
        term_info = None
        if is_total:
            dec_name = _total_dec(attrs["total"])
            if not dec_name:
                issues.append("E220: @total without decreasing variant (dec ...)")
            else:
                term_info = check_total_termination(prog, decl, dec_name)
                issues.extend(term_info["issues"])
        entry = {"symbol": qname, "status": "skipped", "obligations": 0,
                 "unsupported": 0, "has_goal": False, "issues": issues,
                 "smt": "", "detail": [], "mode": "int",
                 "total": term_info["status"] if term_info else "skipped",
                 "term_obligations": len(term_info["obligations"]) if term_info else 0}
        if is_verify or is_total:
            bv = bool(is_verify and "bv" in attrs["verify"].args)
            sx = run_symexec(decl, bv, total_mode=bool(is_total),
                             prog=prog, caller_qname=qname)
            entry["mode"] = "bv" if bv else "int"
            entry["smt"] = _script_text(sx)
            if term_info and term_info["queries"]:
                entry["smt"] += "\n;; @total termination\n" + "\n".join(term_info["queries"])
            unsupported = sx.unsupported + (term_info["unsupported"] if term_info else 0)
            entry["unsupported"] = unsupported
            entry["has_goal"] = any(o["kind"] == "ens" for o in sx.obligations)
            detail = _solve_obligations(sx, bv)
            if term_info:
                detail = list(term_info["obligations"]) + detail
            entry["detail"] = detail
            entry["obligations"] = len(detail)
            entry["status"] = _aggregate(detail, unsupported)
            if issues:
                entry["status"] = "failed"
        elif issues:
            entry["status"] = "failed"
        if is_equiv:
            ref_q = _equiv_ref_qname(qname.split("::", 1)[0], decl)
            _bv = bv if (is_verify or is_total) else False
            eq = prove_equiv(prog, qname, ref_q, _bv) if ref_q else {
                "old": qname, "new": None, "status": "unsupported",
                "counterexample": None, "unsupported": 0}
            entry["equiv"] = eq
            entry["detail"] = list(entry.get("detail") or []) + [{
                "kind": "equiv", "line": decl.span.line if decl.span else 0,
                "msg": f"equivalent to {ref_q}",
                "status": eq["status"],
                "counterexample": eq.get("counterexample") or {}}]
            entry["obligations"] = len(entry["detail"])
            entry["unsupported"] = (entry.get("unsupported") or 0) + \
                (eq.get("unsupported") or 0)
            if entry.get("status") != "failed":
                agg = _aggregate(entry["detail"], entry["unsupported"])
                if agg == "proved" and eq["status"] == "unsupported":
                    agg = "unsupported"
                entry["status"] = agg
        # E232 -> Tier-1 fuzz fallback (make_machine supplied by CLI
        # callers with a lowered program; elision paths pass None).
        # A fuzz pass is never "proved"; @total status is untouched.
        if entry.get("status") == "unknown" and make_machine is not None:
            payload, cx, err = _fuzz_safety_fallback(prog, qname, decl,
                                                     make_machine)
            if cx is not None:
                entry["status"] = "refuted"
                entry["fuzz"] = payload
                entry["detail"] = list(entry.get("detail") or []) + [{
                    "kind": "fuzz", "line": 0,
                    "msg": f"Tier-1 fuzz counterexample (after E232): {err}",
                    "status": "refuted", "fix": None, "counterexample": cx}]
                entry["obligations"] = len(entry["detail"])
            elif payload.get("passed"):
                entry["status"] = "unproved_fuzz_ok"
                entry["fuzz"] = payload
            else:
                entry["fuzz"] = payload
        results.append(entry)
    return results
