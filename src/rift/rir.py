"""RIR (RIFT IR) lowering + optimisation passes.

RIR is a register IR: expression temporaries are SSA ValIds, named
locals are explicit slots (phi-free, branch merges are trivially
correct — a documented deviation from pure SSA that keeps the IR
honest for v0.1). Two passes run on every function:

1. Perceus pass — Dup only when an ARC value is consumed and still
   live; Drop after last use; dead ARC alloc + fresh alloc fuse into
   ReuseAlloc. `own`/`~T` values emit zero Dup/Drop.
2. Fuel pass — one coalesced FuelTick at entry and loop headers.
"""
from __future__ import annotations


_DERIVE_STATIC_SUFFIX = {"from_json": "from_json", "from_cli": "from_cli"}


def _dotted(expr):
    parts = []
    while expr is not None and expr.kind == "field":
        parts.append(expr.value)
        expr = expr.a
    if expr is not None and expr.kind == "var":
        parts.append(expr.value)
        return ".".join(reversed(parts))
    return None


class Lowerer:
    def __init__(self, prog, checker):
        self._cur = None
        self._async = None
        self._presult = False
        self.prog = prog
        self.checker = checker
        self.fns: dict = {}          # qname -> RirFn dict
        self.lambda_counter = 0
        self.contract_counter = 0
        self._contract_mode = False

    # ------------------------------------------------------------ util
    def new_fn(self, symbol, params):
        return {"symbol": symbol, "params": list(params), "param_slots": [], "slots": [],
                "slot_modes": {}, "val_sizes": {}, "val_modes": {},
                "blocks": {}, "entry": 0, "_next_val": 0, "_next_block": 0}

    def new_block(self, fn):
        bid = fn["_next_block"]
        fn["_next_block"] += 1
        fn["blocks"][str(bid)] = {"insts": [], "term": None}
        return bid

    def fresh_val(self, fn):
        v = fn["_next_val"]
        fn["_next_val"] += 1
        return v

    def emit(self, fn, cur, inst):
        # Stale-cursor guard: a block with a terminator is complete;
        # instructions meant for the continuation belong in _cur.
        _blk = fn["blocks"].get(str(cur))
        if _blk is not None and _blk.get("term") is not None and self._cur is not None:
            cur = self._cur
        inst = dict(inst)
        sp = inst.get("span")
        if sp is not None and not isinstance(sp, list):
            inst["span"] = [sp.start, sp.end, sp.line, sp.col]
        inst.setdefault("span", None)
        fn["blocks"][str(cur)]["insts"].append(inst)
        return inst

    def set_term(self, fn, cur, term):
        fn["blocks"][str(cur)]["term"] = term

    def fresh_slot(self, fn, base, mode="arc"):
        slot = f"{base}#{fn['_next_val']}"
        fn["_next_val"] += 1
        if slot not in fn["slots"]:
            fn["slots"].append(slot)
        fn["slot_modes"][slot] = mode
        return slot

    def load_slot(self, fn, cur, slot, span=None):
        dst = self.fresh_val(fn)
        fn["val_modes"][str(dst)] = fn["slot_modes"].get(slot, "arc")
        self.emit(fn, cur, {"op": "load", "dst": dst, "slot": slot, "span": span})
        return dst

    def store_slot(self, fn, cur, slot, src, span=None):
        self.emit(fn, cur, {"op": "store", "slot": slot, "src": src, "span": span})

    def alloc(self, fn, cur, size, mode="arc", span=None):
        dst = self.fresh_val(fn)
        fn["val_sizes"][str(dst)] = size
        fn["val_modes"][str(dst)] = mode
        self.emit(fn, cur, {"op": "alloc", "dst": dst, "size": size, "mode": mode, "span": span})
        return dst

    def const(self, fn, cur, val, span=None):
        dst = self.fresh_val(fn)
        self.emit(fn, cur, {"op": "const", "dst": dst, "val": val, "span": span})
        return dst

    # ------------------------------------------------------------ entry
    def lower_program(self):
        for mod, f in self.prog.modules.items():
            for it in f.items:
                if type(it).__name__ == "FnDef":
                    self.lower_decl(mod, it)
        # strip compiler counters from output
        for fn in self.fns.values():
            fn.pop("_next_val", None)
            fn.pop("_next_block", None)
        return self.fns

    def lower_decl(self, mod, decl):
        """Lower one top-level decl (the per-symbol-cache entry
        unit), appending its fn group to self.fns. Dispatches
        extern/async/plain exactly like lower_program."""
        if getattr(decl, "is_extern", False):
            self.lower_extern(mod, decl)
        elif getattr(decl, "is_async", False) and decl.kind == "fn":
            self.lower_async(mod, decl)
        else:
            self.lower_fn(mod, decl)

    def lower_extern(self, mod, decl):
        """extern fn -> stub RIR fn marked with the C symbol; interp
        raises E904 (or dispatches Unsafe.mock), cgen emits marshalling."""
        sym = f"{mod}::{decl.name}"
        fn = self.new_fn(sym, [p.name for p in decl.params])
        entry = self.new_block(fn)
        fn["entry"] = entry
        param_slots = []
        for p in decl.params:
            param_slots.append(self.fresh_slot(fn, p.name, "arc"))
        fn["param_slots"] = param_slots
        csym = decl.name
        for a in decl.attrs:
            if a.name == "sym" and a.args:
                csym = str(a.args[0])
        fn["extern"] = csym
        self._cur = entry
        none_v = self.const(fn, entry, None)
        self.set_term(fn, entry, {"kind": "ret", "val": none_v})
        self.fns[sym] = fn
        fn.pop("_next_val", None)
        fn.pop("_next_block", None)
        return fn

    # ------------------------------------------------------------ async
    def lower_async(self, mod, decl):
        """async fn q -> wrapper q (creates Task) + poll fn q__poll.

        The poll fn is the body lowered as a state machine: entry
        reloads slots from the task and dispatches on __tstate to the
        body start (0) or an await site (1..N).  Awaits that are not
        ready suspend back to the driver; `ret` jumps to a done block
        that records the result on the task.  See _lower_await_site.
        """
        sym = f"{mod}::{decl.name}"
        poll_sym = sym + "__poll"
        param_names, task_slot, state_slot = self._lower_poll_fn(mod, decl, sym, poll_sym)
        wfn = self.new_fn(sym, [p.name for p in decl.params])
        entry = self.new_block(wfn)
        wfn["entry"] = entry
        modes = self.checker.slot_modes.get(sym, {})
        args_regs = []
        for p in decl.params:
            mode = modes.get(p.name) or decl_slot_mode(p)
            slot = self.fresh_slot(wfn, p.name, mode)
            wfn["param_slots"].append(slot)
            args_regs.append(self.load_slot(wfn, entry, slot, decl.span))
        dst = self.fresh_val(wfn)
        self.emit(wfn, entry, {"op": "tasknew", "dst": dst, "poller": poll_sym,
                               "slots": list(param_names), "task_slot": task_slot,
                               "state_slot": state_slot,
                               "args": args_regs, "span": decl.span})
        self.set_term(wfn, entry, {"kind": "ret", "val": dst})
        self.fns[sym] = wfn
        wfn.pop("_next_val", None)
        wfn.pop("_next_block", None)
        return wfn

    def _lower_poll_fn(self, mod, decl, sym, poll_sym):
        fn = self.new_fn(poll_sym, ["__task"])
        task_slot = self.fresh_slot(fn, "__task", "arc")
        fn["param_slots"] = [task_slot]
        entry = self.new_block(fn)
        fn["entry"] = entry
        body_entry = self.new_block(fn)
        done_bb = self.new_block(fn)
        result_slot = self.fresh_slot(fn, "__result", "arc")
        state_slot = self.fresh_slot(fn, "__tstate", "arc")
        env: dict = {}
        modes = self.checker.slot_modes.get(sym, {})
        param_names = []
        for p in decl.params:
            slot = self.fresh_slot(fn, p.name, modes.get(p.name) or decl_slot_mode(p))
            env[p.name] = slot
            param_names.append(slot)
        self._async = {"done_bb": done_bb, "result_slot": result_slot,
                       "state_slot": state_slot, "task_slot": task_slot, "sites": []}
        self._cur = body_entry
        body = decl.body
        if body and body[-1].kind == "match" and decl.kind == "fn":
            cur = self.lower_stmts(fn, body_entry, body[:-1], env, poll_sym, restore=False)
            tail = body[-1]
            merge_bb, res_slot = self.lower_match(fn, cur, tail.expr, tail.cases, env, poll_sym, want_value=True)
            rv = self.load_slot(fn, merge_bb, res_slot, tail.span)
            self.store_slot(fn, merge_bb, result_slot, rv, tail.span)
            self.set_term(fn, merge_bb, {"kind": "jump", "to": done_bb})
            cur = merge_bb
        else:
            cur = self.lower_stmts(fn, body_entry, body, env, poll_sym)
            if self._cur is not None:
                cur = self._cur
        if fn["blocks"][str(cur)]["term"] is None:
            nv = self.const(fn, cur, None, decl.span)
            self.store_slot(fn, cur, result_slot, nv, decl.span)
            self.set_term(fn, cur, {"kind": "jump", "to": done_bb})
        sites = self._async["sites"]
        self._async = None
        # done block: record result on the task, return (driver reads task)
        treg = self.load_slot(fn, done_bb, task_slot, decl.span)
        rreg = self.load_slot(fn, done_bb, result_slot, decl.span)
        self.emit(fn, done_bb, {"op": "taskdone", "obj": treg, "src": rreg,
                                "span": decl.span})
        self.set_term(fn, done_bb, {"kind": "ret", "val": self.const(fn, done_bb, None, decl.span)})
        # entry: reload every slot from the task, then dispatch on state
        treg0 = self.load_slot(fn, entry, task_slot, decl.span)
        for slot in list(fn["slots"]):
            v = self.fresh_val(fn)
            self.emit(fn, entry, {"op": "taskget", "dst": v, "obj": treg0,
                                  "name": slot, "span": decl.span})
            self.store_slot(fn, entry, slot, v, decl.span)
        sreg = self.load_slot(fn, entry, state_slot, decl.span)
        cur_test = entry
        for idx, hot_bb in enumerate(sites):
            c = self.const(fn, cur_test, idx + 1, decl.span)
            eq = self.fresh_val(fn)
            self.emit(fn, cur_test, {"op": "binop", "dst": eq, "bin": "==",
                                     "a": sreg, "b": c, "span": decl.span})
            nxt = self.new_block(fn)
            self.set_term(fn, cur_test, {"kind": "branch", "cond": eq,
                                         "then": hot_bb, "else": nxt})
            cur_test = nxt
        self.set_term(fn, cur_test, {"kind": "jump", "to": body_entry})
        self.fns[poll_sym] = fn
        fn.pop("_next_val", None)
        fn.pop("_next_block", None)
        return param_names, task_slot, state_slot

    def _lower_await_site(self, fn, cur, expr, env, sym):
        """Statement-position await inside an async poll fn.

        Cold path (fall-through from body) and hot path (resume via
        __tstate dispatch) both `taskcheck` the awaited task: ready ->
        continuation block with the value in a result slot; pending ->
        suspend block writes back all slots + state, returns to driver.
        """
        A = self._async
        sp = expr.span
        operand = expr.a
        site_id = len(A["sites"]) + 1
        hot_bb = self.new_block(fn)
        cont_bb = self.new_block(fn)
        susp_bb = self.new_block(fn)
        A["sites"].append(hot_bb)
        res_slot = self.fresh_slot(fn, f"__await{site_id}", "arc")

        def emit_check(blk):
            treg = self.load_slot(fn, blk, A["task_slot"], sp)
            if operand is not None and operand.kind == "var" and operand.value in env:
                oreg = self.load_slot(fn, blk, env[operand.value], sp)
            else:
                oreg = self.const(fn, blk, None, sp)
            dst = self.fresh_val(fn)
            rdy = self.fresh_val(fn)
            self.emit(fn, blk, {"op": "taskcheck", "dst": dst, "ready": rdy,
                                "obj": oreg, "task": treg, "span": sp})
            self.store_slot(fn, blk, res_slot, dst, sp)
            self.set_term(fn, blk, {"kind": "branch", "cond": rdy,
                                    "then": cont_bb, "else": susp_bb})
            return dst

        emit_check(cur)
        emit_check(hot_bb)
        # suspend: persist state + every slot created so far, then return
        sv = self.const(fn, susp_bb, site_id, sp)
        self.store_slot(fn, susp_bb, A["state_slot"], sv, sp)
        treg_s = self.load_slot(fn, susp_bb, A["task_slot"], sp)
        for slot in list(fn["slots"]):
            v = self.load_slot(fn, susp_bb, slot, sp)
            self.emit(fn, susp_bb, {"op": "taskset", "obj": treg_s,
                                    "name": slot, "src": v, "span": sp})
        self.set_term(fn, susp_bb, {"kind": "ret", "val": self.const(fn, susp_bb, None, sp)})
        self._cur = cont_bb
        return self.load_slot(fn, cont_bb, res_slot, sp)

    def lower_fn(self, mod, decl, env_seed=None, symbol=None, is_lambda=False):
        sym = symbol or f"{mod}::{decl.name}"
        fn = self.new_fn(sym, [p.name for p in decl.params])
        entry = self.new_block(fn)
        fn["entry"] = entry
        env: dict = {}
        if env_seed:
            env.update(env_seed)
        modes = self.checker.slot_modes.get(sym, {})
        param_slots = []
        for p in decl.params:
            mode = modes.get(p.name) or decl_slot_mode(p)
            slot = self.fresh_slot(fn, p.name, mode)
            env[p.name] = slot
            param_slots.append(slot)
        fn["param_slots"] = param_slots
        cur = entry
        self._cur = entry
        contract_snaps = None
        if decl.kind == "fn" and not getattr(decl, "is_async", False) \
                and not getattr(decl, "is_extern", False) \
                and (decl.reqs or decl.enss):
            contract_snaps = self._lower_contract_entry(fn, entry, env, sym, decl)
        body = decl.body
        if body and body[-1].kind == "match" and not is_lambda and decl.kind == "fn":
            cur = self.lower_stmts(fn, cur, body[:-1], env, sym, restore=False)
            tail = body[-1]
            merge_bb, res_slot = self.lower_match(fn, cur, tail.expr, tail.cases, env, sym, want_value=True)
            rv = self.load_slot(fn, merge_bb, res_slot, tail.span)
            self.set_term(fn, merge_bb, {"kind": "ret", "val": rv})
            cur = merge_bb
        else:
            cur = self.lower_stmts(fn, cur, body, env, sym)
        if fn["blocks"][str(cur)]["term"] is None:
            none_v = self.const(fn, cur, None)
            self.set_term(fn, cur, {"kind": "ret", "val": none_v})
        if contract_snaps is not None and decl.enss:
            self._lower_contract_exit(fn, env, sym, decl, contract_snaps)
        self.fns[sym] = fn
        fn.pop("_next_val", None)
        fn.pop("_next_block", None)
        return fn

    # -------------------------------------------------------- contracts
    @staticmethod
    def _expr_children(e):
        out = []
        for x in (getattr(e, "a", None), getattr(e, "b", None)):
            if x is not None and hasattr(x, "kind"):
                out.append(x)
        for x in (getattr(e, "items", None) or []):
            if hasattr(x, "kind"):
                out.append(x)
            elif isinstance(x, (list, tuple)):
                out.extend(y for y in x if hasattr(y, "kind"))
        if hasattr(e, "body") and e.body is not None and hasattr(e.body, "kind"):
            out.append(e.body)
        return out

    def _collect_old_inners(self, exprs):
        out = []

        def walk(e):
            if e.kind == "old":
                if e.items:
                    out.append(e.items[0])
                return
            for c in self._expr_children(e):
                walk(c)

        for e in exprs:
            walk(e)
        return out

    def _rewrite_old(self, e, snaps, counter):
        if e.kind == "old":
            i = counter[0]
            counter[0] += 1
            e.kind = "var"
            e.value = f"__oldsnap{i}"
            e.items = []
            e.a = None
            e.b = None
            return e
        for c in self._expr_children(e):
            self._rewrite_old(c, snaps, counter)
        return e

    def _lower_contract_entry(self, fn, entry, env, sym, decl):
        """req checks + old() snapshots spliced to the front of the
        entry block (cgen/interp both start at the lowest block id,
        which is the entry block created first). Order matches the
        interpreter: reqs first, then snapshots."""
        tmp = self.new_block(fn)
        self._cur = tmp
        for r in decl.reqs:
            hname = self._make_contract_helper(r, env, sym)
            v = self._emit_contract_call(fn, tmp, hname, env, r.span)
            self.emit(fn, self._cur if self._cur is not None else tmp,
                      {"op": "contractcheck", "kind": "req",
                       "val": v, "span": r.span})
        snaps = []
        for i, inner in enumerate(self._collect_old_inners(decl.enss)):
            rv = self.lower_expr(fn, self._cur, inner, env, sym)
            dst = self.fresh_val(fn)
            self.emit(fn, self._cur, {"op": "snapcopy", "dst": dst, "src": rv})
            slot = self.fresh_slot(fn, f"__oldsnap{i}", "arc")
            self.store_slot(fn, self._cur, slot, dst, getattr(inner, "span", None))
            snaps.append(slot)
        blk = fn["blocks"].pop(str(tmp), None)
        if blk is not None:
            fn["blocks"][str(entry)]["insts"] = blk["insts"] + \
                fn["blocks"][str(entry)]["insts"]
            if str(tmp) in fn.get("slots", []):
                pass
        self._cur = entry
        return snaps

    def _make_contract_helper(self, expr, env, sym):
        """Lower a req/ens expr as its own helper fn (no params; captures
        every env slot, lambda-style) so branching inside the expr
        (short-circuit and/or, match) stays local to the helper CFG
        and never disturbs the caller's block structure."""
        hname = f"{sym}::__contract_{self.contract_counter}"
        self.contract_counter += 1
        seed_env = dict(env)
        hfn = self.new_fn(hname, [])
        entry = self.new_block(hfn)
        hfn["entry"] = entry
        saved_cur = self._cur
        saved_mode = getattr(self, "_contract_mode", False)
        self._contract_mode = True
        self._cur = entry
        val = self.lower_expr(hfn, entry, expr, seed_env, hname)
        last = self._cur if self._cur is not None else entry
        self._contract_mode = saved_mode
        self._cur = saved_cur
        self.set_term(hfn, last, {"kind": "ret", "val": val})
        self.fns[hname] = hfn
        hfn.pop("_next_val", None)
        hfn.pop("_next_block", None)
        return hname

    def _emit_contract_call(self, fn, cur, hname, env, span):
        captures = {}
        for name, slot in env.items():
            v = self.load_slot(fn, cur, slot, span)
            captures[slot] = v
        dst = self.fresh_val(fn)
        self.emit(fn, cur, {"op": "closure", "dst": dst, "fn": hname,
                            "captures": captures, "span": span})
        res = self.fresh_val(fn)
        self.emit(fn, cur, {"op": "callval", "dst": res, "fn": dst, "args": [],
                            "propagate": False, "span": span})
        return res

    def _lower_contract_exit(self, fn, env, sym, decl, snaps):
        """Append ens checks (res bound, old() rewritten to snapshot
        slots) to every ret block."""
        import copy as _copy
        rewritten = []
        for e in decl.enss:
            rewritten.append(self._rewrite_old(_copy.deepcopy(e), snaps, [0]))
        res_slot = self.fresh_slot(fn, "__res", "arc")
        env2 = dict(env)
        env2["res"] = res_slot
        for i, s in enumerate(snaps):
            env2[f"__oldsnap{i}"] = s
        helpers = [self._make_contract_helper(e, env2, sym) for e in rewritten]
        for bid in sorted(fn["blocks"], key=lambda x: int(x)):
            blk = fn["blocks"][bid]
            term = blk.get("term") or {}
            if term.get("kind") != "ret":
                continue
            self._cur = int(bid)
            rv = term.get("val")
            if rv is None:
                rv = self.const(fn, self._cur, None)
            self.store_slot(fn, self._cur, res_slot, rv, decl.span)
            for e, hname in zip(rewritten, helpers):
                v = self._emit_contract_call(fn, int(bid), hname, env2, e.span)
                self.emit(fn, self._cur if self._cur is not None else int(bid),
                          {"op": "contractcheck",
                           "kind": "ens", "val": v, "span": e.span})
            self._cur = int(bid)

    def _lower_sc_binop(self, fn, cur, expr, env, sym):
        """Short-circuit and/or (contract mode only): the interpreter's
        contract evaluator short-circuits, so lowered contract code
        must too (guarded divisions must not trap)."""
        sp = expr.span
        a = self.lower_expr(fn, cur, expr.a, env, sym)
        if self._cur is not None:
            cur = self._cur
        res_slot = self.fresh_slot(fn, "__scres", "arc")
        else_bb = self.new_block(fn)
        rhs_bb = self.new_block(fn)
        join_bb = self.new_block(fn)
        if expr.value == "and":
            then_bb, else_target = rhs_bb, else_bb
        else:
            then_bb, else_target = else_bb, rhs_bb
        self.set_term(fn, cur, {"kind": "branch", "cond": a,
                                "then": then_bb, "else": else_target})
        self.store_slot(fn, else_bb, res_slot, a, sp)
        self.set_term(fn, else_bb, {"kind": "jump", "to": join_bb})
        self._cur = rhs_bb
        b = self.lower_expr(fn, rhs_bb, expr.b, env, sym)
        if self._cur is not None:
            rhs_bb = self._cur
        self.store_slot(fn, rhs_bb, res_slot, b, sp)
        self.set_term(fn, rhs_bb, {"kind": "jump", "to": join_bb})
        self._cur = join_bb
        return self.load_slot(fn, join_bb, res_slot, sp)

    def lower_lambda(self, fn, cur, expr, env, sym):
        lname = f"{sym}::__lambda_{self.lambda_counter}"
        self.lambda_counter += 1
        # capture current outer slots
        seed_env = dict(env)
        captures = {}
        for name, slot in env.items():
            v = self.load_slot(fn, cur, slot, expr.span)
            captures[slot] = v
        # lower lambda body as its own fn with seeded env
        lfn = self.new_fn(lname, [p.name for p in expr.params])
        entry = self.new_block(lfn)
        lfn["entry"] = entry
        lenv = dict(seed_env)
        param_slots = []
        for p in expr.params:
            mode = "~" if p.own == "~" else "own" if p.own == "own" else "arc"
            slot = self.fresh_slot(lfn, p.name, mode)
            lenv[p.name] = slot
            param_slots.append(slot)
        lfn["param_slots"] = param_slots
        saved_cur = self._cur
        self._cur = entry
        val = self.lower_expr(lfn, entry, expr.body, lenv, lname)
        self._cur = saved_cur
        self.set_term(lfn, entry, {"kind": "ret", "val": val})
        self.fns[lname] = lfn
        lfn.pop("_next_val", None)
        lfn.pop("_next_block", None)
        dst = self.fresh_val(fn)
        self.emit(fn, cur, {"op": "closure", "dst": dst, "fn": lname,
                            "captures": captures, "span": expr.span})
        return dst

    # ------------------------------------------------------------ stmts
    def lower_stmts(self, fn, cur, stmts, env, sym, restore=True):
        self._cur = cur
        snap = dict(env)
        for st in stmts:
            cur = self.lower_stmt(fn, cur, st, env, sym)
            if self._cur is not None:
                cur = self._cur
            if fn["blocks"][str(cur)]["term"] is not None:
                # terminated (ret): start a fresh unreachable block
                cur = self.new_block(fn)
                self._cur = cur
        # restore scope (slots created inside do not leak bindings)
        if restore:
            env.clear()
            env.update(snap)
        # NOTE: stores to pre-existing slots persist because env maps
        # names to the same slot ids as before the block.
        return cur

    def lower_block_value(self, fn, cur, stmts, env, sym):
        """Lower a block used as a value; last expr-stmt is the value."""
        last_val = None
        for i, st in enumerate(stmts):
            if i == len(stmts) - 1 and st.kind == "expr":
                last_val = self.lower_expr(fn, cur, st.expr, env, sym)
            else:
                cur = self.lower_stmt(fn, cur, st, env, sym)
                if self._cur is not None:
                    cur = self._cur
                if fn["blocks"][str(cur)]["term"] is not None:
                    cur = self.new_block(fn)
                    self._cur = cur
        if last_val is None:
            last_val = self.const(fn, cur, None)
        return cur, last_val

    def lower_stmt(self, fn, cur, st, env, sym):
        if self._cur is not None:
            cur = self._cur
        k = st.kind
        if k == "let":
            val = self.lower_expr(fn, cur, st.expr, env, sym)
            if self._cur is not None:
                cur = self._cur
            mode = "~" if st.own == "~" else "own" if st.own == "own" else "arc"
            slot = self.fresh_slot(fn, st.name, mode)
            env[st.name] = slot
            self.store_slot(fn, cur, slot, val, st.span)
            # runtime refined-constructor check for alias-typed lets
            if st.ty is not None and getattr(st.ty, "name", "") in self.prog.refined:
                rt = self.prog.refined[st.ty.name]
                b = rt[1]
                is_int = b[0] == "int"
                self.emit(fn, cur, {"op": "refine", "src": val, "name": st.ty.name,
                                    "lo": rt[2][0] if is_int else None,
                                    "hi": rt[2][1] if is_int else None,
                                    "min_len": rt[3], "span": st.span})
            return cur
        if k == "ret":
            if getattr(self, "_async", None):
                A = self._async
                if st.expr is None:
                    v = self.const(fn, cur, None, st.span)
                else:
                    v = self.lower_expr(fn, cur, st.expr, env, sym)
                    if self._cur is not None:
                        cur = self._cur
                self.store_slot(fn, cur, A["result_slot"], v, st.span)
                if fn["blocks"][str(cur)]["term"] is None:
                    self.set_term(fn, cur, {"kind": "jump", "to": A["done_bb"]})
                return cur
            if st.expr is None:
                self.set_term(fn, cur, {"kind": "ret", "val": None})
            else:
                v = self.lower_expr(fn, cur, st.expr, env, sym)
                if self._cur is not None:
                    cur = self._cur
                self.set_term(fn, cur, {"kind": "ret", "val": v})
            return cur
        if k == "expr":
            self.lower_expr(fn, cur, st.expr, env, sym)
            return cur
        if k == "assert":
            v = self.lower_expr(fn, cur, st.expr, env, sym)
            if self._cur is not None:
                cur = self._cur
            self.emit(fn, cur, {"op": "assert", "cond": v, "span": st.span})
            return cur
        if k == "assign":
            val = self.lower_expr(fn, cur, st.expr, env, sym)
            if self._cur is not None:
                cur = self._cur
            t = st.target
            if t.kind == "var":
                slot = env.get(t.value)
                if slot is None:
                    slot = self.fresh_slot(fn, t.value)
                    env[t.value] = slot
                self.store_slot(fn, cur, slot, val, st.span)
            elif t.kind == "field":
                obj = self.lower_expr(fn, cur, t.a, env, sym)
                self.emit(fn, cur, {"op": "fieldset", "obj": obj, "field": t.value,
                                    "val": val, "span": st.span})
            elif t.kind == "index":
                arr = self.lower_expr(fn, cur, t.a, env, sym)
                idx = self.lower_expr(fn, cur, t.b, env, sym)
                self.emit(fn, cur, {"op": "indexset", "arr": arr, "idx": idx,
                                    "val": val, "span": st.span})
            return cur
        if k == "if":
            return self.lower_if(fn, cur, st, env, sym)
        if k == "while":
            return self.lower_while(fn, cur, st, env, sym)
        if k == "for":
            return self.lower_for(fn, cur, st, env, sym)
        if k == "with":
            cap = st.mock_eff or ""
            src = None
            if st.expr is not None and st.expr.kind == "call" and st.expr.items:
                src = self.lower_expr(fn, cur, st.expr.items[0], env, sym)
            else:
                src = self.const(fn, cur, None)
            self.emit(fn, cur, {"op": "mockbegin", "cap": cap, "src": src, "span": st.span})
            cur = self.lower_stmts(fn, cur, st.then, env, sym)
            if fn["blocks"][str(cur)]["term"] is None:
                self.emit(fn, cur, {"op": "mockend", "cap": cap, "span": st.span})
            return cur
        if k == "match":
            cur, _ = self.lower_match(fn, cur, st.expr, st.cases, env, sym, want_value=False)
            return cur
        return cur

    def lower_if(self, fn, cur, st, env, sym):
        cond = self.lower_expr(fn, cur, st.cond, env, sym)
        if self._cur is not None:
            cur = self._cur
        then_bb = self.new_block(fn)
        else_bb = self.new_block(fn)
        merge_bb = self.new_block(fn)
        self.set_term(fn, cur, {"kind": "branch", "cond": cond, "then": then_bb, "else": else_bb})
        tend = self.lower_stmts(fn, then_bb, st.then, env, sym)
        if fn["blocks"][str(tend)]["term"] is None:
            self.set_term(fn, tend, {"kind": "jump", "to": merge_bb})
        eend = self.lower_stmts(fn, else_bb, st.els, env, sym)
        if fn["blocks"][str(eend)]["term"] is None:
            self.set_term(fn, eend, {"kind": "jump", "to": merge_bb})
        self._cur = merge_bb
        return merge_bb

    def lower_while(self, fn, cur, st, env, sym):
        header = self.new_block(fn)
        body_bb = self.new_block(fn)
        exit_bb = self.new_block(fn)
        self.set_term(fn, cur, {"kind": "jump", "to": header})
        self._cur = header
        cond = self.lower_expr(fn, header, st.cond, env, sym)
        if self._cur is not None:
            header = self._cur
        self.set_term(fn, header, {"kind": "branch", "cond": cond, "then": body_bb, "else": exit_bb})
        bend = self.lower_stmts(fn, body_bb, st.then, env, sym)
        if fn["blocks"][str(bend)]["term"] is None:
            self.set_term(fn, bend, {"kind": "jump", "to": header, "back": True})
        self._cur = exit_bb
        return exit_bb

    def lower_for(self, fn, cur, st, env, sym):
        arr = self.lower_expr(fn, cur, st.expr, env, sym)
        if self._cur is not None:
            cur = self._cur
        arr_slot = self.fresh_slot(fn, "__arr", "arc")
        self.store_slot(fn, cur, arr_slot, arr)
        idx_slot = self.fresh_slot(fn, "__i", "arc")
        zero = self.const(fn, cur, 0)
        self.store_slot(fn, cur, idx_slot, zero)
        header = self.new_block(fn)
        body_bb = self.new_block(fn)
        exit_bb = self.new_block(fn)
        self.set_term(fn, cur, {"kind": "jump", "to": header})
        # header: i < len(arr)
        av = self.load_slot(fn, header, arr_slot)
        ln = self.fresh_val(fn)
        self.emit(fn, header, {"op": "len", "dst": ln, "obj": av})
        iv = self.load_slot(fn, header, idx_slot)
        cond = self.fresh_val(fn)
        self.emit(fn, header, {"op": "binop", "dst": cond, "bin": "<", "a": iv, "b": ln})
        self.set_term(fn, header, {"kind": "branch", "cond": cond, "then": body_bb, "else": exit_bb})
        # body
        var_slot = self.fresh_slot(fn, st.var, "arc")
        benv = dict(env)
        benv[st.var] = var_slot
        av2 = self.load_slot(fn, body_bb, arr_slot)
        iv2 = self.load_slot(fn, body_bb, idx_slot)
        elem = self.fresh_val(fn)
        self.emit(fn, body_bb, {"op": "indexget", "dst": elem, "arr": av2, "idx": iv2, "elided": True})
        self.store_slot(fn, body_bb, var_slot, elem)
        bend = self.lower_stmts(fn, body_bb, st.then, benv, sym)
        if fn["blocks"][str(bend)]["term"] is None:
            iv3 = self.load_slot(fn, bend, idx_slot)
            one = self.const(fn, bend, 1)
            nv = self.fresh_val(fn)
            self.emit(fn, bend, {"op": "binop", "dst": nv, "bin": "+", "a": iv3, "b": one})
            self.store_slot(fn, bend, idx_slot, nv)
            self.set_term(fn, bend, {"kind": "jump", "to": header, "back": True})
        env.update({kk: vv for kk, vv in benv.items() if kk != st.var})
        self._cur = exit_bb
        return exit_bb

    def lower_match(self, fn, cur, subject_expr, cases, env, sym, want_value):
        if self._cur is not None:
            cur = self._cur
        discr = self.lower_expr(fn, cur, subject_expr, env, sym) if subject_expr is not None \
            else self.const(fn, cur, None)
        merge_bb = self.new_block(fn)
        res_slot = self.fresh_slot(fn, "__matchres", "arc") if want_value else None
        test_cur = cur
        case_blocks = []
        for idx, (pat, payload, is_block) in enumerate(cases):
            case_bb = self.new_block(fn)
            next_bb = self.new_block(fn) if idx < len(cases) - 1 else merge_bb
            case_blocks.append(case_bb)
            # pattern test at test_cur
            tv = self.pattern_test(fn, test_cur, discr, pat)
            if tv is None:
                self.set_term(fn, test_cur, {"kind": "jump", "to": case_bb})
            else:
                self.set_term(fn, test_cur, {"kind": "branch", "cond": tv,
                                             "then": case_bb, "else": next_bb})
            # case body
            cenv = dict(env)
            if pat.kind in ("bind", "variant"):
                pkind = (getattr(self.checker, "pattern_kinds", {}).get(pat.span.start)
                         if pat.kind == "variant" else None)
                if (pat.kind == "variant" and pat.args and pat.args[0].kind == "bind"
                        and pkind in ("result_ok", "result_err", "opt_some")):
                    sub = pat.args[0]
                    bslot = self.fresh_slot(fn, sub.value, "arc")
                    if pkind == "opt_some":
                        pval = discr
                    else:
                        pval = self.fresh_val(fn)
                        self.emit(fn, case_bb, {"op": "fieldget", "dst": pval, "obj": discr,
                                                "field": "value", "span": pat.span})
                    self.store_slot(fn, case_bb, bslot, pval, pat.span)
                    cenv[sub.value] = bslot
                else:
                    bslot = self.fresh_slot(fn, pat.value if pat.kind == "bind" else "__pat", "arc")
                    self.store_slot(fn, case_bb, bslot, discr, pat.span)
                    if pat.kind == "bind":
                        cenv[pat.value] = bslot
            # pin the cursor to the case block: lower_expr/lower_stmt
            # emit into self._cur when set, which still points at the
            # pre-match block here (used to inline case bodies there).
            self._cur = case_bb
            if is_block:
                if want_value:
                    bend, cval = self.lower_block_value(fn, case_bb, payload, cenv, sym)
                    # lower_block_value uses lower_stmt which restores env;
                    # explicitly store result:
                    self.store_slot(fn, bend, res_slot, cval)
                    end = bend
                else:
                    end = self.lower_stmts(fn, case_bb, payload, cenv, sym)
            else:
                cval = self.lower_expr(fn, case_bb, payload, dict(cenv), sym)
                end = self._cur if self._cur is not None else case_bb
                if want_value:
                    self.store_slot(fn, end, res_slot, cval)
            if fn["blocks"][str(end)]["term"] is None:
                self.set_term(fn, end, {"kind": "jump", "to": merge_bb})
            test_cur = next_bb
        if test_cur != merge_bb and fn["blocks"][str(test_cur)]["term"] is None:
            self.set_term(fn, test_cur, {"kind": "jump", "to": merge_bb})
        self._cur = merge_bb
        return merge_bb, (res_slot if want_value else None)

    def pattern_test(self, fn, cur, discr, pat):
        if pat.kind in ("wild", "bind"):
            return None
        pkind = getattr(self.checker, "pattern_kinds", {}).get(pat.span.start)
        if pkind in ("result_ok", "result_err"):
            tagv = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "fieldget", "dst": tagv, "obj": discr,
                                "field": "tag", "span": pat.span})
            cv = self.const(fn, cur, "Ok" if pkind == "result_ok" else "Err", pat.span)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "binop", "dst": dst, "bin": "==", "a": tagv, "b": cv,
                                "span": pat.span})
            return dst
        if pkind == "opt_some":
            cv = self.const(fn, cur, None, pat.span)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "binop", "dst": dst, "bin": "!=", "a": discr, "b": cv,
                                "span": pat.span})
            return dst
        if pat.kind == "variant":
            cv = self.const(fn, cur, ["__enum__", pat.value], pat.span)
        elif pat.kind == "none":
            cv = self.const(fn, cur, None, pat.span)
        else:
            cv = self.const(fn, cur, pat.value, pat.span)
        dst = self.fresh_val(fn)
        self.emit(fn, cur, {"op": "binop", "dst": dst, "bin": "==", "a": discr, "b": cv,
                            "span": pat.span})
        return dst

    # ------------------------------------------------------------ exprs
    def lower_expr(self, fn, cur, expr, env, sym, propagate=False):
        if self._cur is not None:
            cur = self._cur
        k = expr.kind
        sp = expr.span
        if k in ("int", "float", "str", "bool"):
            return self.const(fn, cur, expr.value, sp)
        if k == "none":
            return self.const(fn, cur, None, sp)
        if k == "hole":
            return self.const(fn, cur, None, sp)
        if k == "var":
            slot = env.get(expr.value)
            if slot is not None:
                return self.load_slot(fn, cur, slot, sp)
            if expr.value[:1].isupper():
                return self.const(fn, cur, ["__enum__", expr.value], sp)
            fq = self.prog.fn_by_short.get(expr.value)
            if fq:
                dst = self.fresh_val(fn)
                self.emit(fn, cur, {"op": "closure", "dst": dst, "fn": fq,
                                    "captures": {}, "span": sp})
                return dst
            if expr.value == "res":
                return self.load_slot(fn, cur, env.get("res", "__res#0"), sp) \
                    if "res" in env else self.const(fn, cur, None, sp)
            # unknown: load a scratch slot (checker already diagnosed)
            slot = self.fresh_slot(fn, expr.value)
            env[expr.value] = slot
            return self.load_slot(fn, cur, slot, sp)
        if k == "paren":
            return self.lower_expr(fn, cur, expr.a, env, sym, propagate)
        if k == "old":
            inner = expr.items[0] if expr.items else None
            if inner is not None and inner.kind == "var" and inner.value in env:
                return self.load_slot(fn, cur, env[inner.value], sp)
            return self.const(fn, cur, None, sp)
        if k == "list":
            dst = self.alloc(fn, cur, 64 + 16 * len(expr.items), "arc", sp)
            elems = [self.lower_expr(fn, cur, it, env, sym) for it in expr.items]
            self.emit(fn, cur, {"op": "listlit", "dst": dst, "elems": elems, "span": sp})
            return dst
        if k == "setlit":
            dst = self.alloc(fn, cur, 64 + 32 * len(expr.items), "arc", sp)
            tru = self.const(fn, cur, True, sp)
            pairs = []
            for x in expr.items:
                kv = self.lower_expr(fn, cur, x, env, sym)
                pairs.append([kv, tru])
            self.emit(fn, cur, {"op": "dictlit", "dst": dst, "pairs": pairs, "span": sp})
            return dst
        if k == "dict":
            dst = self.alloc(fn, cur, 64 + 32 * len(expr.items), "arc", sp)
            pairs = []
            for kk, vv in expr.items:
                kv = self.lower_expr(fn, cur, kk, env, sym)
                vvv = self.lower_expr(fn, cur, vv, env, sym)
                pairs.append([kv, vvv])
            self.emit(fn, cur, {"op": "dictlit", "dst": dst, "pairs": pairs, "span": sp})
            return dst
        if k == "field":
            base = expr.a
            if (base is not None and base.kind == "var" and base.value not in env
                    and base.value in self.prog.enums
                    and expr.value in self.prog.enums[base.value]):
                # qualified variant access: Color.Red == Red
                return self.const(fn, cur, ["__enum__", expr.value], sp)
            obj = self.lower_expr(fn, cur, expr.a, env, sym)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "fieldget", "dst": dst, "obj": obj,
                                "field": expr.value, "span": sp})
            return dst
        if k == "index":
            arr = self.lower_expr(fn, cur, expr.a, env, sym)
            idx = self.lower_expr(fn, cur, expr.b, env, sym)
            dst = self.fresh_val(fn)
            elided = sp.start in self.checker.proven_safe
            self.emit(fn, cur, {"op": "indexget", "dst": dst, "arr": arr, "idx": idx,
                                "elided": bool(elided), "span": sp})
            return dst
        if k == "binop":
            if expr.value in ("and", "or") and getattr(self, "_contract_mode", False):
                return self._lower_sc_binop(fn, cur, expr, env, sym)
            a = self.lower_expr(fn, cur, expr.a, env, sym)
            b = self.lower_expr(fn, cur, expr.b, env, sym)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "binop", "dst": dst, "bin": expr.value,
                                "a": a, "b": b, "span": sp})
            return dst
        if k == "unop":
            a = self.lower_expr(fn, cur, expr.a, env, sym)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "unop", "dst": dst, "un": expr.value, "a": a, "span": sp})
            return dst
        if k == "range":
            lo = self.lower_expr(fn, cur, expr.a, env, sym)
            hi = self.lower_expr(fn, cur, expr.b, env, sym)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "range", "dst": dst, "lo": lo, "hi": hi,
                                "incl": expr.value == "..=", "span": sp})
            return dst
        if k == "try":
            saved_presult = getattr(self, "_presult", False)
            self._presult = True
            v = self.lower_expr(fn, cur, expr.a, env, sym, propagate=True)
            self._presult = saved_presult
            if self._cur is not None:
                cur = self._cur
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "resultunwrap", "dst": dst, "src": v, "span": sp})
            return dst
        if k == "opt":
            inner = expr.a
            v = self.lower_expr(fn, cur, inner, env, sym, propagate=True)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "optprop", "dst": dst, "src": v, "span": sp})
            return dst
        if k == "force":
            v = self.lower_expr(fn, cur, expr.a, env, sym)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "forceunwrap", "dst": dst, "src": v, "span": sp})
            return dst
        if k == "lambda":
            return self.lower_lambda(fn, cur, expr, env, sym)
        if k == "match":
            merge_bb, res_slot = self.lower_match(fn, cur, expr.a, expr.items, env, sym, want_value=True)
            return self.load_slot(fn, merge_bb, res_slot, sp)
        if k == "await":
            if getattr(self, "_async", None):
                return self._lower_await_site(fn, cur, expr, env, sym)
            oreg = self.lower_expr(fn, cur, expr.a, env, sym) if expr.a is not None \
                else self.const(fn, cur, None, sp)
            if self._cur is not None:
                cur = self._cur
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "taskawait", "dst": dst, "obj": oreg, "span": sp})
            return dst
        if k == "par":
            return self.lower_par(fn, cur, expr, env, sym)
        if k == "call":
            return self.lower_call(fn, cur, expr, env, sym, propagate)
        return self.const(fn, cur, None, sp)

    def _generated_fn(self, type_name, suffix):
        want = f"::{type_name}__{suffix}"
        for q in self.prog.fns:
            if q.endswith(want):
                return q
        return None

    def resolve_callee(self, expr, env):
        """Return (kind, name): kind in fn|builtin|method|value."""
        callee = expr.a
        dotted = _dotted(callee)
        if callee.kind == "field":
            base = callee.a
            # static @derive constructor: Type.from_json(s) / Type.from_cli(a)
            if base.kind == "var" and base.value not in env and \
                    (base.value in self.prog.struct_fields or base.value in self.prog.enums) and \
                    callee.value in _DERIVE_STATIC_SUFFIX:
                q = self._generated_fn(base.value, _DERIVE_STATIC_SUFFIX[callee.value])
                if q:
                    return ("fn", q)
            if base.kind == "var" and base.value not in env and \
                    any(base.value in vs for vs in self.prog.enums.values()):
                # bare variant literal receiver: Red.eq(...) is a
                # method call on the enum value, not a dotted builtin
                return ("method", callee.value)
            base_dotted = _dotted(base)
            # module/builtin call if base chain resolves to a known fn or
            # the base var is not a local slot
            if dotted and base.kind == "var" and base.value not in env:
                q = self._resolve_fn_name(dotted)
                if q:
                    return ("fn", q)
                return ("builtin", dotted)
            if dotted and base_dotted and "." not in base_dotted:
                # e.g. fs.read where fs is not a local
                if base.kind == "var" and base.value not in env:
                    q = self._resolve_fn_name(dotted)
                    return ("fn", q) if q else ("builtin", dotted)
            return ("method", callee.value)
        if callee.kind == "var":
            if callee.value in env:
                return ("value", callee.value)
            if callee.value in self.prog.struct_fields and \
                    self.prog.fn_by_short.get(callee.value) is None:
                return ("struct", callee.value)
            q = self._resolve_fn_name(callee.value)
            if q:
                return ("fn", q)
            return ("builtin", callee.value)
        return ("value_expr", None)

    def _resolve_fn_name(self, dotted):
        if dotted in self.prog.fns:
            return dotted
        short = dotted.rsplit(".", 1)[-1]
        q = self.prog.fn_by_short.get(short)
        if q:
            # prefer module match when dotted has a module prefix
            if "." in dotted:
                modpart = dotted.rsplit(".", 1)[0].replace(".", "::")
                if q.rsplit("::", 1)[0] == modpart:
                    return q
                return q
            return q
        s = self.prog.fns.get(f"std::{dotted}")
        return s and f"std::{dotted}" or None

    def lower_par(self, fn, cur, expr, env, sym):
        """par [b0, b1, ...] -> entry -(parbegin)-> b0 -> b1 -> ... -> join.

        Each branch is its own block range, ends by storing its value
        into a result slot and jumping to the next branch (or join).
        Sequential execution (native, default interp) just flows
        through; the interp scheduler instead interleaves the ranges.
        """
        sp = expr.span
        if self._cur is not None:
            cur = self._cur
        join_bb = self.new_block(fn)
        entries = [self.new_block(fn) for _ in expr.items]
        result_slots = [self.fresh_slot(fn, f"__par{i}", "arc")
                        for i in range(len(expr.items))]
        begin = self.emit(fn, cur, {"op": "parbegin", "tasks": [], "join": join_bb,
                                    "span": sp})
        begin["tasks"] = [{"entry": bb, "slot": slot}
                          for bb, slot in zip(entries, result_slots)]
        if entries:
            self.set_term(fn, cur, {"kind": "jump", "to": entries[0]})
        for i, branch in enumerate(expr.items):
            self._cur = entries[i]
            val = self.lower_expr(fn, entries[i], branch, env, sym)
            end_bb = self._cur if self._cur is not None else entries[i]
            self.store_slot(fn, end_bb, result_slots[i], val, sp)
            nxt = entries[i + 1] if i + 1 < len(entries) else join_bb
            if fn["blocks"][str(end_bb)]["term"] is None:
                self.set_term(fn, end_bb, {"kind": "jump", "to": nxt})
        self._cur = join_bb
        dst = self.fresh_val(fn)
        self.emit(fn, join_bb, {"op": "parjoin", "dst": dst,
                                "slots": list(result_slots), "span": sp})
        return dst

    def lower_call(self, fn, cur, expr, env, sym, propagate=False):
        sp = expr.span
        callee = expr.a
        # Mutex(v) construction (level recorded by the checker)
        if callee.kind == "var" and callee.value == "Mutex" and callee.value not in env:
            v = self.lower_expr(fn, cur, expr.items[0], env, sym) if expr.items \
                else self.const(fn, cur, None, sp)
            dst = self.fresh_val(fn)
            level = self.checker.mutex_levels.get(sp.start, 0) if self.checker else 0
            self.emit(fn, cur, {"op": "mutexnew", "dst": dst, "val": v,
                                "level": int(level), "span": sp})
            return dst
        # Some(x) is the identity on values (Opt = raw value | None)
        if callee.kind == "var" and callee.value == "Some":
            if expr.items:
                return self.lower_expr(fn, cur, expr.items[0], env, sym, propagate)
            return self.const(fn, cur, None, sp)
        kind, name = self.resolve_callee(expr, env)
        if kind == "struct":
            fields = self.prog.struct_fields.get(name, [])
            dst = self.alloc(fn, cur, 32 + 16 * len(fields), "arc", sp)
            fvals = []
            for i, a in enumerate(expr.items):
                v = self.lower_expr(fn, cur, a, env, sym)
                fname = fields[i][0] if i < len(fields) else f"f{i}"
                fvals.append([fname, v])
            self.emit(fn, cur, {"op": "structlit", "dst": dst, "type": name,
                                "fields": fvals, "span": sp})
            return dst
        if kind == "method" and name == "poll":
            obj = self.lower_expr(fn, cur, callee.a, env, sym)
            if self._cur is not None:
                cur = self._cur
            dst = self.fresh_val(fn)
            rdy = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "taskpoll", "dst": dst, "ready": rdy,
                                "obj": obj, "span": sp})
            slot_r = self.fresh_slot(fn, "__pollres", "arc")
            join_bb = self.new_block(fn)
            pend_bb = self.new_block(fn)
            self.store_slot(fn, cur, slot_r, dst, sp)
            nv = self.const(fn, pend_bb, None, sp)
            self.store_slot(fn, pend_bb, slot_r, nv, sp)
            self.set_term(fn, pend_bb, {"kind": "jump", "to": join_bb})
            self.set_term(fn, cur, {"kind": "branch", "cond": rdy,
                                    "then": join_bb, "else": pend_bb})
            self._cur = join_bb
            return self.load_slot(fn, join_bb, slot_r, sp)
        if kind == "method" and name in ("lock", "unlock"):
            obj = self.lower_expr(fn, cur, callee.a, env, sym)
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": name, "dst": dst, "obj": obj, "span": sp})
            return dst
        if kind == "method" and name == "with_lock":
            obj = self.lower_expr(fn, cur, callee.a, env, sym)
            if self._cur is not None:
                cur = self._cur
            lockdst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "lock", "dst": lockdst, "obj": obj, "span": sp})
            vreg = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "fieldget", "dst": vreg, "obj": obj, "field": "value", "span": sp})
            fexpr = expr.items[0]
            fv = self.lower_expr(fn, cur, fexpr, env, sym)
            if self._cur is not None:
                cur = self._cur
            res = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "callval", "dst": res, "fn": fv, "args": [vreg], "propagate": False, "span": sp})
            self.emit(fn, cur, {"op": "fieldset", "obj": obj, "field": "value", "val": res, "span": sp})
            unlockdst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "unlock", "dst": unlockdst, "obj": obj, "span": sp})
            return res
        if kind == "method" and self.checker is not None and \
                sp.start in getattr(self.checker, "fn_field_calls", ()):
            fv = self.lower_expr(fn, cur, callee, env, sym)
            if self._cur is not None:
                cur = self._cur
            args = [self.lower_expr(fn, cur, a, env, sym) for a in expr.items]
            if self._cur is not None:
                cur = self._cur
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "callval", "dst": dst, "fn": fv, "args": args,
                                "propagate": propagate, "presult": self._presult, "span": sp})
            return dst
        if kind == "method":
            obj = self.lower_expr(fn, cur, callee.a, env, sym)
            args = [self.lower_expr(fn, cur, a, env, sym) for a in expr.items]
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "method", "dst": dst, "obj": obj, "method": name,
                                "args": args, "span": sp})
            return dst
        if kind == "value":
            fv = self.load_slot(fn, cur, env[name], sp)
            args = [self.lower_expr(fn, cur, a, env, sym) for a in expr.items]
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "callval", "dst": dst, "fn": fv, "args": args,
                                "propagate": propagate, "presult": self._presult, "span": sp})
            return dst
        if kind == "value_expr":
            fv = self.lower_expr(fn, cur, callee, env, sym)
            args = [self.lower_expr(fn, cur, a, env, sym) for a in expr.items]
            dst = self.fresh_val(fn)
            self.emit(fn, cur, {"op": "callval", "dst": dst, "fn": fv, "args": args,
                                "propagate": propagate, "presult": self._presult, "span": sp})
            return dst
        args = [self.lower_expr(fn, cur, a, env, sym) for a in expr.items]
        dst = self.fresh_val(fn)
        self.emit(fn, cur, {"op": "call", "dst": dst, "callee": name, "args": args,
                            "typeargs": list(expr.args), "propagate": propagate, "presult": self._presult,
                            "span": sp})
        return dst


