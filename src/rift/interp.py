"""RIR interpreter — the v0.1 execution engine behind `rift run`/`test`.

Executes lowered RIR (never the AST) under a RiftCtx: coalesced fuel
ticks (E901), memory accounting (E902), capability dispatch through
the Ctx vtable (mocks, sandbox denial E903, .rlog record/replay).
"""
from __future__ import annotations

import json
import struct as _struct
import sys

from .contracts import _shallow, eval_contract
from .runtime import Ctx, MockHandler, RiftTrap, _freeze, _is_frozen, _thaw, fmt_value

sys.setrecursionlimit(100_000)

MAX_DEPTH = 1000
I64_MIN = -(2**63)
I64_MAX = 2**63 - 1
CAP_EFFECT = {"fs": "FS", "net": "Net", "http": "Net", "clock": "Clock",
              "rand": "Rand", "log": "Log", "io": "IO", "env": "IO"}

# @derive instance-method dispatch: method spelling -> generated suffix
DERIVE_METHOD_SUFFIX = {"eq": "eq", "equals": "eq", "hash": "hash",
                        "to_json": "to_json", "to_cli": "to_cli"}

# RIR ops that are preemption points for the cooperative par scheduler
_SCHED_OPS = {"call", "callval", "method", "lock", "unlock", "fueltick",
              "taskpoll", "taskawait", "taskcheck",
              "indexget", "indexset", "fieldget", "fieldset", "len"}


def _sched_desc(inst):
    op = inst.get("op")
    if op == "call":
        return f"call:{inst.get('callee')}"
    if op == "method":
        return f"method:{inst.get('method')}"
    return str(op)


class _ReturnNone(Exception):
    pass


class _ReturnValue(Exception):
    def __init__(self, value):
        self.value = value


def _as_result(v):
    if isinstance(v, dict) and v.get("__type__") == "Result":
        if v.get("tag") == "Ok":
            return (True, v.get("value"))
        if v.get("tag") == "Err":
            return (False, v.get("value"))
    return None


def _span_line(inst):
    """Line of an inst span (list [start,end,line,col] or Span), else None."""
    sp = inst.get("span")
    if isinstance(sp, (list, tuple)):
        return sp[2] if len(sp) > 2 else None
    return getattr(sp, "line", None)


def _blame_repr(v, _d=0):
    """Python repr() mirror for blame `val` fields (Rust val::repr_at):
    depth-capped, frozen dict keys thawed, __type__ markers kept."""
    if _d > 200:
        return "..."
    if v is None:
        return "None"
    if v is True:
        return "True"
    if v is False:
        return "False"
    if isinstance(v, float):
        return repr(v)
    if isinstance(v, str):
        return repr(v)
    if isinstance(v, (bytes, bytearray)):
        return repr(bytes(v))
    if isinstance(v, list):
        return "[" + ", ".join(_blame_repr(x, _d + 1) for x in v) + "]"
    if isinstance(v, dict):
        parts = []
        for k, x in v.items():
            tk = _thaw(k) if _is_frozen(k) else k
            parts.append(f"{_blame_repr(tk, _d + 1)}: {_blame_repr(x, _d + 1)}")
        return "{" + ", ".join(parts) + "}"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, tuple) and len(v) == 2 and v[0] == "__enum__":
        return f"('__enum__', {v[1]!r})"
    if isinstance(v, tuple) and len(v) == 3 and v[0] == "__closure__":
        return f"('__closure__', {v[1]!r}, {_blame_repr(v[2], _d + 1)})"
    if isinstance(v, range):
        return f"range({v.start}, {v.stop})"
    return repr(v)


