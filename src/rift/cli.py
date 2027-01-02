"""`rift` — the all-in-one CLI. One static entry point for the whole
lifecycle: init/check/run/build/test/sandbox/fmt/map/slice/patch/
record/replay/mcp/spec/eval/migrate/import-py/import-ts.

--agent (or RIFT_AGENT=1): single-line NDJSON diagnostics with exact
spans, have/need, and machine-applicable fixes. Exit codes: 0 ok,
1 diagnostics/trap/test failure, 2 usage/internal, 3 prove-unavailable.
"""
from __future__ import annotations

import argparse
import copy
import io
import json
import os
import sys
import time
import zipfile

from .fmt import format_file, format_item, format_source, format_type
from .lexer import LexError
from .dialect import normalize_for_fix, normalize_source, parse_source_dialect
from .parser import ParseError, parse_source
from .runtime import Ctx, RiftTrap
from .store import ItemStore, cache_dir_for, cache_get, cache_put, content_hash

CACHE_VERSION = "rir-v13"  # bump whenever RIR lowering or runtime semantics change

try:
    import _bundle as _bundled_module
    BUNDLED_SOURCES = _bundled_module.SOURCES  # [[display, module, source], ...]
except Exception:
    BUNDLED_SOURCES = None


# ------------------------------------------------------------------ utils
def agent_on(args) -> bool:
    return bool(getattr(args, "agent", False) or os.environ.get("RIFT_AGENT") == "1")


def eprint(*a):
    print(*a, file=sys.stderr)


def parse_int_reward(s):
    if s is None:
        return None
    s = str(s).replace("_", "").strip()
    mult = 1
    if s.upper().endswith("MB"):
        mult = 1024 * 1024
        s = s[:-2]
    elif s.upper().endswith("KB"):
        mult = 1024
        s = s[:-2]
    return int(s) * mult


def discover_files(target):
    """Return [(display, module, abspath, source)] for a file/dir target."""
    if BUNDLED_SOURCES and (target is None or not os.path.exists(str(target))):
        out = []
        for entry in BUNDLED_SOURCES:
            if len(entry) == 3:
                out.append((entry[0], entry[1], None, entry[2]))
            else:
                out.append(tuple(entry))
        return out
    target = target or "."
    if os.path.isfile(target):
        with open(target, encoding="utf-8") as fh:
            src = fh.read()
        stem = os.path.splitext(os.path.basename(target))[0]
        return [(target, stem, os.path.abspath(target), src)]
    root = os.path.abspath(target)
    found = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames
                       if d not in (".rift", ".git", "__pycache__")
                       and not d.startswith(".")]
        for fn in sorted(filenames):
            if fn.endswith(".rf") and not (dirpath == root and fn == "rift.rf"):
                ap = os.path.join(dirpath, fn)
                rel = os.path.relpath(ap, root)
                with open(ap, encoding="utf-8") as fh:
                    src = fh.read()
                parts = rel[:-3].split(os.sep)  # strip .rf
                module = parts[0] if len(parts) == 1 else ".".join(parts)
                found.append((rel, module, ap, src))
    return found


class LoadFailure(Exception):
    def __init__(self, lines, filemap):
        self.lines = lines        # [(file, code, line, col, msg)]
        self.filemap = filemap    # module -> display


def _target_dir(target):
    target = target or "."
    if os.path.isdir(target):
        return target
    return os.path.dirname(os.path.abspath(target)) or "."


def _glob_match(pat, s):
    if "*" not in pat:
        return pat == s
    parts = pat.split("*")
    pos = 0
    for i, part in enumerate(parts):
        if not part:
            continue
        idx = s.find(part, pos)
        if idx < 0:
            return False
        if i == 0 and idx != 0:
            return False
        pos = idx + len(part)
    last = parts[-1]
    if last and not s.endswith(last):
        return False
    return True


def _prog_modules(prog):
    mods = prog.modules
    if isinstance(mods, dict):
        return list(mods.items())
    return list(mods)


def _firewall_diags(prog, target):
    from .types import Diagnostic
    path = os.path.join(_target_dir(target), "rift.rf")
    try:
        with open(path, encoding="utf-8") as fh:
            text = fh.read()
    except OSError:
        return []
    rules = []
    verify_globs = []
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        toks = line.split()
        if toks[0] == "pure" and len(toks) >= 2:
            rules.append((toks[1], "pure", []))
        elif toks[0] == "allow" and len(toks) >= 2:
            effs = []
            for tok in toks[2:]:
                if tok == "=":
                    continue
                effs.extend(e.strip() for e in tok.split(",") if e.strip())
            rules.append((toks[1], "allow", effs))
        elif toks[0] == "require_verify" and len(toks) >= 2:
            verify_globs.append(toks[1])
    out = []
    for mod_name, file in _prog_modules(prog):
        for decl in file.items:
            if getattr(decl, "kind", None) != "fn":
                continue
            q = f"{mod_name}::{decl.name}"
            for mod_glob, kind, allowed in rules:
                if not _glob_match(mod_glob, mod_name):
                    continue
                if kind == "pure":
                    if decl.effects:
                        out.append(Diagnostic(
                            "E181", q, decl.span,
                            f"firewall: module '{mod_name}' is pure but fn '{q}' declares effects {', '.join(decl.effects)}",
                            have=",".join(decl.effects), need="pure (no effects)"))
                else:
                    off = [e for e in decl.effects if e not in allowed]
                    if off:
                        out.append(Diagnostic(
                            "E181", q, decl.span,
                            f"firewall: fn '{q}' effects {', '.join(off)} exceed allowlist for module '{mod_name}'",
                            have=",".join(off), need=",".join(sorted(allowed))))
            for g in verify_globs:
                if _glob_match(g, q):
                    names = [a.name for a in decl.attrs]
                    if "verify" not in names and "total" not in names:
                        out.append(Diagnostic(
                            "E182", q, decl.span,
                            f"firewall: fn '{q}' matches require_verify '{g}' but has no @verify/@total",
                            have="unverified", need="@verify or @total"))
    return out


def _spec_header_text(decl):
    from .fmt import format_expr
    parts = []
    for a in decl.attrs:
        if a.name in ("verify", "total", "equiv"):
            parts.append(f"@{a.name}({', '.join(a.args)})")
    for r in decl.reqs:
        parts.append(f"req {format_expr(r, 0, 0)}")
    for e in decl.enss:
        parts.append(f"ens {format_expr(e, 0, 0)}")
    return "\n".join(parts)


def _spec_header_hash(decl):
    import hashlib
    return hashlib.blake2b(_spec_header_text(decl).encode(), digest_size=16).hexdigest()


def _read_spec_lock(dirpath):
    out = {}
    try:
        with open(os.path.join(dirpath, ".rift-spec.lock"), encoding="utf-8") as fh:
            for line in fh:
                parts = line.split()
                if len(parts) >= 2:
                    out[parts[0]] = parts[1]
    except OSError:
        pass
    return out


def _spec_lock_diags(prog, dirpath):
    from .types import Diagnostic
    current = []
    for mod_name, file in _prog_modules(prog):
        for decl in file.items:
            if getattr(decl, "kind", None) != "fn":
                continue
            if not _spec_header_text(decl):
                continue
            current.append((f"{mod_name}::{decl.name}", _spec_header_hash(decl), decl.span))
    lockpath = os.path.join(dirpath, ".rift-spec.lock")
    if not os.path.exists(lockpath):
        lines = sorted(f"{q} {h}" for q, h, _ in current)
        with open(lockpath, "w", encoding="utf-8") as fh:
            fh.write(("\n".join(lines) + "\n") if lines else "")
        return []
    locked = _read_spec_lock(dirpath)
    out = []
    curq = {q for q, _, _ in current}
    for q, h, span in current:
        old = locked.get(q)
        if old is not None and old != h:
            out.append(Diagnostic(
                "E092", q, span,
                f"spec_locked: spec header changed since lock (locked {old[:8]}, now {h[:8]}); restore the locked spec or delete .rift-spec.lock",
                have=old, need=h))
    fallback = current[0][2] if current else None
    for q in sorted(locked):
        if q not in curq:
            if fallback is not None:
                span = type(fallback)(0, 0, 0, 0)
            else:
                try:
                    from .lexer import Span as _Span
                except Exception:
                    from .ast_nodes import Span as _Span
                span = _Span(0, 0, 0, 0)
            out.append(Diagnostic(
                "E092", q, span,
                f"spec_locked: locked fn '{q}' removed or lost its spec",
                have="locked spec missing", need="restore spec"))
    return out