def decl_slot_mode(p):
    return "~" if p.own == "~" else "own" if p.own == "own" else "arc"


def lower_program(prog, checker):
    lw = Lowerer(prog, checker)
    fns = lw.lower_program()
    for fn in fns.values():
        run_perceus_pass(fn)
        run_fuel_pass(fn)
    return fns


# ------------------------------------------------------------ passes
def _defs_uses(inst):
    """(defs, uses, escaping_uses, consuming_uses) as ValId lists."""
    op = inst.get("op")
    d = lambda *xs: [x for x in xs if x is not None]
    if op in ("const", "load", "alloc", "closure", "range", "len"):
        uses = []
        if op == "closure":
            uses = list(inst.get("captures", {}).values())
            return d(inst.get("dst")), uses, uses, []
        return d(inst.get("dst")), uses, [], []
    if op in ("listlit",):
        uses = list(inst.get("elems", []))
        return d(inst.get("dst")), uses, uses, []
    if op == "dictlit":
        uses = [x for pair in inst.get("pairs", []) for x in pair]
        return d(inst.get("dst")), uses, uses, []
    if op == "structlit":
        uses = [v for _, v in inst.get("fields", [])]
        return d(inst.get("dst")), uses, uses, []
    if op == "binop":
        return d(inst.get("dst")), d(inst.get("a"), inst.get("b")), [], []
    if op == "unop":
        return d(inst.get("dst")), d(inst.get("a")), [], []
    if op == "indexget":
        return d(inst.get("dst")), d(inst.get("arr"), inst.get("idx")), [], d(inst.get("arr"))
    if op == "fieldget":
        return d(inst.get("dst")), d(inst.get("obj")), [], d(inst.get("obj"))
    if op == "store":
        return [], d(inst.get("src")), d(inst.get("src")), []
    if op == "fieldset":
        uses = d(inst.get("obj"), inst.get("val"))
        return [], uses, d(inst.get("val")), d(inst.get("obj"))
    if op == "indexset":
        uses = d(inst.get("arr"), inst.get("idx"), inst.get("val"))
        return [], uses, d(inst.get("val")), d(inst.get("arr"))
    if op == "call":
        uses = list(inst.get("args", []))
        return d(inst.get("dst")), uses, uses, uses
    if op == "callval":
        uses = [inst.get("fn")] + list(inst.get("args", []))
        uses = [u for u in uses if u is not None]
        return d(inst.get("dst")), uses, uses, uses
    if op == "method":
        uses = ([inst.get("obj")] if inst.get("obj") is not None else []) + list(inst.get("args", []))
        return d(inst.get("dst")), uses, uses, uses
    if op == "tasknew":
        uses = list(inst.get("args", []))
        return d(inst.get("dst")), uses, uses, []
    if op == "taskpoll":
        return d(inst.get("dst"), inst.get("ready")), d(inst.get("obj")), d(inst.get("obj")), []
    if op == "taskcheck":
        uses = d(inst.get("obj"), inst.get("task"))
        return d(inst.get("dst"), inst.get("ready")), uses, uses, []
    if op == "taskawait":
        return d(inst.get("dst")), d(inst.get("obj")), d(inst.get("obj")), []
    if op == "taskdone":
        uses = d(inst.get("obj"), inst.get("src"))
        return [], uses, uses, []
    if op == "taskget":
        return d(inst.get("dst")), d(inst.get("obj")), d(inst.get("obj")), []
    if op == "taskset":
        uses = d(inst.get("obj"), inst.get("src"))
        return [], uses, uses, []
    if op == "contractcheck":
        return [], d(inst.get("val")), [], []
    if op == "snapcopy":
        return d(inst.get("dst")), d(inst.get("src")), d(inst.get("dst")), []
    if op == "optprop":
        return d(inst.get("dst")), d(inst.get("src")), [], []
    if op == "forceunwrap":
        return d(inst.get("dst")), d(inst.get("src")), [], []
    if op == "assert":
        return [], d(inst.get("cond")), [], []
    if op == "mockbegin":
        return [], d(inst.get("src")), d(inst.get("src")), []
    if op in ("refine", "fueltick", "mockend", "dup", "drop"):
        src = inst.get("src")
        return [], ([src] if src is not None else []), [], []
    if op == "reusealloc":
        return d(inst.get("dst")), d(inst.get("dead")), [], []
    return d(inst.get("dst")), [], [], []


