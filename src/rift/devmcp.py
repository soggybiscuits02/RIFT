"""rift dev-mcp: coding tools (map/slice/patch/check/test) served over
MCP stdio so any agent harness (Claude Code, Cursor, Devin, ...) can
operate on RIFT symbols instead of raw text edits.  Patch defaults to
verify-first semantics: the patched program is Tier-0 checked in
memory and only written when clean.
"""
from __future__ import annotations

import contextlib
import io
import json
import os
import types as _types

from .mcp import serve_stdio


def dev_tools():
    s = {"type": "string"}
    return [
        {"name": "rift_map",
         "description": "Symbol map of a RIFT project. level='modules' returns one count line per module (O(modules) discovery); module=/query= scope the full listing. Default full listing is ~10x smaller than reading files.",
         "inputSchema": {"type": "object", "properties": {
             "target": {**s, "description": "Project file or directory (default: server cwd)"},
             "level": {"type": "string", "enum": ["full", "modules"], "default": "full"},
             "module": s, "query": s},
             "required": []}},
        {"name": "rift_impact",
         "description": "Call-graph impact of a symbol: direct callers, transitive dependents, and affected test/prop/verify symbols. Lets an agent editing one fn know what else must be checked without reading caller files.",
         "inputSchema": {"type": "object", "properties": {
             "symbol": s, "target": s},
             "required": ["symbol"]}},
        {"name": "rift_slice",
         "description": "Source text of one symbol (fn/type) by name or qualified name.",
         "inputSchema": {"type": "object", "properties": {
             "symbol": {**s, "description": "Symbol name, e.g. 'add' or 'mod::add'"},
             "target": s},
             "required": ["symbol"]}},
        {"name": "rift_patch",
         "description": "Replace one symbol's source. verify_mode: 'check' (Tier-0 in memory, write only when clean), 'test' (check + write + run tests in the same call), 'prove' (check + write + Tier-2 @verify obligations), 'none' (blind write). On failure with include_slice=true the response carries the symbol's current slice, saving a round-trip.",
         "inputSchema": {"type": "object", "properties": {
             "symbol": s,
             "replacement": {**s, "description": "Full replacement source text for the symbol"},
             "verify": {"type": "boolean", "default": True, "description": "Legacy: true->verify_mode=check"},
             "verify_mode": {"type": "string", "enum": ["check", "test", "prove", "none"], "default": "check"},
             "include_slice": {"type": "boolean", "default": False},
             "auto_fix": {"type": "boolean", "default": False, "description": "Apply safe checker fixes (E201 effect tags) to the replacement before verifying; write only if the fixed text checks clean"},
             "expect_hash": {**s, "description": "Optional stale-edit guard (E090 on mismatch)"},
             "lock_spec": {"type": "boolean", "default": False},
             "target": s},
             "required": ["symbol", "replacement"]}},
        {"name": "rift_tx",
         "description": "Atomic multi-symbol transaction: apply every {symbol, replacement, expect_hash?} patch in memory, verify the WHOLE program (Tier-0 check of all modules together, so signature changes + caller updates land or fail as one), then write all touched files only when verification passes. verify_mode: 'check' (default), 'test' (check + run test/prop/verify suites in memory before writing), 'prove' (check + Tier-2 obligations of patched symbols), 'none' (blind write). lock_spec=true refuses patches that change locked req/ens/@total/@verify/@equiv headers (E092). On any failure nothing is written and the store rolls back: {ok:false, rolled_back:true, diagnostics:[...]}.",
         "inputSchema": {"type": "object", "properties": {
             "patches": {"type": "array", "items": {"type": "object", "properties": {
                 "symbol": s,
                 "replacement": {**s, "description": "Full replacement source text for the symbol"},
                 "expect_hash": s}, "required": ["symbol", "replacement"]}},
             "verify_mode": {"type": "string", "enum": ["check", "test", "prove", "none"], "default": "check"},
             "lock_spec": {"type": "boolean", "default": False},
             "filter": s,
             "target": s},
             "required": ["patches"]}},
        {"name": "rift_equiv",
         "description": "Differential equivalence of two fns: Tier-1 fuzz (identical inputs to fresh identical machines; greedy-shrunk counterexample on divergence) plus optional Tier-2 Z3 prove (prove=true runs it first; a refuted counterexample must reproduce under the interpreter). Returns {ok, old, new, status: proved|equivalent|divergent|refuted|error, tier2, iterations, skipped, counterexample, old_outcome, new_outcome}.",
         "inputSchema": {"type": "object", "properties": {
             "old": s, "new": s,
             "prove": {"type": "boolean", "default": False},
             "iterations": {"type": "integer", "default": 200},
             "seed": {"type": "integer", "default": 0},
             "target": s},
             "required": ["old", "new"]}},
        {"name": "rift_check",
         "description": "Parse + Tier-0 check; returns NDJSON-shaped diagnostics. With auto_fix=true, applies safe checker fixes (E201 effect tags) + fmt, writes, and re-checks (applied count + remaining diagnostics in the result). With include_slice=true and symbol set, failures include that symbol's slice.",
         "inputSchema": {"type": "object", "properties": {
             "target": s, "symbol": s,
             "auto_fix": {"type": "boolean", "default": False},
             "include_slice": {"type": "boolean", "default": False},
             "lock_spec": {"type": "boolean", "default": False}},
             "required": []}},
        {"name": "rift_mutate",
         "description": "Mutation-test one symbol: generates operator/int-literal mutants of its AST, runs the program tests/props (plus the fn's own contracts as oracle) against each, and returns only surviving mutants (boundaries tests miss).",
         "inputSchema": {"type": "object", "properties": {
             "symbol": s, "target": s,
             "max_mutants": {"type": "integer", "default": 20}},
             "required": ["symbol"]}},
        {"name": "rift_test",
         "description": "Run test/prop/verify suites; returns summary + failures (with schedules for races).",
         "inputSchema": {"type": "object", "properties": {
             "target": s,
             "filter": s,
             "blame": {"type": "boolean", "default": False}},
             "required": []}},
    ]