def load_program(target, lock_spec=False):
    """Parse + prepare + check. Returns (prog, checker, files, root)."""
    from .types import prepare_program
    if not lock_spec:
        lock_spec = os.environ.get("RIFT_LOCK_SPEC") == "1"

    files = discover_files(target)
    if not files:
        raise LoadFailure([("<none>", "E000", 0, 0, "no .rf files found")], {})
    modules: dict = {}
    filemap: dict = {}
    for display, module, _ap, src in files:
        filemap.setdefault(module, display)
        try:
            fast = parse_source_dialect(src, module, display)
        except (LexError, ParseError) as e:
            raise LoadFailure([(display, e.code, e.span.line, e.span.col, e.msg)],
                              filemap)
        if module in modules:
            modules[module].imports.extend(fast.imports)
            modules[module].items.extend(fast.items)
        else:
            modules[module] = fast
    prog, checker = prepare_program(modules)
    diags = checker.check_program()
    fw = _firewall_diags(prog, target)
    if fw:
        diags = list(diags) + fw
        checker.diags = diags
    if lock_spec:
        sds = _spec_lock_diags(prog, _target_dir(target))
        if sds:
            diags = list(diags) + sds
            checker.diags = diags
    # Cache/artifacts always live under the invocation cwd (.rift/),
    # regardless of whether the target is a file in a subdirectory.
    root = os.getcwd()
    return prog, checker, files, root, diags, filemap


def emit_diags(diags, filemap, agent):
    for d in diags:
        mod = d.sym.split("::")[0] if "::" in d.sym else ""
        f = filemap.get(mod, "main.rf")
        # module may be dotted (src.auth): filemap keys are module names
        if agent:
            print(d.to_agent(f))
        else:
            eprint(d.human(f))


# ---------------------------------------------------------- per-symbol cache
# Bet 1: one entry per top-level fn in `.rift/cache/shard_<hh>.json` (256 shards),
# keyed by the fn's own formatted-text hash plus interface hashes
# of referenced symbols (bodyless header + canonicalised checker
# FnSig + signature type definitions; full definition for types).
# Dependency edges are a token superset over AST + formatted text
# + resolved-signature type names, resolving to *all* same-short-
# name symbols. A body-only edit rebuilds only its own entry;
# interface/type edits rebuild all users. CACHE_VERSION must be
# bumped whenever lowering semantics change, otherwise stale RIR
# entries survive code fixes. Rust twin:
# crates/rift-interp/src/cache.rs — keep derivations identical.

def _push_segments(text, out):
    cur = []
    for ch in str(text):
        if ch.isalnum() or ch == "_":
            cur.append(ch)
        elif cur:
            out.add("".join(cur))
            cur = []
    if cur:
        out.add("".join(cur))


def _expr_tokens(e, out):
    if e.kind in ("var", "field", "binop", "unop") and isinstance(e.value, str):
        _push_segments(e.value, out)
    for a in e.args:
        _push_segments(a, out)
    if e.a is not None:
        _expr_tokens(e.a, out)
    if e.b is not None:
        _expr_tokens(e.b, out)
    for it in e.items:
        _item_tokens(it, out)
    for p in e.params:
        out.add(p.name)
        if p.ty is not None:
            _push_segments(format_type(p.ty), out)
    if e.body is not None:
        _expr_tokens(e.body, out)


def _item_tokens(it, out):
    # Expr | (Expr, Expr) dict pair | (Pattern, payload, is_block)
    if isinstance(it, tuple):
        if len(it) == 3 and type(it[0]).__name__ == "Pattern":
            _case_tokens(it, out)
        else:
            for x in it:
                _expr_tokens(x, out)
        return
    _expr_tokens(it, out)


def _pattern_tokens(p, out):
    if isinstance(p.value, str):
        _push_segments(p.value, out)
    for a in p.args:
        _pattern_tokens(a, out)


def _case_tokens(c, out):
    pattern, payload, _is_block = c
    _pattern_tokens(pattern, out)
    if isinstance(payload, list):
        for s in payload:
            _stmt_tokens(s, out)
    elif payload is not None:
        _expr_tokens(payload, out)


def _stmt_tokens(s, out):
    if s.name:
        _push_segments(s.name, out)
    if s.ty is not None:
        _push_segments(format_type(s.ty), out)
    if s.expr is not None:
        _expr_tokens(s.expr, out)
    if s.cond is not None:
        _expr_tokens(s.cond, out)
    if s.target is not None:
        _expr_tokens(s.target, out)
    for t in s.then:
        _stmt_tokens(t, out)
    for t in s.els:
        _stmt_tokens(t, out)
    for c in s.cases:
        _case_tokens(c, out)


def _fn_tokens(decl, out):
    out.add(decl.name)
    for p in decl.params:
        out.add(p.name)
        if p.ty is not None:
            _push_segments(format_type(p.ty), out)
        for a in p.attrs:
            out.add(a.name)
            for t in a.args:
                _push_segments(t, out)
    for gname, bound in decl.generics:
        out.add(gname)
        _push_segments(bound, out)
    if decl.ret is not None:
        _push_segments(format_type(decl.ret), out)
    if decl.err_ty is not None:
        _push_segments(format_type(decl.err_ty), out)
    for a in decl.attrs:
        out.add(a.name)
        for t in a.args:
            _push_segments(t, out)
    for e in decl.reqs:
        _expr_tokens(e, out)
    for e in decl.enss:
        _expr_tokens(e, out)
    for s in decl.body:
        _stmt_tokens(s, out)


def _ty_names(ty, out):
    """Type names in a resolved checker type (inference may name
    types the AST never mentions)."""
    if not isinstance(ty, tuple) or not ty:
        return
    k = ty[0]
    if k in ("struct", "enum"):
        out.add(ty[1])
    elif k == "refined":
        if ty[4]:
            out.add(ty[4])
        _ty_names(ty[1], out)
    elif k in ("list", "opt", "set", "vec", "mutex", "task"):
        _ty_names(ty[1], out)
    elif k == "fn":
        for p in ty[1]:
            _ty_names(p, out)
        _ty_names(ty[2], out)
    elif k in ("dict", "result"):
        _ty_names(ty[1], out)
        _ty_names(ty[2], out)


def _ty_canon(ty, vars_):
    k = ty[0]
    if k == "int":
        return ("i" if ty[1] else "u") + str(ty[2])
    if k == "float":
        return f"f{ty[1]}"
    if k in ("bool", "str", "bytes", "void", "any", "ptr"):
        return k
    if k == "var":
        if ty[1] not in vars_:
            vars_[ty[1]] = len(vars_)
        return f"'t{vars_[ty[1]]}"
    if k == "list":
        return f"[{_ty_canon(ty[1], vars_)}]"
    if k == "opt":
        return f"{_ty_canon(ty[1], vars_)}?"
    if k == "struct":
        return f"struct:{ty[1]}"
    if k == "enum":
        return f"enum:{ty[1]}({','.join(ty[2])})"
    if k == "refined":
        lo, hi = ty[2]
        return f"ref:{_ty_canon(ty[1], vars_)}@{lo}..{hi}#{ty[3]}#{ty[4]}"
    if k == "vec":
        return f"vec[{_ty_canon(ty[1], vars_)},{ty[2]}]"
    if k == "mutex":
        return f"mutex[{_ty_canon(ty[1], vars_)},{ty[2]}]"
    if k == "task":
        return f"task[{_ty_canon(ty[1], vars_)};{','.join(sorted(ty[2]))}]"
    if k == "fn":
        return f"fn({','.join(_ty_canon(p, vars_) for p in ty[1])})->{_ty_canon(ty[2], vars_)}"
    if k == "dict":
        return f"map[{_ty_canon(ty[1], vars_)},{_ty_canon(ty[2], vars_)}]"
    if k == "set":
        return f"set[{_ty_canon(ty[1], vars_)}]"
    if k == "result":
        return f"result[{_ty_canon(ty[1], vars_)},{_ty_canon(ty[2], vars_)}]"
    return str(ty)


def _sig_canon(sig):
    vars_ = {}
    parts = [f"{name}:{_ty_canon(ty, vars_)}:{own}:{1 if secret else 0}"
             for (name, ty, own, secret) in sig.params]
    s = ",".join(parts) + "->" + _ty_canon(sig.ret, vars_) + "|err:"
    if sig.err_ty is not None:
        s += _ty_canon(sig.err_ty, vars_)
    s += "|eff:" + ",".join(sorted(sig.effects)) + "|own:" + sig.ret_own
    return s


def _iface_hash(prog, decl, sym, type_hash, short_types):
    sig = prog.fns.get(sym)
    if sig is None:
        return None
    header = copy.copy(decl)
    header.body = []
    inp = format_item(header) + "|sig:" + _sig_canon(sig)
    toks = set()
    for p in decl.params:
        if p.ty is not None:
            _push_segments(format_type(p.ty), toks)
    if decl.ret is not None:
        _push_segments(format_type(decl.ret), toks)
    if decl.err_ty is not None:
        _push_segments(format_type(decl.err_ty), toks)
    th = []
    for t in toks:
        for q in short_types.get(t, ()):
            th.append(type_hash[q])
    th.sort()
    inp += "|ty:" + "|".join(th)
    return content_hash(inp)


