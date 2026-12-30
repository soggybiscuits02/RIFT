"""Tier-1 verification: property fuzzing with delta-shrinking and
bounded state exploration for `verify` blocks.

Generators are driven by the declared signature types; `req` clauses
filter generated inputs (violating inputs are skipped, not failures);
a failing input is greedily shrunk to a minimal counterexample.
"""
from __future__ import annotations

import random
import string

from .contracts import ContractViolation, eval_contract
from .runtime import Ctx, RiftTrap, fmt_value


def _bounds(ty):
    if ty and ty[0] == "refined" and ty[1][0] == "int":
        return ty[2]
    if ty and ty[0] == "int":
        bits = ty[2]
        if ty[1]:
            return (-(1 << (bits - 1)), (1 << (bits - 1)) - 1)
        return (0, (1 << bits) - 1)
    return (0, 1000)


def gen_value(ty, rng: random.Random, prog, depth=0):
    if ty is None or ty[0] == "any" or ty[0] == "var":
        return rng.randint(0, 100)
    k = ty[0]
    if k == "refined":
        base = ty[1]
        if base[0] == "int":
            lo, hi = ty[2]
            return rng.randint(lo, hi)
        if base[0] == "str":
            n = max(ty[3], 1)
            return "".join(rng.choice(string.ascii_lowercase) for _ in range(n + rng.randint(0, 3)))
        return gen_value(base, rng, prog, depth)
    if k == "int":
        lo, hi = _bounds(ty)
        hi_c = min(hi, lo + 10_000)
        choice = rng.random()
        if choice < 0.15:
            return lo
        if choice < 0.3:
            return hi_c
        if choice < 0.4:
            return lo + 1 if lo + 1 <= hi_c else lo
        return rng.randint(lo, hi_c)
    if k == "float":
        return round(rng.uniform(-100, 100), 3)
    if k == "bool":
        return rng.random() < 0.5
    if k == "str":
        n = rng.randint(0, 8)
        return "".join(rng.choice(string.ascii_lowercase + "012") for _ in range(n))
    if k == "bytes":
        return bytes(rng.randint(0, 255) for _ in range(rng.randint(0, 8)))
    if k == "list":
        if depth > 2:
            return []
        return [gen_value(ty[1], rng, prog, depth + 1) for _ in range(rng.randint(0, 5))]
    if k == "dict":
        if depth > 2:
            return {}
        out = {}
        for _ in range(rng.randint(0, 3)):
            kk = gen_value(ty[1], rng, prog, depth + 1)
            vv = gen_value(ty[2], rng, prog, depth + 1)
            try:
                if kk not in out:
                    out[kk] = vv
            except TypeError:
                pass
        return out
    if k == "set":
        if depth > 2:
            return {}
        out = {}
        for _ in range(rng.randint(0, 3)):
            kk = gen_value(ty[1], rng, prog, depth + 1)
            try:
                out[kk] = True
            except TypeError:
                pass
        return out
    if k == "result":
        if rng.random() < 0.5:
            return {"__type__": "Result", "tag": "Ok",
                    "value": gen_value(ty[1], rng, prog, depth + 1)}
        return {"__type__": "Result", "tag": "Err",
                "value": gen_value(ty[2], rng, prog, depth + 1)}
    if k == "opt":
        return None if rng.random() < 0.4 else gen_value(ty[1], rng, prog, depth + 1)
    if k == "enum":
        variants = ty[2] or ("A",)
        return ("__enum__", rng.choice(list(variants)))
    if k == "struct":
        out = {"__type__": ty[1]}
        for fname, fty in prog.struct_fields.get(ty[1], []):
            out[fname] = gen_value(fty, rng, prog, depth + 1)
        return out
    if k == "vec":
        return [gen_value(ty[1], rng, prog, depth + 1) for _ in range(ty[2])]
    if k == "void":
        return None
    return rng.randint(0, 100)