class DevMcp:
    def __init__(self, default_target="."):
        self.default_target = default_target or "."
        self._store_cache = {}

    # ------------------------------------------------------------ helpers
    def _stat_fp(self, target):
        """Cheap freshness fingerprint: (abspath, inode, mtime_ns, size)
        per .rf file. Catches edits made outside the daemon (editors,
        other agents, our own patches) without reading file contents.
        Returns None for bundled/nonexistent targets (content path)."""
        from .cli import discover_files
        try:
            files = discover_files(target)
        except Exception:
            return None
        out = []
        for _disp, _mod, ab, _src in files:
            if ab is None:
                return None
            try:
                st = os.stat(ab)
            except OSError:
                return None
            out.append((ab, st.st_ino, st.st_mtime_ns, st.st_size))
        return tuple(out)

    def _content_fp(self, target):
        import hashlib
        from .cli import discover_files
        return tuple((ab, hashlib.blake2b(src.encode("utf-8"),
                                           digest_size=16).digest())
                     for _disp, _mod, ab, src in discover_files(target))

    def _store(self, target):
        # Cache the indexed store per target. Fast path: stat
        # fingerprint unchanged -> serve cache. If stat changed,
        # re-hash contents (BLAKE2b): identical content (touch/cp)
        # refreshes stat only; different content rebuilds the index.
        from .cli import _store_for
        target = target or self.default_target
        hit = self._store_cache.get(target)
        if hit is not None:
            stat_fp, content_fp, store = hit
            cur_stat = self._stat_fp(target)
            if cur_stat is not None and cur_stat == stat_fp:
                return store
            cur_content = self._content_fp(target)
            if cur_content == content_fp:
                self._store_cache[target] = (cur_stat, content_fp, store)
                return store
        store = _store_for(target)
        self._store_cache[target] = (self._stat_fp(target),
                                     self._content_fp(target), store)
        return store

    def _maybe_slice(self, payload, symbol, target):
        if symbol:
            try:
                payload["slice"] = self._store(target).slice(symbol)
            except Exception:
                pass
        return payload

    def _target(self, args):
        return args.get("target") or self.default_target

    # ------------------------------------------------------------ tools
    def call(self, name, arguments):
        handler = {
            "rift_map": self._map,
            "rift_impact": self._impact,
            "rift_slice": self._slice,
            "rift_patch": self._patch,
            "rift_tx": self._tx,
            "rift_equiv": self._equiv,
            "rift_check": self._check,
            "rift_mutate": self._mutate,
            "rift_test": self._test,
        }.get(name)
        if handler is None:
            return {"ok": False, "error": f"unknown tool '{name}'"}
        return handler(arguments or {})

    def _map(self, args):
        store = self._store(self._target(args))
        return "\n".join(store.map_lines(
            module=args.get("module"), query=args.get("query"),
            level=args.get("level", "full")))

    def _impact(self, args):
        try:
            return compute_impact(self._target(args), args.get("symbol", ""))
        except KeyError as e:
            return {"ok": False, "id": "E091", "msg": str(e).strip("'")}

    def _slice(self, args):
        store = self._store(self._target(args))
        try:
            return store.slice(args.get("symbol", ""))
        except KeyError as e:
            return {"ok": False, "id": "E091", "msg": str(e).strip("'")}

    def _spec_lock_block(self, args):
        from .cli import (load_program, parse_source, parse_source_dialect, _spec_lock_diags,
                          _spec_header_hash, _read_spec_lock, _target_dir)
        target = self._target(args)
        symbol = args.get("symbol", "")
        replacement = args.get("replacement", "")
        store = self._store(target)
        item = store.resolve(symbol)
        if item is None:
            return None
        dirpath = _target_dir(target)
        try:
            prog, checker, files, root, diags, filemap = load_program(target)
        except Exception:
            return None
        sds = _spec_lock_diags(prog, dirpath)
        if sds:
            d = sds[0]
            f = filemap.get(d.sym.split("::")[0], "")
            loc = f"{f}:{d.span.line}:{d.span.col}"
            return {"ok": False, "diagnostics": [{"id": "E092", "msg": d.msg, "loc": loc}]}
        try:
            fast = parse_source_dialect(replacement, item.module, item.file)
        except Exception:
            return None
        locked = _read_spec_lock(dirpath)
        for decl in fast.items:
            if getattr(decl, "name", None) == item.name and hasattr(decl, "reqs"):
                old = locked.get(item.symbol)
                if old is not None and old != _spec_header_hash(decl):
                    return {"ok": False, "diagnostics": [{"id": "E092", "msg": f"spec_locked: replacing '{item.symbol}' would change its locked spec header", "loc": f"{item.file}:{decl.span.line}:{decl.span.col}"}]}
        return None

    def _patch(self, args):
        if args.get("lock_spec"):
            blocked = self._spec_lock_block(args)
            if blocked is not None:
                return blocked
        from .cli import emit_diags
        from .lexer import LexError
        from .dialect import parse_source_dialect
        from .parser import ParseError, parse_source
        from .types import prepare_program
        target = self._target(args)
        store = self._store(target)
        symbol = args.get("symbol", "")
        replacement = args.get("replacement", "")
        mode = args.get("verify_mode") or ("check" if args.get("verify", True) else "none")
        if mode not in ("check", "test", "prove", "none"):
            return {"ok": False, "error": f"bad verify_mode '{mode}'"}
        include_slice = bool(args.get("include_slice"))
        verify = mode != "none"
        auto_fixed = 0

        def fail(payload):
            if include_slice:
                self._maybe_slice(payload, symbol, target)
            return payload

        try:
            item = store.resolve(symbol)
        except KeyError as e:
            return fail({"ok": False, "id": "E090", "msg": str(e).strip("'")})
        # store.patch re-indexes in memory even when write=False; snapshot
        # so a rejected verify can roll the cached store back to disk state.
        saved_files = dict(store.files) if verify else None
        saved_items = dict(store.items) if verify else None

        def rollback():
            if saved_files is not None:
                store.files.clear()
                store.files.update(saved_files)
                store.items.clear()
                store.items.update(saved_items)

        try:
            new_hash = store.patch(symbol, replacement,
                                   expect_hash=args.get("expect_hash"),
                                   write=not verify)
        except KeyError as e:
            return fail({"ok": False, "id": "E090", "msg": str(e).strip("'")})
        except (LexError, ParseError) as e:
            return fail({"ok": False, "diagnostics": [
                {"id": e.code, "msg": e.msg,
                 "loc": f"{item.file}:{e.span.line}:{e.span.col}"}]})
        if verify:
            updated = store.files[item.abspath]
            try:
                fast = parse_source_dialect(updated, item.module, item.file)
            except (LexError, ParseError) as e:
                rollback()
                return fail({"ok": False, "diagnostics": [
                    {"id": e.code, "msg": e.msg,
                     "loc": f"{item.file}:{e.span.line}:{e.span.col}"}]})
            _prog, _chk = prepare_program({item.module: fast})
            vdiags = _chk.check_program()
            if vdiags and args.get("auto_fix"):
                from .cli import apply_safe_fixes
                fixed_src, nfix = apply_safe_fixes(updated, vdiags)
                if nfix:
                    try:
                        ffast = parse_source_dialect(fixed_src, item.module, item.file)
                        _fp, _fc = prepare_program({item.module: ffast})
                        fdiags = _fc.check_program()
                    except (LexError, ParseError) as e:
                        fdiags = [e]
                    if not fdiags:
                        updated = fixed_src
                        auto_fixed = nfix
                        vdiags = []
            if vdiags:
                buf = io.StringIO()
                with contextlib.redirect_stdout(buf):
                    emit_diags(vdiags, {item.module: item.file}, True)
                diags = [json.loads(x) for x in buf.getvalue().splitlines() if x.strip()]
                rollback()
                return fail({"ok": False, "patched": symbol, "diagnostics": diags})
            with open(item.abspath, "w", encoding="utf-8") as fh:
                fh.write(updated)
            if auto_fixed:
                # auto_fix changed the written text beyond the
                # spliced replacement; re-index so the cached
                # store reflects the post-fix signatures instead
                # of serving the pre-fix in-memory splice.
                store.index_file(item.module, item.file, item.abspath, updated)
        result = {"ok": True, "patched": symbol, "hash": new_hash, "diagnostics": []}
        if auto_fixed:
            result["auto_fixed"] = auto_fixed
        if mode == "test":
            t = self._test({"target": target, "filter": args.get("filter")})
            result["applied"] = True
            result["test"] = t
            if not t.get("ok", False):
                result["ok"] = False
                return fail(result)
        elif mode == "prove":
            result["applied"] = True
            result["prove"] = self._prove_symbol(item, target)
            if result["prove"].get("status") not in ("proved", "skipped"):
                result["ok"] = False
                return fail(result)
        return result

    def _prove_symbol(self, item, target):
        from .cli import load_program
        from .prove import prove_program
        qname = f"{item.module}::{item.name}"
        try:
            loaded = load_program(target)
            prog = loaded[0]
        except Exception as e:
            return {"status": "unknown", "error": str(e), "detail": []}
        for entry in prove_program(prog, only_marked=True):
            if entry["symbol"] == qname:
                detail = []
                for ob in entry.get("detail", []):
                    if ob["status"] == "refuted":
                        d = {"id": "E221" if ob.get("kind") == "termination" else "E230",
                             "kind": ob["kind"], "line": ob.get("line"),
                             "msg": ob["msg"],
                             "counterexample": ob.get("counterexample") or {}}
                        if ob.get("fix"):
                            d["fix"] = ob["fix"]
                        detail.append(d)
                    elif ob["status"] == "unknown":
                        detail.append({"id": "E232", "kind": ob["kind"],
                                       "line": ob.get("line"), "msg": ob["msg"]})
                return {"status": entry["status"],
                        "obligations": entry["obligations"],
                        "unsupported": entry["unsupported"], "detail": detail}
        return {"status": "skipped",
                "note": f"{qname} has no @verify; nothing to prove"}


    def _check(self, args):
        if args.get("lock_spec"):
            return self._check_with_lock(args)
        if args.get("auto_fix"):
            return self._check_auto_fix(args)
        from .cli import load_program
        from .lexer import LexError
        from .parser import ParseError
        target = self._target(args)
        try:
            loaded = load_program(target)
        except Exception as e:  # LoadFailure carries (file, code, line, col, msg) tuples
            rows = getattr(e, "rows", None) or getattr(e, "args", [()])
            diags = []
            for row in rows if isinstance(rows, (list, tuple)) else []:
                if isinstance(row, (list, tuple)) and len(row) >= 5:
                    diags.append({"id": row[1],
                                  "loc": f"{row[0]}:{row[2]}:{row[3]}", "msg": row[4]})
            payload = {"ok": False,
                       "diagnostics": diags or [{"id": "E000", "msg": str(e)}]}
            if args.get("include_slice") and args.get("symbol"):
                self._maybe_slice(payload, args.get("symbol"), target)
            return payload
        _prog, _chk, _files, _root, diags, filemap = loaded
        out = []
        for d in diags:
            try:
                out.append(d.to_agent(filemap.get(getattr(d, "sym", "").split("::")[0], "")
                                      if filemap else ""))
            except Exception:
                out.append({"id": getattr(d, "id", "E000"), "msg": getattr(d, "msg", str(d))})
        payload = {"ok": not diags, "diagnostics": out}
        if diags and args.get("include_slice") and args.get("symbol"):
            self._maybe_slice(payload, args.get("symbol"), target)
        return payload

    def _check_with_lock(self, args):
        from .cli import load_program, emit_diags, _spec_lock_diags, _target_dir
        target = self._target(args)
        clean = {k: v for k, v in args.items() if k != "lock_spec"}
        result = self._check(clean)
        try:
            prog, checker, files, root, diags, filemap = load_program(target)
        except Exception:
            return result
        sds = _spec_lock_diags(prog, _target_dir(target))
        if sds:
            lines = emit_diags(sds, filemap, True)
            if isinstance(result, dict) and isinstance(result.get("diagnostics"), list):
                result = dict(result)
                result["diagnostics"] = list(result["diagnostics"]) + lines
                result["ok"] = False
        return result

    def _check_auto_fix(self, args):
        from .cli import (apply_safe_fixes, discover_files, _group_diags_by_file)
        from .cli import load_program
        target = self._target(args)
        try:
            prog, checker, files, root, diags, filemap = load_program(target)
        except Exception as e:
            return {"ok": False, "diagnostics": [{"id": "E000", "msg": str(e)}]}
        by_file = _group_diags_by_file(diags, filemap)
        applied, changed = 0, []
        for display, module, abspath, src in files:
            if abspath is None:
                continue
            new_src, n = apply_safe_fixes(src, by_file.get(display, []))
            if new_src != src:
                applied += n if n else 1
                changed.append(display)
                with open(abspath, "w", encoding="utf-8") as fh:
                    fh.write(new_src)
        try:
            _p, _c, _f, _r, rdiags, rmap = load_program(target)
        except Exception as e:
            return {"ok": False, "auto_fixed": applied, "files": changed,
                    "diagnostics": [{"id": "E000", "msg": str(e)}]}
        out = []
        for d in rdiags:
            try:
                out.append(d.to_agent(rmap.get(d.sym.split("::")[0], "") if rmap else ""))
            except Exception:
                out.append({"id": d.id, "msg": d.msg})
        payload = {"ok": not rdiags, "auto_fixed": applied,
                   "files": changed, "diagnostics": out}
        if rdiags and args.get("include_slice") and args.get("symbol"):
            self._maybe_slice(payload, args.get("symbol"), target)
        return payload

    def _mutate(self, args):
        from .mutate import run_mutation
        try:
            return run_mutation(self._target(args), args.get("symbol"),
                                max_mutants=args.get("max_mutants") or 20)
        except KeyError as e:
            return {"ok": False, "id": "E091", "msg": str(e).strip("'")}
        except ValueError as e:
            return {"ok": False, "id": "E000", "msg": str(e)}

    def _equiv(self, args):
        from .cli import emit_diags, load_program
        from .equiv import resolve_qname, run_equiv
        from .interp import Machine
        from .rir import lower_program
        from .runtime import Ctx
        target = self._target(args)
        try:
            prog, checker, files, root, diags, filemap = load_program(target)
        except Exception as e:
            return {"ok": False, "status": "error", "error": str(e)}
        if diags:
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                emit_diags(diags, filemap, True)
            dobjs = [json.loads(x) for x in buf.getvalue().splitlines() if x.strip()]
            return {"ok": False, "status": "error", "diagnostics": dobjs}
        old_q = resolve_qname(prog, args.get("old", "") or "")
        new_q = resolve_qname(prog, args.get("new", "") or "")
        if old_q is None or new_q is None:
            bad = args.get("old", "") if old_q is None else args.get("new", "")
            return {"ok": False, "status": "error",
                    "error": f"equiv target '{bad}' not found"}
        fns = lower_program(prog, checker)

        def make_machine(s):
            ctx = Ctx(fuel=10_000_000, seed=int(s), deterministic=True,
                      fs_root=os.getcwd(), net_allowed=False)
            return Machine(prog, fns, ctx, enforce_contracts=True)

        payload = run_equiv(make_machine, prog, old_q, new_q,
                            prove=bool(args.get("prove", False)),
                            iterations=int(args.get("iterations", 200) or 200),
                            seed=int(args.get("seed", 0) or 0))
        result = {"ok": payload["status"] in ("proved", "equivalent")}
        result.update(payload)
        return result

    def _tx_prepare(self, store):
        # Whole-program build from in-memory store texts, mirroring
        # loader merge (imports/items extended per file in store
        # order). Returns (prog, checker, filemap, error_dict|None).
        from .dialect import parse_source_dialect
        from .lexer import LexError
        from .parser import ParseError, parse_source
        from .types import prepare_program
        meta = {}
        for it in store.items.values():
            meta[it.abspath] = (it.module, it.file)
        modules = {}
        filemap = {}
        for ap, text in store.files.items():
            if ap not in meta:
                continue
            module, display = meta[ap]
            filemap.setdefault(module, display)
            try:
                fast = parse_source_dialect(text, module, display)
            except (LexError, ParseError) as e:
                return None, None, filemap, {
                    "id": e.code, "msg": e.msg,
                    "loc": f"{display}:{e.span.line}:{e.span.col}"}
            if module in modules:
                modules[module].imports.extend(fast.imports)
                modules[module].items.extend(fast.items)
            else:
                modules[module] = fast
        prog, checker = prepare_program(modules)
        return prog, checker, filemap, None

    def _tx_run_tests(self, prog, checker, args):
        # In-memory test/prop/verify run over a prepared program
        # (mirrors cmd_test's per-kind loop and failure shapes).
        from .fuzz import run_prop, run_verify
        from .interp import Machine, RiftTrap
        from .rir import lower_program
        from .runtime import Ctx
        fns = lower_program(prog, checker)
        filt = args.get("filter")

        def make_machine(seed):
            return Machine(prog, fns,
                           Ctx(fuel=10_000_000, seed=int(seed),
                               deterministic=True, fs_root=os.getcwd(),
                               net_allowed=False),
                           enforce_contracts=True)

        passed = failed = 0
        failures = []
        for mod, f in sorted(prog.modules.items()):
            for it in f.items:
                if type(it).__name__ != "FnDef" or it.kind not in ("test", "prop", "verify"):
                    continue
                qname = f"{mod}::{it.name}"
                label = it.title or it.name
                if filt and filt not in label and filt not in qname:
                    continue
                failure = None
                try:
                    machine = make_machine(0)
                    if it.kind == "test":
                        machine.call(qname, [])
                    elif it.kind == "prop":
                        ptys = [checker.tyref_to_ty(pp.ty) if pp.ty is not None else ("any",)
                                for pp in it.params]
                        res = run_prop(make_machine, prog, qname,
                                       iterations=200, seed=0, decl=it,
                                       param_tys=ptys)
                        if not res["ok"]:
                            failure = res.get("error", "prop failed")
                            failures.append({"test": qname, "kind": "prop",
                                             "pass": False, "msg": failure,
                                             "counterexample": res.get("counterexample", [])})
                    elif it.kind == "verify":
                        res = run_verify(make_machine, qname)
                        if not res["ok"]:
                            failure = res.get("error", "verify failed")
                            failures.append({"test": qname, "kind": "verify",
                                             "pass": False, "msg": failure,
                                             "seed": res.get("seed")})
                except RiftTrap as t:
                    failure = f"{t.code}: {t.msg}"
                    failures.append({"test": qname, "kind": it.kind,
                                     "pass": False, "id": t.code,
                                     "msg": t.msg,
                                     "bindings": t.detail.get("bindings", {})})
                if failure is None:
                    passed += 1
                else:
                    failed += 1
        return {"ok": failed == 0, "passed": passed, "failed": failed,
                "total": passed + failed, "failures": failures}

    def _tx(self, args):
        # Atomic multi-symbol transaction: apply all patches in
        # memory, verify the whole program, write only on success;
        # any failure rolls the store back and writes nothing.
        from .cli import _firewall_diags, _spec_lock_diags, _target_dir, emit_diags
        from .lexer import LexError
        from .parser import ParseError
        target = self._target(args)
        patches = args.get("patches") or []
        mode = args.get("verify_mode") or "check"
        if mode not in ("check", "test", "prove", "none"):
            return {"ok": False, "error": f"bad verify_mode '{mode}'"}
        if not isinstance(patches, list) or not patches:
            return {"ok": False, "error": "rift_tx needs a non-empty patches list"}
        store = self._store(target)
        resolved = {}
        seen = []
        for p in patches:
            if not isinstance(p, dict) or not p.get("symbol"):
                return {"ok": False, "error": "each tx patch needs a symbol"}
            try:
                item = store.resolve(p["symbol"])
            except KeyError as e:
                return {"ok": False, "id": "E090", "msg": str(e).strip("'")}
            if item is None:
                return {"ok": False, "id": "E090",
                        "msg": f"E091: symbol '{p['symbol']}' not found"}
            if item.symbol in seen:
                return {"ok": False, "error": f"duplicate symbol '{item.symbol}' in tx"}
            seen.append(item.symbol)
            resolved[item.symbol] = item
        verify = mode != "none"
        saved_files = dict(store.files) if verify else None
        saved_items = dict(store.items) if verify else None

        def rollback():
            if saved_files is not None:
                store.files.clear()
                store.files.update(saved_files)
                store.items.clear()
                store.items.update(saved_items)

        def fail(payload):
            payload.setdefault("applied", [])
            payload["rolled_back"] = verify
            return payload

        def agent_diags(vdiags, filemap):
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                emit_diags(vdiags, filemap, True)
            return [json.loads(x) for x in buf.getvalue().splitlines() if x.strip()]

        hashes = {}
        touched = []
        try:
            for p in patches:
                h = store.patch(p["symbol"], p.get("replacement", ""),
                                expect_hash=p.get("expect_hash"), write=False)
                it = store.resolve(p["symbol"])
                hashes[it.symbol] = h
                if it.abspath not in touched:
                    touched.append(it.abspath)
        except KeyError as e:
            rollback()
            return fail({"ok": False, "id": "E090", "msg": str(e).strip("'")})
        except (LexError, ParseError) as e:
            rollback()
            loc = ""
            try:
                loc = f"{resolved[seen[0]].file}:{e.span.line}:{e.span.col}"
            except Exception:
                pass
            return fail({"ok": False, "diagnostics": [
                {"id": e.code, "msg": e.msg, "loc": loc}]})
        if not verify:
            for ap in touched:
                with open(ap, "w", encoding="utf-8") as fh:
                    fh.write(store.files[ap])
            return {"ok": True, "applied": seen, "hashes": hashes,
                    "diagnostics": [], "rolled_back": False}
        prog, checker, filemap, perr = self._tx_prepare(store)
        if perr is not None:
            rollback()
            return fail({"ok": False, "diagnostics": [perr]})
        if args.get("lock_spec"):
            sds = _spec_lock_diags(prog, _target_dir(target))
            if sds:
                rollback()
                return fail({"ok": False,
                             "diagnostics": agent_diags(sds, filemap)})
        vdiags = checker.check_program()
        if vdiags:
            vdiags = list(vdiags) + _firewall_diags(prog, target)
        if vdiags:
            rollback()
            return fail({"ok": False, "diagnostics": agent_diags(vdiags, filemap)})
        result = {"ok": True, "applied": seen, "hashes": hashes,
                  "diagnostics": []}
        if mode == "prove":
            from .prove import prove_program
            pdiags = []
            psummary = {}
            for entry in prove_program(prog, only_marked=True):
                if entry["symbol"] not in seen:
                    continue
                psummary[entry["symbol"]] = entry["status"]
                if entry["status"] not in ("proved", "skipped"):
                    for ob in entry.get("detail", []):
                        if ob.get("status") == "refuted":
                            d = {"id": "E221" if ob.get("kind") == "termination" else "E230",
                                 "sym": entry["symbol"], "kind": ob.get("kind"),
                                 "line": ob.get("line"), "msg": ob.get("msg"),
                                 "counterexample": ob.get("counterexample") or {}}
                            if ob.get("fix"):
                                d["fix"] = ob["fix"]
                            pdiags.append(d)
            result["prove"] = psummary
            if pdiags:
                rollback()
                return fail({**result, "ok": False, "diagnostics": pdiags})
        if mode == "test":
            t = self._tx_run_tests(prog, checker, args)
            result["test"] = t
            if not t.get("ok", False):
                rollback()
                return fail({**result, "ok": False})
        backups = {ap: saved_files[ap] for ap in touched}
        try:
            for ap in touched:
                with open(ap, "w", encoding="utf-8") as fh:
                    fh.write(store.files[ap])
        except OSError as e:
            for ap, text in backups.items():
                try:
                    with open(ap, "w", encoding="utf-8") as fh:
                        fh.write(text)
                except OSError:
                    pass
            rollback()
            return fail({"ok": False, "error": f"tx write failed: {e}"})
        result["rolled_back"] = False
        return result

    def _test(self, args):
        from .cli import cmd_test
        ns = _types.SimpleNamespace(
            target=self._target(args), filter=args.get("filter"),
            fuel=None, iterations=200, agent=True, trace=None, mem=None,
            seed=0, prog=None, allow=None, sandbox=False,
            blame=bool(args.get("blame")))
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc = cmd_test(ns)
        lines = [x for x in buf.getvalue().splitlines() if x.strip()]
        summary, failures = None, []
        for ln in lines:
            try:
                obj = json.loads(ln)
            except Exception:
                continue
            if isinstance(obj, dict) and "ok" in obj and "passed" in obj:
                summary = obj
            elif isinstance(obj, dict) and obj.get("pass") is False:
                failures.append(obj)
        if summary is None:
            summary = {"ok": rc == 0, "passed": 0, "failed": len(failures),
                       "total": len(failures)}
        summary["failures"] = failures
        return summary