def _cache_plan(prog):
    """(decls, dirty) — decls are (mod, decl, sym, item_key, key)
    in lowering order. Dirty = ambiguous program shape (duplicate
    definitions, missing FnSig): serve nothing, full-lower."""
    type_hash = {}
    short_types = {}
    raw = []
    seen = set()
    dirty = False
    for mod, f in prog.modules.items():
        for it in f.items:
            tname = type(it).__name__
            if tname in ("TypeDef", "EnumDef"):
                q = f"{mod}::{it.name}"
                if q in type_hash:
                    dirty = True
                type_hash[q] = content_hash(format_item(it))
                short_types.setdefault(it.name, []).append(q)
            elif tname == "FnDef":
                sym = f"{mod}::{it.name}"
                if sym in seen:
                    dirty = True
                seen.add(sym)
                raw.append((mod, it, sym, content_hash(format_item(it))))
    short_fns = {}
    for _mod, decl, sym, _own in raw:
        short_fns.setdefault(decl.name, []).append(sym)
    ifaces = {}
    for _mod, decl, sym, _own in raw:
        h = _iface_hash(prog, decl, sym, type_hash, short_types)
        if h is None:
            dirty = True
            h = ""
        ifaces[sym] = h
    decls = []
    for mod, decl, sym, own in raw:
        tokens = set()
        _fn_tokens(decl, tokens)
        _push_segments(format_item(decl), tokens)
        sig = prog.fns.get(sym)
        if sig is not None:
            for (_n, ty, _o, _s) in sig.params:
                _ty_names(ty, tokens)
            _ty_names(sig.ret, tokens)
            if sig.err_ty is not None:
                _ty_names(sig.err_ty, tokens)
        deps = set()
        for t in tokens:
            for q in short_fns.get(t, ()):
                if q != sym:
                    deps.add(f"fn:{q}={ifaces[q]}")
            for q in short_types.get(t, ()):
                deps.add(f"ty:{q}={type_hash[q]}")
        key = content_hash("|".join([CACHE_VERSION, sym, own, "|".join(sorted(deps))]))
        decls.append((mod, decl, sym, f"{sym}={own}", key))
    return decls, dirty


def _fn_group_ok(fns, owner):
    if not fns or owner not in fns:
        return False
    for s in fns:
        if s == owner:
            continue
        if not s.startswith(owner):
            return False
        rest = s[len(owner):]
        if not (rest.startswith("::") or rest.startswith("__poll")):
            return False
    return True


def lower_cached(prog, checker, root, files):
    from .rir import Lowerer, lower_program, run_fuel_pass, run_perceus_pass

    decls, dirty = _cache_plan(prog)
    keys = [d[3] for d in decls]
    if dirty:
        bundle_key = content_hash(CACHE_VERSION + "|" + "|".join(sorted(keys)))
        return lower_program(prog, checker), False, keys, bundle_key
    fns = {}
    hit_all = True
    lw = Lowerer(prog, checker)
    # Sharded store: 256 files shard_<hh>.json (hh = key prefix),
    # each {key: payload}. Lazy-load per shard; flush dirty shards
    # once at the end. Markers write-if-missing (rewriting every
    # marker per run measured slower than all other phases).
    shards = {}
    dirty_shards = set()

    def shard_entries(hh):
        if hh not in shards:
            data = cache_get(root, "shard_" + hh)
            shards[hh] = data if isinstance(data, dict) else {}
        return shards[hh]

    for mod, decl, sym, _item_key, key in decls:
        entries = shard_entries(key[:2])
        entry = entries.get(key)
        if entry and entry.get("key") == key and _fn_group_ok(entry.get("fns") or {}, sym):
            fns.update(entry["fns"])
            continue
        hit_all = False
        lw.fns = {}
        lw.lower_decl(mod, decl)
        group = lw.fns
        for fn in group.values():
            fn.pop("_next_val", None)
            fn.pop("_next_block", None)
            run_perceus_pass(fn)
            run_fuel_pass(fn)
        entries[key] = {"key": key, "fns": group}
        dirty_shards.add(key[:2])
        fns.update(group)
    try:
        for hh in dirty_shards:
            cache_put(root, "shard_" + hh, shards[hh])
    except OSError:
        pass
    try:  # per-item markers for `check` cache stats (write-if-missing)
        cdir = cache_dir_for(root)
        for k in keys:
            marker = "item_" + content_hash(CACHE_VERSION + "|" + k)
            if not os.path.exists(os.path.join(cdir, marker + ".json")):
                cache_put(root, marker, {"key": k})
    except OSError:
        pass
    # Native-binary cache tag: entry keys cover dep interfaces, so
    # any edit that can alter RIR (incl. type-only edits) re-links.
    bundle_key = content_hash(CACHE_VERSION + "|" + "|".join(sorted(d[4] for d in decls)))
    return fns, hit_all, keys, bundle_key


def cache_stats(keys, root):
    hits = 0
    cdir = cache_dir_for(root)
    for k in keys:
        if os.path.exists(os.path.join(cdir, "item_" + content_hash(k) + ".json")):
            hits += 1
    return hits, len(keys) - hits


def find_main(prog, prefer_module=None):
    cands = [q for q, s in prog.fns.items()
             if q.endswith("::main") and s.decl is not None]
    if not cands:
        return None
    if prefer_module:
        for q in cands:
            if q.split("::")[0] == prefer_module:
                return q
    return sorted(cands)[0]


def make_ctx(fuel=None, mem=None, sandbox=False, seed=0, fs_root=None,
             allow_net=False, trace_mode=0, replay_log=None, blame=False):
    if sandbox and fuel is None:
        fuel = 10_000_000
    if sandbox and mem is None:
        mem = 512 * 1024 * 1024
    return Ctx(fuel=fuel, mem_limit=mem, seed=seed or 0,
               deterministic=sandbox, fs_root=fs_root,
               net_allowed=allow_net if sandbox else True,
               trace_mode=trace_mode,
               replay_log=replay_log or [], blame=blame)


def run_main(prog, checker, files, target, args, ctx, agent):
    root = os.getcwd()
    prefer = None
    if files:
        prefer = files[0][1]
    fns, _hit, _keys, _bk = lower_cached(prog, checker, root, files)
    main_sym = find_main(prog, prefer)
    if main_sym is None:
        if agent:
            print(json.dumps({"id": "E000", "msg": "no fn main() found in program",
                              "need": "fn main()"}))
        else:
            eprint("error: no fn main() found in program")
        return 1
    from .interp import Machine
    machine = Machine(prog, fns, ctx, enforce_contracts=True)
    try:
        machine.call_checked(main_sym, [])
    except RiftTrap as t:
        for line in ctx.out:
            print(line)
        ctx.out = []
        if agent:
            print(t.to_agent(files[0][0] if files else ""))
        else:
            eprint(f"ERROR {t.code} {t.msg}" + (f" (at {t.sym})" if t.sym else ""))
            for ln in ctx.logs:
                eprint(f"  log: {ln}")
        return 1
    for line in ctx.out:
        print(line)
    if ctx.trace_mode == 1:
        out_path = getattr(args, "out", None) or "trace.rlog"
        with open(out_path, "w", encoding="utf-8") as fh:
            for e in ctx.trace:
                fh.write(json.dumps(e, separators=(",", ":")) + "\n")
        if agent:
            print(json.dumps({"recorded": len(ctx.trace), "file": out_path}))
        else:
            eprint(f"recorded {len(ctx.trace)} capability calls -> {out_path}")
    if ctx.trace_mode == 2:
        if ctx.replay_idx < len(ctx.replay_log):
            # leftover entries = program diverged from recording
            eprint(f"warning: replay consumed {ctx.replay_idx}/{len(ctx.replay_log)} entries")
    return 0


def _load_or_report(target, agent):
    try:
        return load_program(target)
    except LoadFailure as lf:
        for (f, code, line, col, msg) in lf.lines:
            if agent:
                print(json.dumps({"id": code, "loc": f"{f}:{line}:{col}",
                                  "msg": msg}, separators=(",", ":")))
            else:
                eprint(f"{f}:{line}:{col}: {code} {msg}")
        return None


def _check_gate(loaded, agent):
    prog, checker, files, root, diags, filemap = loaded
    if diags:
        emit_diags(diags, filemap, agent)
        return None
    return loaded


# ------------------------------------------------------------------ commands
def cmd_init(args):
    dest = args.dir or "."
    os.makedirs(dest, exist_ok=True)
    main_rf = '''fn fib(n: u64) -> u64:
  if n < 2:
    ret n
  ret fib(n - 1) + fib(n - 2)

fn main() !IO:
  print(fib(10))
  print("hello from RIFT")

test "fib(10) == 55":
  assert fib(10) == 55
'''
    manifest = '''# rift.rf — project manifest (valid RIFT; parsed by the toolchain)
# app: "app"
# target: "native"
# caps: [!IO, !FS]
'''
    for name, text in (("main.rf", main_rf), ("rift.rf", manifest)):
        p = os.path.join(dest, name)
        if not os.path.exists(p):
            with open(p, "w", encoding="utf-8") as fh:
                fh.write(text)
    print(f"initialized RIFT project in {dest} (main.rf, rift.rf)")
    return 0


def cmd_check(args):
    agent = agent_on(args)
    t0 = time.perf_counter()
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 1
    prog, checker, files, root, diags, filemap = loaded
    if args.prove:
        return _cmd_prove(args, loaded, agent)
    if getattr(args, "fix", False):
        return _cmd_check_fix(args, loaded, agent)
    hits, misses = (0, 0)
    try:
        keys = []
        for mod, f in sorted(prog.modules.items()):
            for it in f.items:
                if type(it).__name__ == "FnDef":
                    keys.append(f"{mod}::{it.name}=" + content_hash(format_item(it)))
        keys = [CACHE_VERSION + "|" + k for k in keys]
        hits, misses = cache_stats(keys, root)
    except OSError:
        pass
    ms = (time.perf_counter() - t0) * 1000
    if diags:
        emit_diags(diags, filemap, agent)
        return 1
    if agent:
        print(json.dumps({"ok": True, "files": len(files),
                          "cache": {"hits": hits, "misses": misses},
                          "ms": round(ms, 1)}, separators=(",", ":")))
    else:
        print(f"ok — {len(files)} file(s), cache {hits} hit/{misses} miss, {ms:.1f}ms")
    return 0