def run_perceus_pass(fn):
    modes = {int(k): v for k, v in fn.get("val_modes", {}).items()}
    sizes = {int(k): v for k, v in fn.get("val_sizes", {}).items()}
    for blk in fn["blocks"].values():
        term = blk.get("term") or {}
        live = set()
        if term.get("kind") == "ret" and term.get("val") is not None:
            live.add(term["val"])
        if term.get("kind") == "branch" and term.get("cond") is not None:
            live.add(term["cond"])
        escaped: set = set()
        dead_by_size: dict = {}
        out_rev: list = []
        for inst in reversed(blk["insts"]):
            defs, uses, esc, consuming = _defs_uses(inst)
            # fuse Drop+Alloc into ReuseAlloc (forward: alloc reuses dead)
            if inst.get("op") == "alloc" and modes.get(inst.get("dst"), "arc") == "arc":
                lst = dead_by_size.get(inst.get("size"), [])
                if lst:
                    dead = lst.pop()
                    out_rev.append({"op": "reusealloc", "dst": inst["dst"],
                                    "dead": dead, "size": inst["size"],
                                    "span": inst.get("span")})
                    for dv in defs:
                        live.discard(dv)
                    continue
            # Drops for non-escaping last uses (emitted after inst, forward)
            for u in uses:
                if u in esc or u in live or u in escaped:
                    continue
                if modes.get(u, "arc") == "arc":
                    out_rev.append({"op": "drop", "val": u})
                    if u in sizes:
                        dead_by_size.setdefault(sizes[u], []).append(u)
            out_rev.append(inst)
            # Dups for consuming uses that stay live (emitted before inst)
            for u in consuming:
                if modes.get(u, "arc") == "arc" and u in live:
                    out_rev.append({"op": "dup", "val": u})
            escaped |= set(esc)
            for dv in defs:
                live.discard(dv)
            live |= set(uses)
        out_rev.reverse()
        blk["insts"] = out_rev
    return fn


def run_fuel_pass(fn):
    metered = {fn.get("entry", 0)}
    for blk in fn["blocks"].values():
        t = blk.get("term") or {}
        if t.get("kind") == "jump" and t.get("back"):
            metered.add(t["to"])
    for bid in metered:
        blk = fn["blocks"].get(str(bid))
        if blk is None:
            continue
        cost = max(1, len(blk["insts"]))
        # avoid double metering on re-run (cache reload safety)
        if blk["insts"] and blk["insts"][0].get("op") == "fueltick":
            continue
        blk["insts"].insert(0, {"op": "fueltick", "cost": cost, "span": None})
    return fn