def _walk_any(obj, fn):
    """Recursively visit every Expr/Stmt-ish node in an AST subtree."""
    if obj is None or isinstance(obj, (str, int, float, bool)):
        return
    if isinstance(obj, (list, tuple)):
        for x in obj:
            _walk_any(x, fn)
        return
    fn(obj)
    for attr in ("a", "b", "items", "params", "body", "expr", "cond",
                 "then", "els", "target", "cases"):
        v = getattr(obj, attr, None)
        if v is not None:
            _walk_any(v, fn)


def compute_impact(target, symbol):
    """Reverse call-graph reachability for `symbol` (short or qualified).

    direct:          symbols whose bodies call/reference the target
    transitive:      all reverse-reachable symbols (excluding direct)
    affected_tests:  reachable test/prop/verify symbols (incl. direct)

    Walks every FnDef (incl. test/prop/verify, which program fn
    tables omit) in the loaded modules; resolution is name-based via
    the short-name table. Method calls (x.foo()) are ignored.
    Raises KeyError if the symbol is unknown.
    """
    from .cli import load_program
    loaded = load_program(target)
    prog = loaded[0]
    decls = {}
    for mod, f in (prog.modules or {}).items():
        for it in f.items:
            if type(it).__name__ == "FnDef":
                decls[f"{mod}::{it.name}"] = it
    qname = symbol if symbol in decls else None
    if qname is None and "::" not in symbol:
        matches = sorted(q for q, d in decls.items() if d.name == symbol)
        qname = matches[0] if matches else None
    if qname is None:
        raise KeyError(f"E091: symbol '{symbol}' not found")
    by_short = {}
    for q, d in decls.items():
        by_short.setdefault(d.name, q)

    def resolve(name):
        return by_short.get(name)

    reverse = {}
    for caller_q, decl in decls.items():
        param_names = {p.name for p in decl.params}
        callees = set()

        def visit(node):
            if type(node).__name__ != "Expr":
                return
            if node.kind == "call" and node.a is not None and node.a.kind == "var":
                callee_q = resolve(node.a.value)
                if callee_q:
                    callees.add(callee_q)
            elif node.kind == "var" and node.value not in param_names:
                callee_q = resolve(node.value)
                if callee_q:
                    callees.add(callee_q)

        _walk_any(decl.body, visit)
        for callee_q in callees:
            reverse.setdefault(callee_q, set()).add(caller_q)
    direct = set(reverse.get(qname, ())) - {qname}
    seen = set(direct)
    frontier = list(direct)
    while frontier:
        nxt = []
        for cur in frontier:
            for caller in reverse.get(cur, ()):
                if caller not in seen and caller != qname:
                    seen.add(caller)
                    nxt.append(caller)
        frontier = nxt
    affected = sorted(q for q in seen if decls[q].kind in ("test", "prop", "verify"))
    return {"symbol": qname,
            "direct": sorted(direct),
            "transitive": sorted(seen - direct),
            "affected_tests": affected}