def _cmd_check_fix(args, loaded, agent):
    """`rift check --fix`: apply only checker-guaranteed semantics-
    preserving insertions (E201 effect tags) + canonical fmt, write
    the files, and re-check. Unfixable diagnostics are reported and
    exit 1. --dry-run reports what would change without writing."""
    dry = bool(getattr(args, "dry_run", False))
    prog, checker, files, root, diags, filemap = loaded
    applied_total = 0
    changed_files = []
    for _round in range(3):
        by_file = _group_diags_by_file(diags, filemap)
        round_applied = 0
        pending = []
        for display, module, abspath, src in files:
            if abspath is None:
                continue
            src_fix = normalize_for_fix(src, module, display)
            fdiags = by_file.get(display, []) if src_fix is src else []
            new_src, n = apply_safe_fixes(src_fix, fdiags)
            formatted = n == 0
            if n == 0:
                try:
                    cand = format_source(src_fix)
                except Exception:
                    cand = src_fix
                if cand != src_fix:
                    new_src, formatted = cand, True
            if new_src != src:
                round_applied += n if n else 1
                pending.append((abspath, display, new_src))
        applied_total += round_applied
        if not pending:
            break
        changed_files = [d for _a, d, _s in pending]
        if dry:
            break
        for abspath, _display, new_src in pending:
            with open(abspath, "w", encoding="utf-8") as fh:
                fh.write(new_src)
        reloaded = _load_or_report(args.target, agent)
        if reloaded is None:
            return 1
        prog, checker, files, root, diags, filemap = reloaded
        if not diags:
            break
    if agent:
        print(json.dumps({"ok": not diags, "fix": {"applied": applied_total,
                            "files": changed_files, "dry_run": dry,
                            "remaining": len(diags)}},
                         separators=(",", ":")))
    else:
        if applied_total and not dry:
            print(f"applied {applied_total} fix(es) in "
                  f"{', '.join(changed_files) or '-'}")
        elif dry and changed_files:
            print(f"would apply fixes in {', '.join(changed_files)} (dry-run)")
    if diags:
        emit_diags(diags, filemap, agent)
        return 1
    return 0


def cmd_tools(args):
    agent = agent_on(args)
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 1
    loaded = _check_gate(loaded, agent)
    if loaded is None:
        return 1
    prog = loaded[0]
    from .mcp import build_tools, public_tools
    tools = public_tools(build_tools(prog))
    fmt = getattr(args, "format", None) or "mcp"
    if fmt == "mcp":
        out = {"tools": tools}
    elif fmt == "jsonschema":
        out = [{"name": t["name"], "description": t.get("description", ""),
                "parameters": t["inputSchema"]} for t in tools]
    elif fmt == "openai":
        out = [{"type": "function",
                "function": {"name": t["name"],
                             "description": t.get("description", ""),
                             "parameters": t["inputSchema"]}} for t in tools]
    elif fmt == "anthropic":
        out = [{"name": t["name"], "description": t.get("description", ""),
                "input_schema": t["inputSchema"]} for t in tools]
    else:
        out = {"tools": tools}
    print(json.dumps(out, separators=(",", ":"), ensure_ascii=False))
    return 0


def cmd_mutate(args):
    agent = agent_on(args)
    from .mutate import run_mutation
    symbol = getattr(args, "symbol", None)
    target = getattr(args, "target", None) or "."
    max_mutants = getattr(args, "max_mutants", None) or 20
    try:
        result = run_mutation(target, symbol, max_mutants=max_mutants)
    except KeyError as e:
        msg = str(e).strip("'")
        if agent:
            print(json.dumps({"id": "E091", "msg": msg}, separators=(",", ":")))
        else:
            eprint(f"error: {msg}")
        return 1
    except ValueError as e:
        if agent:
            print(json.dumps({"id": "E000", "msg": str(e)}, separators=(",", ":")))
        else:
            eprint(f"error: {e}")
        return 1
    if agent:
        print(json.dumps(result, separators=(",", ":"), ensure_ascii=False))
    else:
        print(f"mutants: {result['killed']}/{result['total']} killed, "
              f"{len(result['survived'])} survived (symbol {result['symbol']})")
        for s in result["survived"]:
            print(f"  survived {s['symbol']}:{s['line']}: "
                  f"{s['orig']!r} -> {s['mut']!r} ({s['op']})")
    return 0 if result["ok"] else 1


def _cmd_prove(args, loaded, agent):
    from .prove import prove_program
    prog, checker, files, root, diags, filemap = loaded
    if diags:
        emit_diags(diags, filemap, agent)
        return 1
    from .interp import Machine as _Machine
    from .runtime import Ctx as _Ctx
    _fns, _h, _k, _b = lower_cached(prog, checker, root, files)

    def _make_machine(seed):
        _ctx = _Ctx(fuel=10_000_000, seed=int(seed), deterministic=True,
                    fs_root=os.getcwd(), net_allowed=False)
        return _Machine(prog, _fns, _ctx, enforce_contracts=True)

    results = prove_program(prog, only_marked=True, make_machine=_make_machine)
    if args.emit_smt:
        for r in results:
            print(f";; {r['symbol']} status={r['status']}")
            print(r["smt"])
        return 0
    worst = 0
    for r in results:
        for iss in r["issues"]:
            if agent:
                print(json.dumps({"id": iss.split(":")[0], "sym": r["symbol"],
                                  "msg": iss}, separators=(",", ":")))
            else:
                eprint(f"{r['symbol']}: {iss}")
            worst = 1
        for ob in r.get("detail", []):
            if ob["status"] == "refuted":
                line = ob.get("line") or 0
                diag = {"id": "E221" if ob.get("kind") == "termination" else "E230",
                        "sym": r["symbol"],
                        "loc": f"{r['symbol']}:{line}",
                        "msg": ob["msg"],
                        "counterexample": ob.get("counterexample") or {}}
                if ob.get("fix"):
                    diag["fix"] = ob["fix"]
                if agent:
                    print(json.dumps(diag, separators=(",", ":")))
                else:
                    eprint(f"{r['symbol']}:{line}: {diag['id']} {ob['msg']} "
                           f"counterexample={diag['counterexample']}")
                worst = 1
            elif ob["status"] == "unknown":
                line = ob.get("line") or 0
                diag = {"id": "E232", "sym": r["symbol"],
                        "loc": f"{r['symbol']}:{line}",
                        "msg": f"smt unknown/timeout: {ob['msg']}"}
                if agent:
                    print(json.dumps(diag, separators=(",", ":")))
                else:
                    eprint(f"{r['symbol']}:{line}: E232 {diag['msg']}")
                worst = 1
        if agent:
            _line = {"symbol": r["symbol"], "status": r["status"],
                     "obligations": r["obligations"],
                     "unsupported": r["unsupported"]}
            if r.get("fuzz") is not None:
                _line["fuzz"] = r["fuzz"]
            print(json.dumps(_line, separators=(",", ":")))
        else:
            print(f"{r['symbol']}: {r['status']} "
                  f"({r['obligations']} obligations, {r['unsupported']} unsupported)")
        if r["status"] in ("refuted", "unknown", "unsupported", "failed"):
            worst = max(worst, 1)
        elif r["status"] == "solver-missing":
            worst = max(worst, 3)
    return worst

def _run_args_ctx(args, sandbox):
    fuel = parse_int_reward(getattr(args, "fuel", None))
    mem = parse_int_reward(getattr(args, "mem", None))
    allow = getattr(args, "allow", None) or []
    if isinstance(allow, str):
        allow = [allow]
    fs_root = None
    allow_net = not sandbox
    for a in allow:
        for part in str(a).split(","):
            if part.startswith("fs:"):
                fs_root = os.path.abspath(part[3:])
            elif part.startswith("net:"):
                allow_net = True
    if sandbox:
        fs_root = fs_root or os.getcwd()
    seed = getattr(args, "seed", 0) or 0
    return make_ctx(fuel=fuel, mem=mem, sandbox=sandbox, seed=seed,
                    fs_root=fs_root, allow_net=allow_net,
                    blame=bool(getattr(args, "blame", False)))


def _e095(agent, msg):
    if agent:
        print(json.dumps({"id": "E095", "msg": msg}, separators=(",", ":")))
    else:
        eprint(f"error: E095: {msg}")
    return 1


def _link_args(args):
    out = list(getattr(args, "link_obj", None) or [])
    for lib in (getattr(args, "link", None) or []):
        lib = str(lib)
        if lib.startswith("-") or lib.startswith("/") or \
                lib.endswith((".so", ".a", ".o")) or "/" in lib:
            out.append(lib)
        else:
            out.append("-l" + lib)
    return out