def _shrink_candidates(v, ty, prog):
    """Yield simpler values than v (delta-debugging candidates)."""
    if isinstance(v, bool):
        yield False
        return
    if isinstance(v, int):
        lo, _hi = _bounds(ty if ty and ty[0] in ("int", "refined") else ("int", False, 64))
        cands = []
        x = v
        while x != lo and abs(x - lo) > 1:
            x = lo + (x - lo) // 2
            cands.append(x)
        cands += [lo, lo + 1] if lo + 1 < v else [lo]
        seen = set()
        for c in cands:
            if c != v and c not in seen:
                seen.add(c)
                yield c
        return
    if isinstance(v, float):
        for c in (0.0, round(v / 2, 6), 1.0, -1.0):
            if c != v:
                yield c
        return
    if isinstance(v, str):
        seen = set()
        for c in (v[:len(v) // 2], v[:-1] if v else v, "", "a"):
            if c != v and c not in seen:
                seen.add(c)
                yield c
        return
    if isinstance(v, list):
        if v:
            yield v[:-1]
            yield v[1:]
            yield []
            elem_ty = ty[1] if ty and ty[0] == "list" else None
            for idx_i, elem in enumerate(v):
                for c in _shrink_candidates(elem, elem_ty, prog):
                    nv = list(v)
                    nv[idx_i] = c
                    yield nv
        return
    if isinstance(v, dict):
        for kk in list(v.keys()):
            if kk == "__type__":
                continue
            nv = dict(v)
            del nv[kk]
            yield nv
        return


def _reqs_hold(decl, env, sym):
    for r in decl.reqs:
        try:
            eval_contract(r, env, sym, "req")
        except ContractViolation as e:
            if e.detail.get("kind") == "req":
                return False
            raise
    return True


def _find_decl(prog, qname):
    short = qname.rsplit("::", 1)[-1]
    for mod, f in prog.modules.items():
        for it in f.items:
            if type(it).__name__ == "FnDef" and it.name == short:
                return it
    return None


def run_prop(make_machine, prog, qname: str, iterations: int = 200, seed: int = 0,
             decl=None, param_tys=None):
    """make_machine(seed) -> Machine with fresh Ctx. Returns result dict."""
    sig = prog.fns.get(qname)
    if decl is None:
        decl = (sig.decl if sig else None) or _find_decl(prog, qname)
    if decl is None:
        return {"ok": False, "error": f"prop target '{qname}' not found"}
    if param_tys is None:
        if sig is not None:
            param_tys = [pty for (_n, pty, _o, _s) in sig.params]
        else:
            param_tys = []
    param_tys = list(param_tys) + [("any",)] * max(0, len(decl.params) - len(param_tys))
    rng = random.Random(seed)
    machine = make_machine(seed)
    skipped = 0
    for it in range(iterations):
        args = [gen_value(param_tys[i] if i < len(param_tys) else ('any',), rng, prog) for i in range(len(decl.params))]
        env = {p.name: v for p, v in zip(decl.params, args)}
        try:
            if not _reqs_hold(decl, env, qname):
                skipped += 1
                continue
        except RiftTrap:
            skipped += 1
            continue
        try:
            machine.call_checked(qname, args)
        except RiftTrap as trap:
            if trap.code == "E171" and trap.detail.get("kind") == "req":
                skipped += 1
                continue
            counter = _shrink(make_machine, prog, qname, decl, param_tys, args, trap)
            return {"ok": False, "iterations": it + 1, "skipped": skipped,
                    "counterexample": [fmt_value(v) for v in counter[0]],
                    "counterexample_values": counter[0],
                    "error": f"{trap.code}: {trap.msg}",
                    "blame": trap.detail.get("blame"),
                    "bindings": trap.detail.get("bindings", {})}
    return {"ok": True, "iterations": iterations, "skipped": skipped}


def _fails(make_machine, prog, qname, decl, param_tys, args):
    env = {p.name: v for p, v in zip(decl.params, args)}
    try:
        if not _reqs_hold(decl, env, qname):
            return False
    except RiftTrap:
        return False
    machine = make_machine(12345)
    try:
        machine.call_checked(qname, list(args))
        return False
    except RiftTrap as t:
        if t.code == "E171" and t.detail.get("kind") == "req":
            return False  # invalid input (callee precondition), not a failure
        return True


def _shrink(make_machine, prog, qname, decl, param_tys, args, trap):
    best = list(args)
    improved = True
    rounds = 0
    while improved and rounds < 60:
        improved = False
        rounds += 1
        for idx_i in range(len(best)):
            pty = param_tys[idx_i] if idx_i < len(param_tys) else None
            for cand in _shrink_candidates(best[idx_i], pty, prog):
                trial = list(best)
                trial[idx_i] = cand
                if _fails(make_machine, prog, qname, decl, param_tys, trial):
                    best = trial
                    improved = True
                    break
    return best, trap


def _has_branching(record):
    return any(len(r.get("runnable", [])) > 1 for r in record)


def _explore_schedules(make_machine, qname, seed, max_schedules=64):
    """Bounded DFS over cooperative-scheduler choices for one seed.

    Returns (trap, record, nodes) on the first failing interleaving,
    else (None, None, nodes)."""
    stack = [[]]
    nodes = 0
    while stack and nodes < max_schedules:
        prefix = stack.pop()
        machine = make_machine(seed)
        machine.sched_choices = list(prefix)
        machine.sched_record = []
        nodes += 1
        try:
            machine.call(qname, [])
        except RiftTrap as trap:
            return trap, machine.sched_record, nodes
        rec = machine.sched_record
        for idx in range(len(prefix), len(rec)):
            runnable = rec[idx].get("runnable", [])
            chosen = rec[idx].get("task")
            alts = [t for t in runnable if t != chosen]
            if alts:
                base = [r["task"] for r in rec[:idx]]
                for alt in reversed(alts):
                    stack.append(base + [alt])
                break
    return None, None, nodes


def _shrink_schedule(make_machine, qname, seed, choices):
    """Shortest prefix of the failing choice list that still fails."""
    for k in range(len(choices)):
        machine = make_machine(seed)
        machine.sched_choices = list(choices[:k])
        machine.sched_record = []
        try:
            machine.call(qname, [])
        except RiftTrap:
            return list(choices[:k]), machine.sched_record
    machine = make_machine(seed)
    machine.sched_choices = list(choices)
    machine.sched_record = []
    try:
        machine.call(qname, [])
    except RiftTrap:
        return list(choices), machine.sched_record
    return list(choices), []


def run_verify(make_machine, qname: str, seeds=range(16)):
    """Bounded exploration: run the verify body under many deterministic
    seeds (rand/clock are seeded in Ctx, so this explores distinct
    finite-state trajectories).  When the body contains `par`, also
    DFS-explore scheduler interleavings (bounded preemption via the
    cooperative scheduler) and shrink any failing schedule to the
    shortest context-switch prefix."""
    explored = 0
    for s in seeds:
        machine = make_machine(int(s))
        machine.sched_choices = []      # sequential order, but record decisions
        machine.sched_record = []
        try:
            machine.call(qname, [])
            explored += 1
        except RiftTrap as trap:
            return {"ok": False, "states": explored, "seed": int(s),
                    "error": f"{trap.code}: {trap.msg}",
                    "blame": trap.detail.get("blame"),
                    "bindings": trap.detail.get("bindings", {})}
        if _has_branching(machine.sched_record):
            trap, record, nodes = _explore_schedules(
                make_machine, qname, int(s))
            explored += nodes
            if trap is not None:
                choices = [r["task"] for r in record]
                short, srecord = _shrink_schedule(
                    make_machine, qname, int(s), choices)
                schedule = [[r["task"], r.get("event")] for r in srecord]
                return {"ok": False, "states": explored, "seed": int(s),
                        "error": f"{trap.code}: {trap.msg}",
                        "blame": trap.detail.get("blame"),
                        "bindings": trap.detail.get("bindings", {}),
                        "schedule": schedule, "choices": short}
    return {"ok": True, "states": explored}