class Machine:
    def __init__(self, prog, fns: dict, ctx: Ctx = None, enforce_contracts: bool = False):
        self.prog = prog
        self.fns = fns
        self.ctx = ctx or Ctx()
        self.enforce_contracts = enforce_contracts
        self.depth = 0
        self.sched_choices = None   # scripted task choices (verify exploration)
        self.sched_record = []      # [{task, runnable, event}] decisions of last run
        self._cur_task = None       # task id currently being stepped by _sched_par
        self._blame_ring = []       # causal blame slice (last 16 events)

    # ------------------------------------------------------------ blame
    def _blame_rec(self, entry):
        if self.ctx.blame:
            self._blame_ring.append(entry)
            while len(self._blame_ring) > 16:
                self._blame_ring.pop(0)

    def _blame_attach(self, t):
        if self.ctx.blame and self._blame_ring:
            t.attach_blame(list(self._blame_ring))

    # ------------------------------------------------------------ entry
    def call(self, symbol: str, args: list):
        """Call by qualified name, short name, or builtin dotted name."""
        fn = self.fns.get(symbol)
        if fn is None:
            q = self.prog.fn_by_short.get(symbol) if self.prog else None
            fn = self.fns.get(q) if q else None
            symbol = q or symbol
        try:
            if fn is None:
                return self.call_builtin(symbol, args, [], symbol, None, propagate=False)
            return self.execute(fn, args)
        except RiftTrap as t:
            self._blame_attach(t)
            raise

    def call_checked(self, symbol: str, args: list):
        q = symbol if symbol in self.fns else \
            (self.prog.fn_by_short.get(symbol) if self.prog else None) or symbol
        sig = self.prog.fns.get(q) if self.prog else None
        decl = sig.decl if sig else None
        if decl is None or not (decl.reqs or decl.enss):
            return self.call(q, args)
        env = {p.name: v for p, v in zip(decl.params, args)}
        for r in decl.reqs:
            try:
                eval_contract(r, env, q, "req")
            except RiftTrap as t:
                self._blame_attach(t)
                raise
        from .contracts import make_old_env
        old = make_old_env(decl.enss, env, q)
        result = self.call(q, args)
        env2 = dict(env)
        env2["res"] = result
        env2["__old__"] = old
        for e in decl.enss:
            try:
                eval_contract(e, env2, q, "ens")
            except RiftTrap as t:
                self._blame_attach(t)
                raise
        return result

    def execute(self, fn, args, captures=None):
        gen = self.execute_gen(fn, args, captures)
        try:
            while True:
                next(gen)
        except StopIteration as stop:
            return stop.value

    def execute_gen(self, fn, args, captures=None):
        """Generator form of execute: yields ("sched", desc) at RIR
        scheduling points (also inside callees, via yield-from) so the
        cooperative par scheduler can preempt at any call/lock/cap op.
        Returns the function value via StopIteration.value."""
        ctx = self.ctx
        sym = fn.get("symbol", "?")
        if fn.get("extern"):
            # extern fn: native-only. Without an active Unsafe.mock this
            # is a loud E904, never a silent stub result.
            fname = sym.rsplit("::", 1)[-1]
            handler = None
            for eff, h in reversed(getattr(ctx, "mocks", [])):
                if eff == "Unsafe":
                    handler = h
                    break
            if handler is None:
                raise RiftTrap("E904",
                               f"extern fn '{fname}' requires a native build "
                               f"(or Unsafe.mock in tests)", sym)
            fnval = handler.map.get(fn["extern"])
            if fnval is None:
                fnval = handler.map.get(fname)
            if fnval is None:
                raise RiftTrap("E905",
                               f"mock !Unsafe miss: no entry for '{fn['extern']}'",
                               sym, fallible=True)
            return self._call_value(fnval, list(args), sym, False)
        if self.depth > MAX_DEPTH:
            raise RiftTrap("E163", "call depth exceeded (possible unbounded recursion)", sym)
        self.depth += 1
        try:
            regs: dict = {}
            slots: dict = dict(captures or {})
            for slot, v in zip(fn.get("param_slots", []), args):
                slots[slot] = v
            result = yield from self._exec_gen(fn, regs, slots, sym, fn.get("entry", 0))
            return result
        finally:
            self.depth -= 1

    # ------------------------------------------------------------ scheduler
    def _sched_active(self):
        return self.sched_choices is not None or self.ctx.trace_mode != 0

    def _choose_task(self, runnable, step):
        ctx = self.ctx
        if ctx.trace_mode == 2 and ctx.replay_log:
            i = ctx.replay_idx
            while i < len(ctx.replay_log):
                entry = ctx.replay_log[i]
                if entry.get("eff") == "@sched":
                    ctx.replay_idx = i + 1
                    t = entry.get("task")
                    return t if t in runnable else runnable[0]
                i += 1
            return runnable[0]
        if self.sched_choices is not None:
            if step < len(self.sched_choices) and self.sched_choices[step] in runnable:
                return self.sched_choices[step]
            return runnable[0]
        if ctx.trace_mode == 1:
            t = runnable[step % len(runnable)]
            ctx.trace.append({"eff": "@sched", "op": "switch", "task": t, "result": t})
            return t
        return runnable[0]

    def _sched_par(self, fn, regs, slots, sym, inst):
        """Cooperatively run par branch block-ranges sharing regs/slots.

        Default (run/test): sequential branch order, matching native.
        Record (.rlog trace_mode=1): round-robin, choices appended to
        the trace.  Replay (trace_mode=2): choices consumed from the
        log.  Verify exploration: sched_choices scripts the picks and
        sched_record captures every decision for DFS branching.
        Contended locks block (wait events); any unlock wakes waiters
        (the lock op re-checks).  All-blocked is a deadlock (E166).
        """
        tasks = inst.get("tasks", [])
        if not tasks:
            return
        entries = [t["entry"] for t in tasks]
        join = inst.get("join")
        # Each branch gen stops at the *next* branch entry (its fall-
        # through terminator) or at the join block for the last branch.
        gens = [self._exec_gen(fn, regs, slots, sym, t["entry"],
                               frozenset({entries[i + 1] if i + 1 < len(entries) else join}))
                for i, t in enumerate(tasks)]
        if not self._sched_active():
            for g in gens:
                try:
                    while True:
                        next(g)
                except StopIteration:
                    pass
            return
        unfinished = list(range(len(tasks)))
        blocked: dict = {}
        last_ev: dict = {}
        step = 0
        while unfinished:
            runnable = [t for t in unfinished if t not in blocked]
            if not runnable:
                raise RiftTrap("E166", "deadlock: all par branches blocked on locks", sym,
                               detail={"deadlock": sorted(blocked)})
            tid = self._choose_task(runnable, step)
            self.sched_record.append({"task": tid, "runnable": list(runnable),
                                      "event": last_ev.get(tid)})
            prev_task = self._cur_task
            self._cur_task = tid
            try:
                ev = next(gens[tid])
            except StopIteration:
                self._cur_task = prev_task
                unfinished.remove(tid)
                blocked.pop(tid, None)
                step += 1
                continue
            self._cur_task = prev_task
            if isinstance(ev, tuple) and ev and ev[0] == "wait":
                blocked[tid] = ev[1]
            elif isinstance(ev, tuple) and len(ev) > 1 and ev[1] == "unlock":
                blocked.clear()
            last_ev[tid] = ev[1] if isinstance(ev, tuple) and len(ev) > 1 else ev
            yield ev
            step += 1

    def _poll_task_gen(self, t, sym):
        """Advance a task by one poll slice (to its next await or done).

        Returns (ready, value).  Scheduling points inside the poll fn
        propagate to the cooperative scheduler via yield-from.  A
        reentrant poll of a running task reports pending without
        advancing it.
        """
        if not (isinstance(t, dict) and t.get("__type__") == "Task"):
            raise RiftTrap("E167", "poll/await of non-task value", sym)
        if t.get("done"):
            return True, t.get("result")
        if t.get("running"):
            return False, None
        pfn = self.fns.get(t.get("poller"))
        if pfn is None:
            raise RiftTrap("E162", f"missing poll fn {t.get('poller')}", sym)
        slots = t["slots"]
        _sn = t.get("state_slot") or "__tstate"
        slots[_sn] = t.get("state", 0)
        psym = pfn.get("symbol", t.get("poller"))
        t["running"] = True
        try:
            yield from self._exec_gen(pfn, {}, slots, psym, pfn.get("entry", 0))
        finally:
            t["running"] = False
        t["state"] = slots.get(_sn, t.get("state", 0))
        if t.get("done"):
            return True, t.get("result")
        return False, None

    def _await_task_gen(self, t, sym):
        """Drive a task to completion (non-async `await`): poll it;
        while it is suspended on a dependency, poll the dependency."""
        if not (isinstance(t, dict) and t.get("__type__") == "Task"):
            raise RiftTrap("E167", "await of non-task value", sym)
        while True:
            ready, val = yield from self._poll_task_gen(t, sym)
            if ready:
                return val
            # poll the deepest not-done waiter in the dependency chain
            w = t
            seen = set()
            while (isinstance(w, dict) and isinstance(w.get("waiting"), dict)
                   and w["waiting"].get("__type__") == "Task"
                   and not w["waiting"].get("done")
                   and id(w["waiting"]) not in seen):
                seen.add(id(w))
                w = w["waiting"]
            if w is not t:
                yield from self._poll_task_gen(w, sym)
            if self._sched_active():
                yield ("sched", "await")

    def _exec_gen(self, fn, regs, slots, sym, start_bid, stop_bids=frozenset()):
        ctx = self.ctx
        sizes = {int(k): v for k, v in fn.get("val_sizes", {}).items()}
        freed: set = set()
        blocks = fn["blocks"]
        bid = start_bid
        try:
            while True:
                if bid in stop_bids:
                    return None
                blk = blocks.get(str(bid))
                if blk is None:
                    raise RiftTrap("E199", f"missing block {bid}", sym)
                _jumped = False
                for inst in blk["insts"]:
                    op = inst.get("op")
                    if op == "fueltick":
                        ctx.charge_fuel(inst.get("cost", 1), sym)
                    elif op == "const":
                        v = inst.get("val")
                        if isinstance(v, list) and len(v) == 2 and v[0] == "__enum__":
                            v = ("__enum__", v[1])
                        if type(v) is int and not (I64_MIN <= v <= I64_MAX):
                            raise RiftTrap("E152", "integer overflow", sym,
                                           detail={"value": v})
                        regs[inst["dst"]] = v
                    elif op == "load":
                        regs[inst["dst"]] = slots.get(inst["slot"])
                    elif op == "store":
                        if ctx.blame:
                            self._blame_rec({
                                "ev": "store", "sym": sym, "slot": inst["slot"],
                                "val": _blame_repr(regs.get(inst["src"]))[:80],
                                "line": _span_line(inst)})
                        slots[inst["slot"]] = regs.get(inst["src"])
                    elif op == "alloc":
                        ctx.charge_mem(inst.get("size", 32), sym)
                        regs[inst["dst"]] = None
                    elif op == "reusealloc":
                        ctx.charge_mem(inst.get("size", 32), sym)
                        regs[inst["dst"]] = None
                    elif op == "dup":
                        pass
                    elif op == "contractcheck":
                        # native-only guard; interpreter enforces via
                        # call_checked/_call (keeps one authority)
                        pass
                    elif op == "snapcopy":
                        regs[inst["dst"]] = _shallow(regs.get(inst.get("src")))
                    elif op == "drop":
                        v = inst.get("val")
                        if v in sizes and v not in freed:
                            freed.add(v)
                            ctx.free_mem(sizes[v])
                    elif op == "listlit":
                        regs[inst["dst"]] = [regs.get(e) for e in inst.get("elems", [])]
                    elif op == "dictlit":
                        d = {}
                        for kk, vv in inst.get("pairs", []):
                            d[_freeze(regs.get(kk))] = regs.get(vv)
                        regs[inst["dst"]] = d
                    elif op == "structlit":
                        d = {"__type__": inst.get("type")}
                        for fname, fv in inst.get("fields", []):
                            d[fname] = regs.get(fv)
                        regs[inst["dst"]] = d
                    elif op == "indexget":
                        arr = regs.get(inst["arr"])
                        idx = regs.get(inst["idx"])
                        regs[inst["dst"]] = self._index_get(arr, idx, inst, sym)
                    elif op == "indexset":
                        arr = regs.get(inst["arr"])
                        idx = regs.get(inst["idx"])
                        if isinstance(arr, dict):
                            arr[_freeze(idx)] = regs.get(inst["val"])
                        elif isinstance(arr, (list, str, bytes, range)) \
                                and isinstance(idx, int) and idx < 0:
                            raise RiftTrap("E150",
                                           f"index out of bounds: {idx} (len {len(arr)})",
                                           sym, detail={"index": idx, "len": len(arr)})
                        else:
                            try:
                                arr[idx] = regs.get(inst["val"])
                            except Exception as e:
                                raise RiftTrap("E150", f"index set failed: {e}", sym)
                    elif op == "fieldget":
                        obj = regs.get(inst["obj"])
                        f = inst.get("field")
                        if isinstance(obj, dict) and f in obj:
                            regs[inst["dst"]] = obj[f]
                        else:
                            raise RiftTrap("E151", f"no field '{f}' on {fmt_value(obj)[:60]}", sym)
                    elif op == "fieldset":
                        obj = regs.get(inst["obj"])
                        if isinstance(obj, dict):
                            obj[inst.get("field")] = regs.get(inst["val"])
                        else:
                            raise RiftTrap("E151", f"field set on non-struct {fmt_value(obj)[:60]}", sym)
                    elif op == "len":
                        regs[inst["dst"]] = len(regs.get(inst["obj"]))
                    elif op == "binop":
                        regs[inst["dst"]] = self._binop(inst.get("bin"),
                                                        regs.get(inst["a"]),
                                                        regs.get(inst["b"]), sym)
                    elif op == "unop":
                        v = regs.get(inst["a"])
                        if inst.get("un") == "!":
                            regs[inst["dst"]] = not v
                        elif type(v) is int:
                            if v == I64_MIN:
                                raise RiftTrap("E152", "integer overflow", sym)
                            regs[inst["dst"]] = -v
                        else:
                            regs[inst["dst"]] = -v
                    elif op == "range":
                        lo = int(regs.get(inst["lo"]))
                        hi = int(regs.get(inst["hi"]))
                        # lazy range: O(1) memory; fuel bounds iteration
                        ctx.charge_mem(64, sym)
                        regs[inst["dst"]] = range(lo, hi + 1 if inst.get("incl") else hi)
                    elif op == "resultunwrap":
                        v = regs.get(inst["src"])
                        rv = _as_result(v)
                        if rv is not None and not rv[0]:
                            raise _ReturnValue(v)
                        regs[inst["dst"]] = rv[1] if rv else v
                    elif op == "optprop":
                        v = regs.get(inst["src"])
                        if v is None:
                            raise _ReturnNone()
                        regs[inst["dst"]] = v
                    elif op == "forceunwrap":
                        v = regs.get(inst["src"])
                        if v is None:
                            raise RiftTrap("E150", "force-unwrap (!) of None", sym)
                        regs[inst["dst"]] = v
                    elif op == "assert":
                        if not regs.get(inst["cond"]):
                            raise RiftTrap("E170", "assertion failed", sym, detail={
                                "bindings": self._bindings(slots)})
                    elif op == "mockbegin":
                        src = regs.get(inst.get("src"))
                        cap = inst.get("cap") or "FS"
                        mapping = src if isinstance(src, dict) else {}
                        ctx.push_mock(cap, MockHandler(cap, mapping))
                    elif op == "mockend":
                        ctx.pop_mock(inst.get("cap") or "FS")
                    elif op == "refine":
                        self._refine_check(inst, regs.get(inst["src"]), sym)
                    elif op == "closure":
                        caps = {slot: regs.get(v) for slot, v in inst.get("captures", {}).items()}
                        regs[inst["dst"]] = ("__closure__", inst.get("fn"), caps)
                    elif op == "call":
                        if ctx.blame:
                            self._blame_rec({
                                "ev": "call", "sym": sym,
                                "callee": inst.get("callee") or "",
                                "line": _span_line(inst)})
                        args_v = [regs.get(a) for a in inst.get("args", [])]
                        regs[inst["dst"]] = yield from self._call_gen(
                            inst.get("callee"), args_v,
                            inst.get("typeargs") or [],
                            bool(inst.get("propagate")), sym,
                            bool(inst.get("presult")))
                    elif op == "callval":
                        fv = regs.get(inst.get("fn"))
                        args_v = [regs.get(a) for a in inst.get("args", [])]
                        regs[inst["dst"]] = yield from self._call_value_gen(
                            fv, args_v, sym, bool(inst.get("propagate")),
                            bool(inst.get("presult")))
                    elif op == "mutexnew":
                        regs[inst["dst"]] = {"__type__": "Mutex",
                                              "value": regs.get(inst.get("val")),
                                              "locked": False,
                                              "level": inst.get("level", 0)}
                    elif op == "lock":
                        m = regs.get(inst["obj"])
                        if not (isinstance(m, dict) and m.get("__type__") == "Mutex"):
                            raise RiftTrap("E166", "lock of non-mutex value", sym)
                        if self._sched_active():
                            # Cooperative blocking: wait while another
                            # task holds it; the scheduler wakes us on
                            # the next unlock event.  Re-entrant lock by
                            # the owning task is still an error.
                            while m.get("locked") and m.get("owner") != self._cur_task:
                                yield ("wait", id(m))
                        if m.get("locked"):
                            raise RiftTrap("E166", "mutex already locked (deadlock)", sym,
                                           detail={"level": m.get("level")})
                        m["locked"] = True
                        m["owner"] = self._cur_task
                        regs[inst["dst"]] = None
                    elif op == "unlock":
                        m = regs.get(inst["obj"])
                        if not (isinstance(m, dict) and m.get("__type__") == "Mutex"):
                            raise RiftTrap("E166", "unlock of non-mutex value", sym)
                        if not m.get("locked"):
                            raise RiftTrap("E166", "unlock of unlocked mutex", sym,
                                           detail={"level": m.get("level")})
                        m["locked"] = False
                        m["owner"] = None
                        regs[inst["dst"]] = None
                    elif op == "tasknew":
                        _slots = {}
                        for _nm, _a in zip(inst.get("slots", []), inst.get("args", [])):
                            _slots[_nm] = regs.get(_a)
                        _t = {"__type__": "Task", "poller": inst.get("poller"),
                              "slots": _slots, "state": 0, "done": False,
                              "running": False, "result": None, "waiting": None,
                              "state_slot": inst.get("state_slot") or "__tstate"}
                        _slots[inst.get("task_slot")] = _t
                        _slots[_t["state_slot"]] = 0
                        regs[inst["dst"]] = _t
                    elif op == "taskpoll":
                        _rdy, _val = yield from self._poll_task_gen(regs.get(inst["obj"]), sym)
                        regs[inst["dst"]] = _val
                        regs[inst["ready"]] = _rdy
                    elif op == "taskawait":
                        regs[inst["dst"]] = yield from self._await_task_gen(regs.get(inst["obj"]), sym)
                    elif op == "taskcheck":
                        _in = regs.get(inst["obj"])
                        _out = regs.get(inst["task"])
                        if isinstance(_in, dict) and _in.get("__type__") == "Task" and _in.get("done"):
                            regs[inst["dst"]] = _in.get("result")
                            regs[inst["ready"]] = True
                        else:
                            if isinstance(_out, dict) and _out.get("__type__") == "Task":
                                _out["waiting"] = _in
                            regs[inst["dst"]] = None
                            regs[inst["ready"]] = False
                    elif op == "taskdone":
                        _t = regs.get(inst["obj"])
                        if isinstance(_t, dict) and _t.get("__type__") == "Task":
                            _t["done"] = True
                            _t["result"] = regs.get(inst["src"])
                            _t["waiting"] = None
                    elif op == "taskget":
                        _t = regs.get(inst["obj"])
                        _sl = _t.get("slots") if isinstance(_t, dict) else None
                        regs[inst["dst"]] = _sl.get(inst.get("name")) if isinstance(_sl, dict) else None
                    elif op == "taskset":
                        _t = regs.get(inst["obj"])
                        if isinstance(_t, dict) and isinstance(_t.get("slots"), dict):
                            _t["slots"][inst.get("name")] = regs.get(inst["src"])
                    elif op == "parbegin":
                        if self._sched_active():
                            yield from self._sched_par(fn, regs, slots, sym, inst)
                            bid = inst["join"]
                            _jumped = True
                            break
                    elif op == "parjoin":
                        regs[inst["dst"]] = [slots.get(s) for s in inst.get("slots", [])]
                    elif op == "method":
                        obj = regs.get(inst["obj"])
                        args_v = [regs.get(a) for a in inst.get("args", [])]
                        regs[inst["dst"]] = self._method(obj, inst.get("method"), args_v, sym)
                    else:
                        raise RiftTrap("E199", f"unknown RIR op '{op}'", sym)
                    if op != "parbegin" and self._sched_active() and op in _SCHED_OPS:
                        yield ("sched", _sched_desc(inst))
                if _jumped:
                    continue
                term = blk.get("term") or {"kind": "ret", "val": None}
                if term.get("kind") == "ret":
                    tv = term.get("val")
                    return regs.get(tv) if tv is not None else None
                elif term.get("kind") == "jump":
                    bid = term["to"]
                elif term.get("kind") == "branch":
                    _then = bool(regs.get(term["cond"]))
                    if ctx.blame:
                        self._blame_rec({"ev": "branch", "sym": sym,
                                         "val": "then" if _then else "else"})
                    bid = term["then"] if _then else term["else"]
                else:
                    raise RiftTrap("E199", f"bad terminator {term}", sym)
        except _ReturnValue as rv:
            return rv.value
        except _ReturnNone:
            return None
        # NOTE: depth is incremented/decremented by execute_gen
        # only. (An earlier _exec_gen finally also decremented,
        # netting -1 per call: the counter drifted negative under
        # repeated deep calls, E163 went inert, and the Python
        # interpreter eventually blew the C stack. Balanced now;
        # MAX_DEPTH fires at true nesting depth in both engines.)

    # ------------------------------------------------------------ helpers
    def _bindings(self, slots):
        out = {}
        for slot, v in slots.items():
            name = slot.rsplit("#", 1)[0]
            out[name] = fmt_value(v)[:80]
        return dict(list(out.items())[:24])

    def _index_get(self, arr, idx, inst, sym):
        if isinstance(arr, dict):
            fidx = _freeze(idx)
            try:
                found = fidx in arr
            except TypeError:
                found = False
            if found:
                return arr[fidx]
            if inst.get("elided"):
                return None
            raise RiftTrap("E150", f"key not found: {idx!r}", sym)
        try:
            i = int(idx)
        except Exception:
            raise RiftTrap("E150", f"index is not an integer: {fmt_value(idx)!r}", sym)
        if isinstance(arr, (list, str, bytes, range)):
            # Negative indices trap E150 even when the checker marked
            # the index elided (`i < len` proves no lower bound);
            # never fall through to Python's wrap-around semantics.
            if i < 0 or (not inst.get("elided") and i >= len(arr)):
                raise RiftTrap("E150", f"index out of bounds: {i} (len {len(arr)})", sym,
                               detail={"index": i, "len": len(arr)})
            try:
                return arr[i]
            except IndexError:
                raise RiftTrap("E150", f"index out of bounds: {i} (len {len(arr)})", sym,
                               detail={"index": i, "len": len(arr)})
        raise RiftTrap("E150", f"cannot index {fmt_value(arr)[:60]}", sym)

    def _binop(self, op, a, b, sym):
        if type(a) is int and type(b) is int:
            if op in ("+", "-", "*"):
                r = a + b if op == "+" else a - b if op == "-" else a * b
                if not (I64_MIN <= r <= I64_MAX):
                    raise RiftTrap("E152", "integer overflow", sym, detail={"op": op})
                return r
            if op == "/":
                if b == 0:
                    raise RiftTrap("E152", "division by zero", sym)
                if a == I64_MIN and b == -1:
                    raise RiftTrap("E152", "integer overflow", sym)
                q = abs(a) // abs(b)
                return -q if (a < 0) != (b < 0) else q
            if op == "%":
                if b == 0:
                    raise RiftTrap("E152", "division by zero", sym)
                q = abs(a) // abs(b)
                if (a < 0) != (b < 0):
                    q = -q
                return a - q * b
            if op == "&":
                return a & b
            if op == "^":
                return a ^ b
        try:
            if op == "+":
                return a + b
            if op == "-":
                return a - b
            if op == "*":
                return a * b
            if op == "/":
                if b == 0:
                    raise RiftTrap("E152", "division by zero", sym)
                if isinstance(a, int) and isinstance(b, int):
                    return a // b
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
            if op == "and":
                return bool(a) and bool(b)
            if op == "or":
                return bool(a) or bool(b)
            if op == "&":
                return a & b
            if op == "^":
                return a ^ b
        except RiftTrap:
            raise
        except Exception as e:
            raise RiftTrap("E153", f"bad operands for '{op}': {e}", sym)
        raise RiftTrap("E199", f"unknown binop '{op}'", sym)

    def _refine_check(self, inst, v, sym):
        lo, hi, min_len = inst.get("lo"), inst.get("hi"), inst.get("min_len") or 0
        if lo is not None and isinstance(v, (int, float)) and not isinstance(v, bool):
            if v < lo or v > hi:
                raise RiftTrap("E112", f"refined type '{inst.get('name')}' violated at runtime: {v} outside {lo}..={hi}",
                               sym, detail={"value": v, "lo": lo, "hi": hi})
        if min_len and isinstance(v, (str, list, bytes)) and len(v) < min_len:
            raise RiftTrap("E112", f"refined type '{inst.get('name')}' violated: len {len(v)} < {min_len}",
                           sym, detail={"len": len(v)})

    def _execute_checked_gen(self, fn, qname, args):
        if self.enforce_contracts and self.prog is not None:
            sig = self.prog.fns.get(qname)
            decl = sig.decl if sig else None
            if decl is not None and getattr(decl, "is_async", False):
                result = yield from self.execute_gen(fn, args)
                return result
            if decl is not None and (decl.reqs or decl.enss):
                env = {pn: v for pn, v in zip(fn.get("params", []), args)}
                for r in decl.reqs:
                    eval_contract(r, env, qname, "req")
                from .contracts import make_old_env
                old_snap = make_old_env(decl.enss, env, qname)
                result = yield from self.execute_gen(fn, args)
                env2 = dict(env)
                env2["res"] = result
                env2["__old__"] = old_snap
                for e in decl.enss:
                    eval_contract(e, env2, qname, "ens")
                return result
        result = yield from self.execute_gen(fn, args)
        return result

    def _execute_maybe_checked(self, fn, qname, args):
        gen = self._execute_checked_gen(fn, qname, args)
        try:
            while True:
                next(gen)
        except StopIteration as stop:
            return stop.value

    def _call(self, callee, args, typeargs, propagate, sym, presult=False):
        try:
            fn = self.fns.get(callee)
            if fn is not None:
                return self._execute_maybe_checked(fn, callee, args)
            if callee and callee.startswith("std::"):
                return self.call_builtin(callee[5:], args, typeargs, sym, None, propagate=False, presult=presult)
            if callee:
                q = self.prog.fn_by_short.get(callee.rsplit(".", 1)[-1]) if self.prog else None
                if q and q in self.fns:
                    return self._execute_maybe_checked(self.fns[q], q, args)
            return self.call_builtin(callee, args, typeargs, sym, None, propagate=False, presult=presult)
        except RiftTrap as t:
            if presult and t.fallible:
                return {"__type__": "Result", "tag": "Err",
                        "value": {"code": t.code, "msg": t.msg}}
            if propagate and t.fallible:
                raise _ReturnNone()
            if not t.sym:
                t.sym = sym
            raise

    def _call_gen(self, callee, args, typeargs, propagate, sym, presult=False):
        """Yield-from form of _call for user functions (preemption
        points inside callees propagate to the scheduler)."""
        try:
            fn = self.fns.get(callee)
            if fn is not None:
                result = yield from self._execute_checked_gen(fn, callee, args)
                return result
            if callee and callee.startswith("std::"):
                return self.call_builtin(callee[5:], args, typeargs, sym, None, propagate=False, presult=presult)
            if callee:
                q = self.prog.fn_by_short.get(callee.rsplit(".", 1)[-1]) if self.prog else None
                if q and q in self.fns:
                    result = yield from self._execute_checked_gen(self.fns[q], q, args)
                    return result
            return self.call_builtin(callee, args, typeargs, sym, None, propagate=False, presult=presult)
        except RiftTrap as t:
            if presult and t.fallible:
                return {"__type__": "Result", "tag": "Err",
                        "value": {"code": t.code, "msg": t.msg}}
            if propagate and t.fallible:
                raise _ReturnNone()
            if not t.sym:
                t.sym = sym
            raise

    def _call_value_gen(self, fv, args, sym, propagate, presult=False):
        try:
            if isinstance(fv, tuple) and len(fv) == 3 and fv[0] == "__closure__":
                lfn = self.fns.get(fv[1])
                if lfn is None:
                    raise RiftTrap("E162", f"missing closure fn {fv[1]}", sym)
                result = yield from self.execute_gen(lfn, args, captures=fv[2])
                return result
            raise RiftTrap("E162", f"value is not callable: {fmt_value(fv)[:60]}", sym)
        except RiftTrap as t:
            if presult and t.fallible:
                return {"__type__": "Result", "tag": "Err",
                        "value": {"code": t.code, "msg": t.msg}}
            if propagate and t.fallible:
                raise _ReturnNone()
            raise

    def _call_value(self, fv, args, sym, propagate, presult=False):
        try:
            if isinstance(fv, tuple) and len(fv) == 3 and fv[0] == "__closure__":
                lfn = self.fns.get(fv[1])
                if lfn is None:
                    raise RiftTrap("E162", f"missing closure fn {fv[1]}", sym)
                return self.execute(lfn, args, captures=fv[2])
            raise RiftTrap("E162", f"value is not callable: {fmt_value(fv)[:60]}", sym)
        except RiftTrap as t:
            if presult and t.fallible:
                return {"__type__": "Result", "tag": "Err",
                        "value": {"code": t.code, "msg": t.msg}}
            if propagate and t.fallible:
                raise _ReturnNone()
            raise

    def _method(self, obj, method, args, sym):
        if method == "len":
            try:
                return len(obj)
            except TypeError:
                raise RiftTrap("E153", f"len() on {fmt_value(obj)[:40]}", sym)
        if method in ("push", "append"):
            if isinstance(obj, list):
                obj.append(args[0] if args else None)
                return None
            raise RiftTrap("E153", "push on non-list", sym)
        if method == "pop":
            if isinstance(obj, list):
                return obj.pop() if obj else None
            if isinstance(obj, str):
                return obj[-1] if obj else None
            raise RiftTrap("E153", "pop on non-list", sym)
        if method == "slice":
            lo = int(args[0]) if len(args) > 0 else 0
            hi = int(args[1]) if len(args) > 1 else len(obj)
            if isinstance(obj, (list, str)):
                n = len(obj)
                lo = min(max(lo, 0), n)
                hi = min(max(hi, 0), n)
                return obj[lo:hi] if hi > lo else obj[0:0]
            raise RiftTrap("E153", "slice on non-collection", sym)
        if method == "filter":
            pred = args[0] if args else None
            return [x for x in obj if self._call_value(pred, [x], sym, False)]
        if method == "map":
            fnv = args[0] if args else None
            return [self._call_value(fnv, [x], sym, False) for x in obj]
        if method == "sum":
            total = 0
            for x in obj:
                total = self._binop("+", total, x, sym)
            return total
        if method == "iter":
            if isinstance(obj, dict):
                return [_thaw(k) for k in obj]
            return list(obj)
        if method in ("is_ok", "is_err", "unwrap_or"):
            rv = _as_result(obj)
            if rv is None:
                raise RiftTrap("E153", f"{method} on non-Result", sym)
            if method == "is_ok":
                return rv[0]
            if method == "is_err":
                return not rv[0]
            return rv[1] if rv[0] else (args[0] if args else None)
        if method == "insert":
            if isinstance(obj, dict):
                key = _freeze(args[0]) if args else None
                val = args[1] if len(args) > 1 else True
                existed = key in obj
                obj[key] = val
                return not existed
            raise RiftTrap("E153", "insert on non-dict", sym)
        if method == "add":
            if isinstance(obj, dict):
                if args:
                    obj[_freeze(args[0])] = True
                return None
            raise RiftTrap("E153", "add on non-dict", sym)
        if method == "remove":
            if isinstance(obj, dict):
                key = _freeze(args[0]) if args else None
                existed = key in obj
                if existed:
                    del obj[key]
                return existed
            raise RiftTrap("E153", "remove on non-dict", sym)
        if method == "contains":
            if isinstance(obj, dict):
                return (_freeze(args[0]) in obj) if args else False
            return (args[0] in obj) if args else False
        if method == "keys":
            return [_thaw(k) for k in obj.keys()] if isinstance(obj, dict) else []
        if method == "values":
            return list(obj.values()) if isinstance(obj, dict) else []
        if method == "get":
            if isinstance(obj, dict) and obj.get("__type__") == "Mutex" and not args:
                return obj.get("value")
            if isinstance(obj, dict):
                if not args:
                    return None
                return obj.get(_freeze(args[0]), args[1] if len(args) > 1 else None)
            return None
        if method == "set" and isinstance(obj, dict) and obj.get("__type__") == "Mutex":
            obj["value"] = args[0] if args else None
            return None
        if method == "join":
            sep = args[0] if args else ""
            return str(sep).join(fmt_value(x) for x in obj)
        if method == "split":
            sep = args[0] if args else None
            return str(obj).split(sep) if sep else str(obj).split()
        if method == "upper":
            return str(obj).upper()
        if method == "lower":
            return str(obj).lower()
        if method == "strip":
            return str(obj).strip()
        if method == "trim":
            return str(obj).strip()
        if method in DERIVE_METHOD_SUFFIX:
            suffix = DERIVE_METHOD_SUFFIX[method]
            tnames = []
            if isinstance(obj, dict):
                if obj.get("__type__"):
                    tnames = [obj["__type__"]]
            elif isinstance(obj, tuple) and len(obj) == 2 and obj[0] == "__enum__" and self.prog:
                tnames = [n for n, vs in self.prog.enums.items() if obj[1] in vs]
            for tname in tnames:
                want = f"::{tname}__{suffix}"
                for q in sorted(self.fns):
                    if q.endswith(want):
                        return self._call(q, [obj] + list(args), [], False, sym)
        raise RiftTrap("E162", f"unknown method '.{method}' on {fmt_value(obj)[:40]}", sym)

    # ------------------------------------------------------------ hash
    def _hash_value(self, v, sym):
        """Deterministic FNV-1a over a canonical tagged encoding.

        Mirrored byte-for-byte by the C runtime (``hash_value`` in
        cgen.py), so @derive(Hash) agrees on every backend.  The
        result is masked to 63 bits to fit the signed i64 Val.
        """
        h = [14695981039346656037]

        def feed(bts):
            for b in bts:
                h[0] ^= b
                h[0] = (h[0] * 1099511628211) & ((1 << 64) - 1)

        def feed_u64(x):
            feed((x & ((1 << 64) - 1)).to_bytes(8, "little"))

        def feed_str(s):
            b = s.encode("utf-8")
            feed_u64(len(b))
            feed(b)

        def val(x):
            if x is None:
                feed(b"\x00")
            elif isinstance(x, bool):
                feed(b"\x01")
                feed(b"\x01" if x else b"\x00")
            elif isinstance(x, int):
                feed(b"\x02")
                feed_u64(x)
            elif isinstance(x, float):
                feed(b"\x03")
                feed(_struct.pack("<d", x))
            elif isinstance(x, str):
                feed(b"\x04")
                feed_str(x)
            elif isinstance(x, (bytes, bytearray)):
                feed(b"\x05")
                feed_u64(len(x))
                feed(bytes(x))
            elif isinstance(x, tuple) and len(x) == 2 and x[0] == "__enum__":
                feed(b"\x08")
                feed_str(str(x[1]))
            elif isinstance(x, (list, tuple, range)):
                feed(b"\x06")
                seq = list(x)
                feed_u64(len(seq))
                for e in seq:
                    val(e)
            elif isinstance(x, dict):
                feed(b"\x07")
                feed_str(str(x.get("__type__", "dict")))
                items = [(k, v) for k, v in x.items() if k != "__type__"]
                feed_u64(len(items))
                for k, v in items:
                    feed_str(str(k))
                    val(v)
            else:
                raise RiftTrap("E153", f"hash: unsupported value {fmt_value(x)[:40]}", sym)

        val(v)
        return h[0] & ((1 << 63) - 1)

    # ------------------------------------------------------------ builtins
    def call_builtin(self, name, args, typeargs, sym, span, propagate=False, presult=False):
        ctx = self.ctx
        try:
            return self._builtin(name, args, typeargs, sym)
        except RiftTrap as t:
            if presult and t.fallible:
                return {"__type__": "Result", "tag": "Err",
                        "value": {"code": t.code, "msg": t.msg}}
            if propagate and t.fallible:
                raise _ReturnNone()
            if not t.sym:
                t.sym = sym
            raise

    def _builtin(self, name, args, typeargs, sym):
        ctx = self.ctx
        if name is None:
            raise RiftTrap("E162", "missing callee", sym)
        if name == "Ok":
            return {"__type__": "Result", "tag": "Ok", "value": args[0] if args else None}
        if name == "Err":
            return {"__type__": "Result", "tag": "Err", "value": args[0] if args else None}
        if name == "print":
            if ctx.trace_mode == 2:
                ctx.out.append(fmt_value(args[0] if args else ""))
                return ctx.dispatch("IO", "print", tuple(args), sym)
            ctx.dispatch("IO", "print", tuple(args), sym)
            return None
        if name == "len":
            return len(args[0]) if args else 0
        if name == "hash":
            return self._hash_value(args[0] if args else None, sym)
        if name == "redact":
            v = args[0] if args else None
            if isinstance(v, str):
                return "***"
            if isinstance(v, (bytes, bytearray)):
                return b"***"
            return "***" if isinstance(v, (int, float)) and not isinstance(v, bool) else v
        if name == "str":
            return fmt_value(args[0] if args else "")
        if name == "abort":
            ctx.dispatch("Unsafe", "abort", tuple(args), sym)
            raise RiftTrap("E161", f"abort: {fmt_value(args[0] if args else '')}", sym)
        if name == "env":
            return ctx.dispatch("IO", "env", tuple(args), sym)
        if name == "json.encode":
            return json.dumps(self._to_json(args[0] if args else None),
                              separators=(",", ":"), ensure_ascii=False)
        if name == "json.decode":
            return self._json_decode(args[0] if args else "", typeargs, sym)
        if "." in name:
            base, op = name.rsplit(".", 1)
            eff = CAP_EFFECT.get(base)
            if eff:
                if name == "log.info":
                    return ctx.dispatch("Log", "info", tuple(args), sym)
                if name == "json.encode":
                    return json.dumps(self._to_json(args[0] if args else None),
                                      separators=(",", ":"), ensure_ascii=False)
                if name == "json.decode":
                    return self._json_decode(args[0] if args else "", typeargs, sym)
                return ctx.dispatch(eff, op, tuple(args), sym)
        # short builtin names that map onto caps (e.g. read(path) style)
        raise RiftTrap("E162", f"unknown builtin '{name}'", sym)

    # ---- json ----------------------------------------------------------
    def _to_json(self, v):
        if isinstance(v, tuple) and len(v) == 2 and v[0] == "__enum__":
            return v[1]
        if isinstance(v, dict):
            return {str(k): self._to_json(x) for k, x in v.items() if k != "__type__"}
        if isinstance(v, (list, tuple, range)):
            return [self._to_json(x) for x in v]
        if isinstance(v, (bytes, bytearray)):
            return v.decode("utf-8", "replace")
        return v

    def _json_decode(self, raw, typeargs, sym):
        try:
            data = json.loads(raw if isinstance(raw, str) else fmt_value(raw))
        except Exception as e:
            raise RiftTrap("E160", f"json.decode failed: {e}", sym, fallible=True)
        tname = typeargs[0] if typeargs else None
        return self._to_rift(data, tname)

    def _to_rift(self, v, tname):
        if tname is None:
            if isinstance(v, list):
                return [self._to_rift(x, None) for x in v]
            return v
        if tname.startswith("[") and tname.endswith("]"):
            inner = tname[1:-1].strip()
            if isinstance(v, list):
                return [self._to_rift(x, inner) for x in v]
            return self._to_rift(v, inner)
        if self.prog and tname in self.prog.struct_fields and isinstance(v, dict):
            out = {"__type__": tname}
            fmap = dict(self.prog.struct_fields[tname])
            for k, val in v.items():
                ft = fmap.get(k)
                if ft is not None and ft[0] == "enum" and isinstance(val, str):
                    out[k] = ("__enum__", val)
                elif ft is not None and ft[0] == "opt" and ft[1][0] == "enum" and isinstance(val, str):
                    out[k] = ("__enum__", val)
                else:
                    out[k] = self._to_rift(val, self._ty_name(ft)) if ft else self._to_rift(val, None)
            return out
        if self.prog and tname in self.prog.enums and isinstance(v, str):
            return ("__enum__", v)
        if isinstance(v, list):
            return [self._to_rift(x, None) for x in v]
        return v

    def _ty_name(self, ty):
        if ty is None:
            return None
        k = ty[0]
        if k == "struct":
            return ty[1]
        if k == "list":
            inner = self._ty_name(ty[1])
            return f"[{inner}]" if inner else "[]"
        if k == "opt":
            return self._ty_name(ty[1])
        if k == "refined":
            return self._ty_name(ty[1])
        return None