def cmd_run(args, sandbox=False):
    agent = agent_on(args)
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 1
    loaded = _check_gate(loaded, agent)
    if loaded is None:
        return 1
    prog, checker, files, root, diags, filemap = loaded
    if getattr(args, "threaded", False) and sandbox:
        return _e095(agent, "--threaded is not available under `rift sandbox` "
                           "(sandbox runs are interpreted)")
    if getattr(args, "native", False) or getattr(args, "threaded", False):
        return _run_native(prog, checker, files, root, args, agent)
    ctx = _run_args_ctx(args, sandbox)
    return run_main(prog, checker, files, args.target, args, ctx, agent)


def _run_native(prog, checker, files, root, args, agent):
    import subprocess as _sp
    from .cgen import CodegenError, compile_c, generate_c
    fns, _hit, _keys, bundle_key = lower_cached(prog, checker, root, files)
    entry = find_main(prog, files[0][1] if files else None)
    if entry is None:
        eprint("error: no fn main() found")
        return 1
    bindir = os.path.join(root, ".rift", "native")
    os.makedirs(bindir, exist_ok=True)
    threaded = bool(getattr(args, "threaded", False))
    link_args = _link_args(args)
    cache_tag = bundle_key + ("_thr" if threaded else "")
    if link_args:
        cache_tag += "_lnk" + content_hash("|".join(link_args))[:8]
    binary = os.path.join(bindir, cache_tag)
    if not os.path.exists(binary):
        try:
            csrc = generate_c(prog, fns, entry, threaded=threaded)
            compile_c(csrc, binary, "native", link_args=link_args,
                      threaded=threaded)
        except CodegenError as e:
            if agent:
                print(json.dumps({"id": "E300", "msg": str(e)}, separators=(",", ":")))
            else:
                eprint(f"error: {e}")
            return 1
    env = dict(os.environ)
    if getattr(args, "fuel", None):
        env["RIFT_FUEL"] = str(parse_int_reward(args.fuel))
    if getattr(args, "mem", None):
        env["RIFT_MEM"] = str(parse_int_reward(args.mem))
    if getattr(args, "seed", None):
        env["RIFT_SEED"] = str(args.seed)
    return _sp.run([binary], env=env).returncode


def cmd_sandbox(args):
    return cmd_run(args, sandbox=True)


def cmd_record(args):
    if getattr(args, "threaded", False):
        return _e095(agent_on(args), "--threaded opts out of deterministic "
                       "replay: recording requires the sequential par schedule")
    agent = agent_on(args)
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 1
    loaded = _check_gate(loaded, agent)
    if loaded is None:
        return 1
    prog, checker, files, root, diags, filemap = loaded
    ctx = _run_args_ctx(args, sandbox=True)
    ctx.trace_mode = 1
    ctx.trace = []
    return run_main(prog, checker, files, args.target, args, ctx, agent)


def cmd_replay(args):
    if getattr(args, "threaded", False):
        return _e095(agent_on(args), "--threaded opts out of deterministic "
                       "replay: replay requires the sequential par schedule")
    agent = agent_on(args)
    trace_path = getattr(args, "trace", None) or "trace.rlog"
    if not os.path.exists(trace_path):
        eprint(f"error: trace file not found: {trace_path}")
        return 2
    log = []
    with open(trace_path, encoding="utf-8") as fh:
        for ln in fh:
            ln = ln.strip()
            if ln:
                log.append(json.loads(ln))
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 1
    loaded = _check_gate(loaded, agent)
    if loaded is None:
        return 1
    prog, checker, files, root, diags, filemap = loaded
    ctx = _run_args_ctx(args, sandbox=True)
    ctx.trace_mode = 2
    header = log[0] if log and log[0].get("eff") == "@prog" else {}
    if "seed" in header:
        ctx.seed = header["seed"]
    ctx.replay_log = log
    ctx.replay_idx = 1 if header else 0
    fn_name = header.get("fn")
    if fn_name:
        from .interp import Machine
        fns, _h, _k, _b = lower_cached(prog, checker, root, files)
        machine = Machine(prog, fns, ctx, enforce_contracts=True)
        try:
            machine.call(fn_name, [])
        except RiftTrap as t:
            for line in ctx.out:
                print(line)
            ctx.out = []
            if agent:
                print(t.to_agent(files[0][0] if files else ""))
            else:
                eprint(f"ERROR {t.code} {t.msg}" + (f" (at {t.sym})" if t.sym else ""))
            return 1
        for line in ctx.out:
            print(line)
        ctx.out = []
        return 0
    return run_main(prog, checker, files, args.target, args, ctx, agent)


def cmd_test(args):
    from .fuzz import run_prop, run_verify
    from .interp import Machine
    agent = agent_on(args)
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 1
    prog, checker, files, root, diags, filemap = loaded
    if diags:
        emit_diags(diags, filemap, agent)
        return 1
    fns, _h, _k, _b = lower_cached(prog, checker, root, files)
    fuel = parse_int_reward(getattr(args, "fuel", None)) or 10_000_000
    filt = getattr(args, "filter", None)

    def make_machine(seed):
        ctx = Ctx(fuel=fuel, seed=int(seed), deterministic=True,
                  fs_root=os.getcwd(), net_allowed=False,
                  blame=bool(getattr(args, "blame", False)))
        return Machine(prog, fns, ctx, enforce_contracts=True)

    total = passed = 0
    failures = []
    t0 = time.perf_counter()
    for mod, f in sorted(prog.modules.items()):
        for it in f.items:
            if type(it).__name__ != "FnDef" or it.kind not in ("test", "prop", "verify"):
                continue
            qname = f"{mod}::{it.name}"
            label = it.title or it.name
            if filt and filt not in label and filt not in qname:
                continue
            total += 1
            ts = time.perf_counter()
            machine = make_machine(0)
            failure = None
            extra = ""
            try:
                if it.kind == "test":
                    machine.call(qname, [])
                elif it.kind == "prop":
                    ptys = [checker.tyref_to_ty(pp.ty) if pp.ty is not None else ("any",)
                            for pp in it.params]
                    res = run_prop(make_machine, prog, qname,
                                   iterations=getattr(args, "iterations", 200) or 200,
                                   seed=0, decl=it, param_tys=ptys)
                    if not res["ok"]:
                        failure = res.get("error", "prop failed")
                        extra = ("counterexample: "
                                 +", ".join(res.get("counterexample", [])))
                        _pf = {"test": qname, "kind": "prop",
                               "pass": False, "msg": failure,
                               "counterexample": res.get("counterexample", [])}
                        if res.get("blame") is not None:
                            _pf["blame"] = res["blame"]
                        failures.append(_pf)
                elif it.kind == "verify":
                    res = run_verify(make_machine, qname)
                    if not res["ok"]:
                        failure = res.get("error", "verify failed")
                        extra = f"states explored: {res.get('states')}"
                        _entry = {"test": qname, "kind": "verify",
                                  "pass": False, "msg": failure,
                                  "seed": res.get("seed")}
                        if res.get("schedule") is not None:
                            _entry["err"] = failure.split(":")[0]
                            _entry["schedule"] = res["schedule"]
                            _entry["trace"] = "race.rlog"
                            with open("race.rlog", "w", encoding="utf-8") as _fh:
                                _fh.write(json.dumps(
                                    {"eff": "@prog", "fn": qname,
                                     "seed": res.get("seed")}) + "\n")
                                for _t in res.get("choices", []):
                                    _fh.write(json.dumps(
                                        {"eff": "@sched", "op": "switch",
                                         "task": _t, "result": _t}) + "\n")
                            extra += "; interleaving written to race.rlog (rift replay <prog> --trace race.rlog)"
                        if res.get("blame") is not None:
                            _entry["blame"] = res["blame"]
                        failures.append(_entry)
            except RiftTrap as t:
                failure = f"{t.code}: {t.msg}"
                _tf = {"test": qname, "kind": it.kind, "pass": False,
                       "id": t.code, "msg": t.msg,
                       "bindings": t.detail.get("bindings", {})}
                if t.detail.get("blame") is not None:
                    _tf["blame"] = t.detail["blame"]
                failures.append(_tf)
            ms = (time.perf_counter() - ts) * 1000
            if failure is None:
                passed += 1
                if not agent:
                    print(f"  ok {label} ({ms:.1f}ms)")
            else:
                if agent:
                    if it.kind in ("test", "verify") and failures:
                        print(json.dumps(failures[-1], separators=(",", ":")))
                else:
                    print(f"FAIL {label} — {failure}")
                    if extra:
                        print(f"     {extra}")
    total_ms = (time.perf_counter() - t0) * 1000
    if agent:
        print(json.dumps({"ok": passed == total, "passed": passed,
                          "failed": total - passed, "total": total,
                          "ms": round(total_ms, 1)}, separators=(",", ":")))
    else:
        print(f"{passed}/{total} passed in {total_ms:.1f}ms")
    return 0 if passed == total else 1


def _equiv_human(p):
    old, new = p["old"], p["new"]
    st = p["status"]
    if st == "proved":
        return f"proved {old} == {new} [tier2]"
    if st == "equivalent":
        return (f"equivalent {old} == {new} "
                f"[fuzz {p['iterations']} trials, {p['skipped']} skipped]")
    if st in ("divergent", "refuted"):
        cx = ", ".join(p["counterexample"] or [])
        head = (f"DIVERGENT {old} != {new}" if st == "divergent"
                else f"REFUTED {old} != {new}")
        return "\n".join([f"{head} at ({cx})",
                           f"  old: {p['old_outcome']}",
                           f"  new: {p['new_outcome']}"])
    return f"error {old} == {new}: {p.get('error', 'unknown equiv failure')}"