def serve_daemon(sock_path, default_target="."):
    """Persistent warm server: same DevMcp handlers over a unix socket,
    newline-delimited JSON {"id", "tool", "arguments"} -> {"id", "result"}.
    No interpreter respawn or reindexing per call (store is cached)."""
    import socket
    import threading

    dev = DevMcp(default_target)
    if os.path.exists(sock_path):
        os.unlink(sock_path)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(16)

    def handle(conn):
        buf = conn.makefile("rwb")
        for line in buf:
            line = line.strip()
            if not line:
                continue
            try:
                req = json.loads(line)
            except Exception:
                continue
            try:
                result = dev.call(req.get("tool", ""), req.get("arguments") or {})
            except Exception as e:  # keep serving subsequent requests
                result = {"ok": False, "error": str(e)}
            buf.write((json.dumps({"id": req.get("id"), "result": result},
                                   separators=(",", ":")) + "\n").encode())
            buf.flush()
        conn.close()

    try:
        while True:
            conn, _addr = srv.accept()
            threading.Thread(target=handle, args=(conn,), daemon=True).start()
    except KeyboardInterrupt:
        pass
    finally:
        srv.close()
        try:
            os.unlink(sock_path)
        except OSError:
            pass
    return 0


def daemon_call(sock_path, tool, arguments, timeout=10):
    """One-shot client for serve_daemon (also usable from scripts)."""
    import socket
    req = {"id": 1, "tool": tool, "arguments": arguments or {}}
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(sock_path)
        sock.sendall((json.dumps(req) + "\n").encode())
        data = b""
        while not data.endswith(b"\n"):
            chunk = sock.recv(65536)
            if not chunk:
                break
            data += chunk
    return json.loads(data.decode()).get("result")


def serve_dev_stdio(default_target=".", instream=None, outstream=None):
    dev = DevMcp(default_target)
    return serve_stdio(None, None, tools=dev_tools(), call_tool=dev.call,
                       server_name="rift-dev-mcp",
                       instream=instream, outstream=outstream)