def cmd_equiv(args):
    """`rift equiv <target> <old> <new> [--all] [--prove]`: Tier-1
    differential fuzz (default) and/or Tier-2 Z3 proof that two fns
    agree on every input satisfying both reqs. Exit 0 equivalent /
    proved, 1 divergent / refuted, 2 unresolved pair or error."""
    agent = agent_on(args)
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 2
    prog, checker, files, root, diags, filemap = loaded
    if diags:
        emit_diags(diags, filemap, agent)
        return 2
    from .equiv import resolve_qname, run_equiv
    from .interp import Machine
    from .rir import lower_program
    from .runtime import Ctx
    iterations = getattr(args, "iterations", 200) or 200
    seed = getattr(args, "seed", 0) or 0
    pairs = []
    if getattr(args, "all", False):
        for mod in sorted(prog.modules):
            for it in prog.modules[mod].items:
                if type(it).__name__ != "FnDef":
                    continue
                for a in it.attrs:
                    if a.name == "equiv":
                        if len(a.args) == 1:
                            ref = a.args[0]
                        elif len(a.args) == 2:
                            ref = f"{a.args[0]}::{a.args[1]}"
                        else:
                            ref = None
                        if ref:
                            rq = ref if "::" in ref else f"{mod}::{ref}"
                            pairs.append((f"{mod}::{it.name}", rq))
                        break
    else:
        old_q = resolve_qname(prog, getattr(args, "old", "") or "")
        new_q = resolve_qname(prog, getattr(args, "new", "") or "")
        if old_q is None or new_q is None:
            bad = (getattr(args, "old", "") if old_q is None
                   else getattr(args, "new", ""))
            if agent:
                print(json.dumps({"status": "error",
                                  "error": f"equiv target '{bad}' not found"},
                                 separators=(",", ":")))
            else:
                eprint(f"error: equiv target '{bad}' not found")
            return 2
        pairs = [(old_q, new_q)]
    if not pairs:
        if agent:
            print(json.dumps({"status": "error",
                              "error": "no @equiv pairs found"},
                             separators=(",", ":")))
        else:
            eprint("error: no @equiv pairs found (use --all or pass <old> <new>)")
        return 2
    fns = lower_program(prog, checker)
    fuel = parse_int_reward(getattr(args, "fuel", None)) or 10_000_000

    def make_machine(s):
        ctx = Ctx(fuel=fuel, seed=int(s), deterministic=True,
                  fs_root=os.getcwd(), net_allowed=False)
        return Machine(prog, fns, ctx, enforce_contracts=True)

    worst = 0
    for old_q, new_q in pairs:
        payload = run_equiv(make_machine, prog, old_q, new_q,
                            prove=bool(getattr(args, "prove", False)),
                            iterations=iterations, seed=seed)
        if agent:
            print(json.dumps(payload, separators=(",", ":")))
        else:
            print(_equiv_human(payload))
        if payload["status"] in ("divergent", "refuted"):
            worst = max(worst, 1)
        elif payload["status"] == "error":
            worst = max(worst, 2)
    return worst


def cmd_fmt(args):
    agent = agent_on(args)
    targets = args.files or ["."]
    changed = []
    rc = 0
    for tgt in targets:
        if tgt == "-":
            src = sys.stdin.read()
            sys.stdout.write(format_source(src))
            continue
        for display, module, abspath, src in discover_files(tgt):
            try:
                formatted = format_source(src, module)
            except (LexError, ParseError) as e:
                eprint(f"{display}:{e.span.line}:{e.span.col}: {e.code} {e.msg}")
                rc = 1
                continue
            if formatted != src:
                changed.append(display)
                if getattr(args, "check", False):
                    rc = 1
                elif abspath:
                    with open(abspath, "w", encoding="utf-8") as fh:
                        fh.write(formatted)
                if getattr(args, "stdout", False):
                    sys.stdout.write(formatted)
    if agent:
        print(json.dumps({"formatted": changed}, separators=(",", ":")))
    else:
        for c in changed:
            print(f"fmt {c}")
        if not changed:
            print("already canonical")
    return rc


def _store_for(target):
    store = ItemStore()
    for display, module, abspath, src in discover_files(target):
        store.index_file(module, display, abspath or display, src)
    return store


def cmd_map(args):
    store = _store_for(args.target or ".")
    for ln in store.map_lines(module=getattr(args, "module", None),
                              query=getattr(args, "query", None),
                              level=getattr(args, "level", "full")):
        print(ln)
    return 0


def cmd_impact(args):
    from .devmcp import compute_impact
    target = args.target or "."
    try:
        result = compute_impact(target, args.symbol)
    except KeyError as e:
        if agent_on(args):
            print(json.dumps({"id": "E091", "msg": str(e).strip("'")}, separators=(",", ":")))
        else:
            eprint(str(e))
        return 1
    if agent_on(args):
        print(json.dumps(result, separators=(",", ":")))
    else:
        print(f"{result['symbol']}:")
        for group in ("direct", "transitive", "affected_tests"):
            for q in result[group]:
                print(f"  {group}: {q}")
    return 0


def cmd_slice(args):
    store = _store_for(args.target or ".")
    try:
        sys.stdout.write(store.slice(args.symbol))
    except KeyError as e:
        if agent_on(args):
            print(json.dumps({"id": "E091", "msg": str(e).strip("'")}, separators=(",", ":")))
        else:
            eprint(f"error: {e}")
        return 1
    return 0


def cmd_patch(args):
    agent = agent_on(args)
    if getattr(args, "from_file", None) and args.from_file != "-":
        with open(args.from_file, encoding="utf-8") as fh:
            new_src = fh.read()
    else:
        new_src = sys.stdin.read()
    store = _store_for(args.target or ".")
    verify = getattr(args, "verify", False)
    try:
        new_hash = store.patch(args.symbol, new_src,
                               expect_hash=getattr(args, "expect_hash", None),
                               write=not verify)
        if verify:
            # Check the patched program in memory first; the file on
            # disk is only written when Tier-0 is clean, so a bad edit
            # costs one NDJSON diagnosis and zero corruption.
            from .types import prepare_program
            item = store.resolve(args.symbol)
            updated = store.files[item.abspath]
            try:
                fast = parse_source_dialect(updated, item.module, item.file)
            except (LexError, ParseError) as e:
                if agent:
                    print(json.dumps({"id": e.code, "loc": f"{item.file}:{e.span.line}:{e.span.col}",
                                      "msg": e.msg}, separators=(",", ":")))
                else:
                    eprint(f"{item.file}:{e.span.line}:{e.span.col}: {e.code} {e.msg}")
                return 1
            _prog, _chk = prepare_program({item.module: fast})
            vdiags = _chk.check_program()
            if vdiags:
                emit_diags(vdiags, {item.module: item.file}, agent)
                return 1
            with open(item.abspath, "w", encoding="utf-8") as fh:
                fh.write(updated)
    except KeyError as e:
        if agent:
            print(json.dumps({"id": "E090", "msg": str(e).strip("'")}, separators=(",", ":")))
        else:
            eprint(f"error: {e}")
        return 1
    except (LexError, ParseError) as e:
        if agent:
            print(json.dumps({"id": e.code, "msg": e.msg}, separators=(",", ":")))
        else:
            eprint(f"error: {e.code} {e.msg}")
        return 1
    if agent:
        print(json.dumps({"patched": args.symbol, "hash": new_hash},
                         separators=(",", ":")))
    else:
        print(f"patched {args.symbol} -> {new_hash}")
    return 0


def cmd_bindgen(args):
    agent = agent_on(args)
    path = args.header
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            text = fh.read()
    except OSError as e:
        eprint(f"error: bindgen: cannot read {path}: {e}")
        return 1
    from .bindgen import bindgen_header
    out = bindgen_header(text, os.path.basename(path))
    dest = getattr(args, "out", None)
    if dest:
        with open(dest, "w", encoding="utf-8") as fh:
            fh.write(out)
        print(f"wrote {dest} (rift bindgen)")
    else:
        sys.stdout.write(out)
    return 0


def cmd_build(args):
    agent = agent_on(args)
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 1
    loaded = _check_gate(loaded, agent)
    if loaded is None:
        return 1
    prog, checker, files, root, diags, filemap = loaded
    stem = os.path.splitext(os.path.basename(files[0][0]))[0] if files else "app"
    out = getattr(args, "out", None) or stem
    if getattr(args, "zipapp", False) or getattr(args, "lib", False):
        sources = [[d, m, s] for (d, m, _ap, s) in files]
        with open(out, "wb") as fh:
            fh.write(build_zipapp_bytes(sources))
        os.chmod(out, 0o755)
        print(f"built {out} (self-contained rift executable, zipapp)")
        return 0
    from .cgen import CodegenError, compile_c, generate_c
    threaded = bool(getattr(args, "threaded", False))
    link_args = _link_args(args)
    if getattr(args, "wasm", False) and threaded:
        return _e095(agent, "threaded par not supported on wasm32-wasi")
    if getattr(args, "wasm", False) and link_args:
        return _e095(agent, "--link-obj/--link are native-only "
                           "(not supported for --wasm)")
    fns, _hit, _keys, bundle_key = lower_cached(prog, checker, root, files)
    entry = find_main(prog, files[0][1] if files else None)
    if entry is None:
        eprint("error: no fn main() found (native/wasm builds need an entry point)")
        return 1
    release = bool(getattr(args, "release", False))
    proven, total_fns = set(), set()
    total_syms = {q for q, s in prog.fns.items()
                  if s.decl is not None
                  and any(a.name == "total" for a in s.decl.attrs)}
    marked = total_syms | {q for q, s in prog.fns.items()
                           if s.decl is not None
                           and any(a.name == "verify" for a in s.decl.attrs)}
    if marked:
        from .prove import proven_results
        for r in proven_results(prog):
            if r["status"] == "proved" and r["symbol"] in marked:
                proven.add(r["symbol"])
            if r.get("total") == "proved":
                total_fns.add(r["symbol"])
            elif r["symbol"] in total_syms and r.get("total") in ("refuted", "failed"):
                msg = (f"@total termination not proved for {r['symbol']} "
                       f"({r.get('total')}); fix the variant or remove @total")
                if agent:
                    print(json.dumps({"id": "E221", "sym": r["symbol"], "msg": msg},
                                     separators=(",", ":")))
                else:
                    eprint(f"error: E221 {msg}")
                return 1
        if not proven and not total_fns and release:
            eprint("note: --release: no Tier-2 proofs available; "
                   "metering elided, arithmetic checks kept")
    try:
        csrc = generate_c(prog, fns, entry, threaded=threaded, release=release,
                          proven=proven, total_fns=total_fns)
    except CodegenError as e:
        if agent:
            print(json.dumps({"id": "E300", "msg": str(e)}, separators=(",", ":")))
        else:
            eprint(f"error: {e}")
        return 1
    if getattr(args, "emit_c", False):
        c_out = out if out.endswith(".c") else out + ".c"
        with open(c_out, "w", encoding="utf-8") as fh:
            fh.write(csrc)
        print(f"built {c_out} (C source via RIR -> C)")
        return 0
    try:
        if getattr(args, "wasm", False):
            wasm_out = out if out.endswith(".wasm") else out + ".wasm"
            compile_c(csrc, wasm_out, "wasi", release=release)
            manifest = {"component": "rift/v0.1", "target": "wasm32-wasi",
                        "entry": entry, "symbols": sorted(fns.keys())}
            with open(wasm_out + ".json", "w", encoding="utf-8") as fh:
                json.dump(manifest, fh, separators=(",", ":"))
            print(f"built {wasm_out} (WASI module, entry {entry})")
            return 0
        compile_c(csrc, out, "native", link_args=link_args, threaded=threaded,
                  release=release)
        os.chmod(out, 0o755)
        print(f"built {out} (native binary via RIR -> C -> gcc"
              f"{', release profile' if release else ''})")
        return 0
    except CodegenError as e:
        if agent:
            print(json.dumps({"id": "E300", "msg": str(e)}, separators=(",", ":")))
        else:
            eprint(f"error: {e}")
        return 1


def build_zipapp_bytes(sources) -> bytes:
    import rift as rift_pkg
    pkg_dir = os.path.dirname(rift_pkg.__file__)
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as zf:
        for fn in sorted(os.listdir(pkg_dir)):
            if fn.endswith(".py"):
                zf.write(os.path.join(pkg_dir, fn), f"rift/{fn}")
        zf.writestr("_bundle.py", "SOURCES = " + repr(sources) + "\n")
        zf.writestr("__main__.py",
                    "from rift.cli import main\nraise SystemExit(main())\n")
    return b"#!/usr/bin/env python3\n" + buf.getvalue()


def cmd_eval(args):
    agent = agent_on(args)
    src = " ".join(args.source) if isinstance(args.source, list) else args.source
    program = src
    if "fn " not in src and "test " not in src:
        program = f"fn main() !IO:\n  print({src})\n"
    # evaluate through a virtual file
    tmp_files = [("eval.rf", "eval", None, program)]
    saved = BUNDLED_SOURCES
    try:
        globals()["BUNDLED_SOURCES"] = tmp_files
        loaded = _load_or_report(None, agent)
    finally:
        globals()["BUNDLED_SOURCES"] = saved
    if loaded is None:
        return 1
    if _check_gate(loaded, agent) is None:
        return 1
    prog, checker, files, root, diags, filemap = loaded
    ctx = make_ctx(fuel=10_000_000, sandbox=True, fs_root=os.getcwd())
    return run_main(prog, checker, files, None, args, ctx, agent)


def cmd_spec(args):
    from .spec_text import SPEC_COMPACT
    print(SPEC_COMPACT)
    return 0


def cmd_mcp(args):
    from .mcp import build_tools, public_tools, serve_stdio
    agent = agent_on(args)
    loaded = _load_or_report(args.target, agent)
    if loaded is None:
        return 1
    prog, checker, files, root, diags, filemap = loaded
    if diags:
        emit_diags(diags, filemap, agent)
        return 1
    if getattr(args, "schema", False):
        print(json.dumps({"tools": public_tools(build_tools(prog))},
                         indent=2, ensure_ascii=False))
        return 0
    fns, _h, _k, _b = lower_cached(prog, checker, root, files)
    from .interp import Machine

    def call_fn(symbol, arg_values):
        sig = prog.fns.get(symbol)
        effs = sig.effects if sig else set()
        ctx = Ctx(fuel=10_000_000, deterministic=True, fs_root=os.getcwd(),
                  net_allowed=("Net" in effs), seed=0)
        machine = Machine(prog, fns, ctx, enforce_contracts=True)
        return machine.call_checked(symbol, arg_values)

    return serve_stdio(prog, call_fn)


def cmd_daemon(args):
    from .devmcp import serve_daemon
    return serve_daemon(args.socket, args.target or ".")


def cmd_dev_mcp(args):
    from .devmcp import serve_dev_stdio
    return serve_dev_stdio(args.target or ".")


def cmd_migrate(args):
    from .migrate import migrate_source
    to_v = getattr(args, "to", None) or "0.2.0"
    changed_files = 0
    total = 0
    for display, module, abspath, src in discover_files(args.target or "."):
        new_src, n = migrate_source(src, to_v)
        if n and abspath:
            total += n
            changed_files += 1
            if getattr(args, "apply", False):
                with open(abspath, "w", encoding="utf-8") as fh:
                    fh.write(new_src)
    print(f"migrate to {to_v}: {total} replacement(s) in {changed_files} file(s)"
          + ("" if getattr(args, "apply", False) else " (dry run; pass --apply)"))
    return 0


def cmd_import_py(args):
    from .migrate import import_py
    with open(args.file, encoding="utf-8") as fh:
        out = import_py(fh.read())
    if getattr(args, "out", None):
        with open(args.out, "w", encoding="utf-8") as fh:
            fh.write(out)
        print(f"wrote {args.out}")
    else:
        sys.stdout.write(out)
    return 0


def cmd_import_ts(args):
    from .migrate import import_ts
    with open(args.file, encoding="utf-8") as fh:
        out = import_ts(fh.read())
    if getattr(args, "out", None):
        with open(args.out, "w", encoding="utf-8") as fh:
            fh.write(out)
        print(f"wrote {args.out}")
    else:
        sys.stdout.write(out)
    return 0


# ------------------------------------------------------------------ parser
SAFE_FIX_CODES = {"E201"}


def safe_fix_insertions(diags):
    """(byte_offset, diag_index, text) for semantics-preserving fixes
    the checker can guarantee are pure insertions. E201 (missing
    effect tag) is the only auto-appliable code: its fix is defined
    by the checker as an insertion at the signature's effect span."""
    out = []
    for idx, d in enumerate(diags or []):
        if getattr(d, "id", None) in SAFE_FIX_CODES and getattr(d, "fix_ins", None) \
                and getattr(d, "fix_at", None) is not None:
            out.append((d.fix_at, idx, d.fix_ins))
    return out


def apply_safe_fixes(src, diags):
    """Apply safe insertions (descending offset) + canonical fmt.
    Returns (new_source, insertions_applied). Dialect-accented
    source (unparseable as-is) is normalized first and re-checked
    so insertion offsets stay valid."""
    try:
        parse_source(src, "main", "fix.rf")
    except Exception:
        src = normalize_source(src, full=True)
        try:
            from .types import prepare_program as _pp
            _fast = parse_source(src, "main", "fix.rf")
            _prog, _chk = _pp({"main": _fast})
            diags = _chk.check_program()
        except Exception:
            pass
    ins = safe_fix_insertions(diags)
    if not ins:
        return src, 0
    b = src.encode("utf-8")
    for off, _idx, text in sorted(ins, key=lambda x: (x[0], x[1]), reverse=True):
        if 0 <= off <= len(b):
            b = b[:off] + text.encode("utf-8") + b[off:]
    new = b.decode("utf-8")
    try:
        new = format_source(new)
    except Exception:
        pass
    return new, len(ins)


def _group_diags_by_file(diags, filemap):
    by_display = {}
    for d in diags or []:
        mod = d.sym.split("::")[0] if "::" in getattr(d, "sym", "") else ""
        disp = (filemap or {}).get(mod, "main.rf")
        by_display.setdefault(disp, []).append(d)
    return by_display


def build_parser():
    p = argparse.ArgumentParser(prog="rift", description="RIFT programming language CLI")
    p.add_argument("--agent", action="store_true",
                   help="NDJSON agent diagnostics (or set RIFT_AGENT=1)")
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--agent", action="store_true")
    common.add_argument("--lock-spec", action="store_true")
    sub = p.add_subparsers(dest="cmd")

    sp = sub.add_parser("init", parents=[common]); sp.add_argument("dir", nargs="?"); sp.set_defaults(fn=cmd_init)
    sp = sub.add_parser("check", parents=[common]); sp.add_argument("target", nargs="?"); sp.add_argument("--prove", action="store_true"); sp.add_argument("--emit-smt", action="store_true"); sp.add_argument("--fix", action="store_true", help="apply safe checker fixes (E201 effect tags) + fmt, then re-check"); sp.add_argument("--dry-run", action="store_true", help="with --fix: report would-change files without writing"); sp.set_defaults(fn=cmd_check)
    for name, fn in (("run", cmd_run), ("sandbox", cmd_sandbox)):
        sp = sub.add_parser(name, parents=[common])
        sp.add_argument("target", nargs="?")
        sp.add_argument("--native", action="store_true",
                        help="compile RIR to a native binary (gcc) and run it")
        sp.add_argument("--threaded", action="store_true",
                        help="run natively with real pthreads for par (implies --native; "
                             "opts out of deterministic replay)")
        sp.add_argument("--link-obj", action="append", default=[],
                        help="link a native object file into the binary (repeatable)")
        sp.add_argument("--link", action="append", default=[],
                        help="link a native library by name, e.g. --link sqlite3 (repeatable)")
        sp.add_argument("--fuel"); sp.add_argument("--mem")
        sp.add_argument("--allow", action="append", default=[])
        sp.add_argument("--seed", type=int, default=0)
        sp.add_argument("--blame", action="store_true",
                        help="attach the causal blame slice (last 16 branch/store/call events) to failure reports")
        sp.set_defaults(fn=fn)
    sp = sub.add_parser("record", parents=[common])
    sp.add_argument("target", nargs="?"); sp.add_argument("--out", default="trace.rlog")
    sp.add_argument("--fuel"); sp.add_argument("--mem"); sp.add_argument("--seed", type=int, default=0)
    sp.add_argument("--threaded", action="store_true",
                    help="rejected with E095: recording is sequential by design")
    sp.set_defaults(fn=cmd_record)
    sp = sub.add_parser("replay", parents=[common])
    sp.add_argument("target", nargs="?"); sp.add_argument("--trace", default="trace.rlog")
    sp.add_argument("--fuel"); sp.add_argument("--mem"); sp.add_argument("--seed", type=int, default=0)
    sp.add_argument("--threaded", action="store_true",
                    help="rejected with E095: replay is sequential by design")
    sp.set_defaults(fn=cmd_replay)
    sp = sub.add_parser("test", parents=[common])
    sp.add_argument("target", nargs="?"); sp.add_argument("filter", nargs="?")
    sp.add_argument("--fuel"); sp.add_argument("--iterations", type=int, default=200)
    sp.add_argument("--blame", action="store_true",
                    help="attach the causal blame slice to failure records")
    sp.set_defaults(fn=cmd_test)
    sp = sub.add_parser("equiv", parents=[common]); sp.add_argument("target", nargs="?"); sp.add_argument("old", nargs="?"); sp.add_argument("new", nargs="?"); sp.add_argument("--all", action="store_true", help="verify every @equiv pair in the program"); sp.add_argument("--prove", action="store_true", help="Tier-2 Z3 proof first (fuzz fallback)"); sp.add_argument("--fuel"); sp.add_argument("--iterations", type=int, default=200); sp.add_argument("--seed", type=int, default=0); sp.set_defaults(fn=cmd_equiv)
    sp = sub.add_parser("build", parents=[common])
    sp.add_argument("target", nargs="?"); sp.add_argument("-o", "--out")
    sp.add_argument("--release", action="store_true", help="release profile: -O3, no fuel/depth metering; Tier-2-proved fns also skip overflow/div checks"); sp.add_argument("--wasm", action="store_true")
    sp.add_argument("--emit-c", action="store_true",
                    help="write the generated C source (out.c) instead of compiling")
    sp.add_argument("--zipapp", action="store_true")
    sp.add_argument("--lib", action="store_true")
    sp.add_argument("--threaded", action="store_true",
                    help="lower par to real pthreads (native only; conflicts with --wasm)")
    sp.add_argument("--link-obj", action="append", default=[],
                    help="link a native object file into the binary (repeatable)")
    sp.add_argument("--link", action="append", default=[],
                    help="link a native library by name, e.g. --link sqlite3 (repeatable)")
    sp.set_defaults(fn=cmd_build)
    sp = sub.add_parser("fmt", parents=[common])
    sp.add_argument("files", nargs="*"); sp.add_argument("--check", action="store_true")
    sp.add_argument("--stdout", action="store_true")
    sp.set_defaults(fn=cmd_fmt)
    sp = sub.add_parser("map", parents=[common]); sp.add_argument("target", nargs="?")
    sp.add_argument("--level", choices=["full", "modules"], default="full")
    sp.add_argument("--module"); sp.add_argument("--query")
    sp.set_defaults(fn=cmd_map)
    sp = sub.add_parser("impact", parents=[common]); sp.add_argument("symbol"); sp.add_argument("target", nargs="?"); sp.set_defaults(fn=cmd_impact)
    sp = sub.add_parser("slice", parents=[common]); sp.add_argument("symbol"); sp.add_argument("target", nargs="?"); sp.set_defaults(fn=cmd_slice)
    sp = sub.add_parser("patch", parents=[common])
    sp.add_argument("symbol"); sp.add_argument("target", nargs="?")
    sp.add_argument("--expect-hash"); sp.add_argument("--from", dest="from_file")
    sp.add_argument("--verify", action="store_true",
                    help="Tier-0 check the patched program before writing (NDJSON diag + exit 1, file untouched, on error)")
    sp.set_defaults(fn=cmd_patch)
    sp = sub.add_parser("tools", parents=[common]); sp.add_argument("target", nargs="?"); sp.add_argument("--format", default="mcp", choices=["mcp", "openai", "anthropic", "jsonschema"], help="export @tool fns for an agent SDK"); sp.set_defaults(fn=cmd_tools)
    sp = sub.add_parser("mutate", parents=[common]); sp.add_argument("symbol", nargs="?"); sp.add_argument("target", nargs="?"); sp.add_argument("--max-mutants", type=int, default=20); sp.set_defaults(fn=cmd_mutate)
    sp = sub.add_parser("bindgen", parents=[common])
    sp.add_argument("header"); sp.add_argument("-o", "--out")
    sp.set_defaults(fn=cmd_bindgen)
    sp = sub.add_parser("mcp", parents=[common]); sp.add_argument("target", nargs="?"); sp.add_argument("--schema", action="store_true"); sp.set_defaults(fn=cmd_mcp)
    sp = sub.add_parser("dev-mcp", parents=[common]); sp.add_argument("target", nargs="?"); sp.set_defaults(fn=cmd_dev_mcp)
    sp = sub.add_parser("daemon", parents=[common]); sp.add_argument("socket"); sp.add_argument("target", nargs="?"); sp.set_defaults(fn=cmd_daemon)
    sp = sub.add_parser("spec", parents=[common]); sp.add_argument("--compact", action="store_true"); sp.set_defaults(fn=cmd_spec)
    sp = sub.add_parser("eval", parents=[common]); sp.add_argument("source", nargs="+"); sp.set_defaults(fn=cmd_eval)
    sp = sub.add_parser("migrate", parents=[common]); sp.add_argument("target", nargs="?"); sp.add_argument("--to"); sp.add_argument("--apply", action="store_true"); sp.set_defaults(fn=cmd_migrate)
    sp = sub.add_parser("import-py", parents=[common]); sp.add_argument("file"); sp.add_argument("-o", "--out"); sp.set_defaults(fn=cmd_import_py)
    sp = sub.add_parser("import-ts", parents=[common]); sp.add_argument("file"); sp.add_argument("-o", "--out"); sp.set_defaults(fn=cmd_import_ts)
    return p


def main(argv=None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if getattr(args, "lock_spec", False):
        os.environ["RIFT_LOCK_SPEC"] = "1"
    if not getattr(args, "cmd", None):
        if BUNDLED_SOURCES and all(len(e) == 3 for e in BUNDLED_SOURCES):
            # a built app with no arguments runs its bundled main()
            ns = argparse.Namespace(agent=False, target=None, fuel=None,
                                    mem=None, allow=[], seed=0)
            return cmd_run(ns, sandbox=False)
        parser.print_help()
        return 2
    try:
        return args.fn(args)
    except BrokenPipeError:
        return 0
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    raise SystemExit(main())


def main_entry():
    raise SystemExit(main())
