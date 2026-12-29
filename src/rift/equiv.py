"""Differential equivalence (`@equiv` / `rift equiv`).

Tier-1: seeded prop-style fuzzing feeding identical inputs to the
old and new fn, each on a fresh identical deterministic machine
(same seed, no ambient mocks — the two calls face exactly the
same effect world), comparing return value (interp equality),
trap code, and captured output lines. Inputs must satisfy both
fns' reqs. A divergence is greedily shrunk with the fuzz
candidate generator. Tier-2 (Z3, in prove.prove_equiv) proves
value-equivalence over the modelled subset or yields a concrete
counterexample, which callers confirm through this module.
"""
import random

from .fuzz import _bounds, _find_decl, _reqs_hold, _shrink_candidates, gen_value
from .interp import RiftTrap, fmt_value


def resolve_qname(prog, name, prefer_module=None):
    """Resolve a user fn reference to a qualified `mod::fn` name.

    Accepts `mod::fn`, `mod.fn`, a bare fn name in prefer_module,
    or a bare fn name unique across the program. Returns None when
    not found (or ambiguous without a preferred module)."""
    if not name:
        return None
    cand = name.replace(".", "::") if name.count(".") == 1 and "::" not in name else name
    if cand in prog.fns:
        return cand
    if prefer_module:
        q = f"{prefer_module}::{cand}"
        if q in prog.fns:
            return q
    hits = [q for q in prog.fns if q.rsplit("::", 1)[-1] == cand]
    return hits[0] if len(hits) == 1 else None


def _equiv_gen(ty, rng, prog, depth=0):
    """gen_value with wide ints recentered around 0 a third of the
    time: gen_value's window is anchored at the type's lo bound
    ([lo, lo+10000] for i64), which never exercises mid-range
    behaviour (x > 5) that equivalence checking cares about."""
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


def _param_tys(prog, qname, decl):
    sig = prog.fns.get(qname)
    tys = [pty for (_n, pty, _o, _s) in sig.params] if sig else []
    return list(tys) + [("any",)] * max(0, len(decl.params) - len(tys))


def _reqs_ok(decl, args, qname):
    env = {p.name: v for p, v in zip(decl.params, args)}
    try:
        return bool(_reqs_hold(decl, env, qname))
    except RiftTrap:
        return False
    except Exception:
        return False


def _outcome(make_machine, qname, args):
    """Run one call on a fresh machine. Returns (kind, payload, out)
    with kind in value|trap|invalid; payload is the value, or
    (code, msg) for traps. E171 req traps mean the input is
    outside the callee's precondition: invalid, not divergence."""
    machine = make_machine(12345)
    before = len(machine.ctx.out)
    try:
        v = machine.call_checked(qname, list(args))
    except RiftTrap as t:
        out = list(machine.ctx.out[before:])
        if t.code == "E171" and t.detail.get("kind") == "req":
            return ("invalid", None, out)
        return ("trap", (t.code, t.msg), out)
    return ("value", v, list(machine.ctx.out[before:]))


def _differs(a, b):
    if a[0] == "invalid" or b[0] == "invalid":
        return False
    if a[0] != b[0]:
        return True
    if a[0] == "trap":
        if a[1][0] != b[1][0]:
            return True
    elif not (a[1] == b[1]):
        return True
    return a[2] != b[2]


def _diverges(make_machine, prog, old_q, new_q, old_decl, new_decl, args):
    if not _reqs_ok(old_decl, args, old_q):
        return None
    if not _reqs_ok(new_decl, args, new_q):
        return None
    oa = _outcome(make_machine, old_q, args)
    ob = _outcome(make_machine, new_q, args)
    if _differs(oa, ob):
        return (oa, ob)
    return None


def _outcome_str(o):
    if o[0] == "value":
        return fmt_value(o[1])
    if o[0] == "trap":
        return f"trap {o[1][0]}: {o[1][1]}"
    return "invalid"


def _local_candidates(v, ty):
    """Equiv-local shrink steps the shared generator lacks: step
    halves/neighbours toward 0 for ints (the shared candidates are
    lo-anchored for wide ints and never converge mid-range)."""
    if not isinstance(v, int) or isinstance(v, bool):
        return []
    lo = hi = None
    if ty and ty[0] == "int":
        lo, hi = _bounds(ty)
    elif ty and ty[0] == "refined" and ty[1][0] == "int":
        lo, hi = ty[2]
    out = []
    for cand in (0, 1, -1, v // 2, v - 1, v + 1):
        if cand == v:
            continue
        if lo is not None and not (lo <= cand <= hi):
            continue
        if cand not in out:
            out.append(cand)
    return out


def _shrink_to(make_machine, prog, old_q, new_q, old_decl, new_decl,
               param_tys, args):
    best = list(args)
    pair = _diverges(make_machine, prog, old_q, new_q, old_decl, new_decl, best)
    improved = True
    rounds = 0
    while improved and rounds < 60:
        improved = False
        rounds += 1
        for idx in range(len(best)):
            pty = param_tys[idx] if idx < len(param_tys) else None
            cands = _local_candidates(best[idx], pty) + \
                list(_shrink_candidates(best[idx], pty, prog))
            for cand in cands:
                cur = best[idx]
                # int steps must strictly approach 0, otherwise
                # v+1-style candidates oscillate (7 -> 6 -> 7 ...)
                if isinstance(cur, int) and not isinstance(cur, bool) \
                        and isinstance(cand, int) and not isinstance(cand, bool) \
                        and abs(cand) >= abs(cur):
                    continue
                trial = list(best)
                trial[idx] = cand
                got = _diverges(make_machine, prog, old_q, new_q,
                                old_decl, new_decl, trial)
                if got is not None:
                    best, pair = trial, got
                    improved = True
                    break
    return best, pair


def check_pair_on_args(make_machine, prog, old_q, new_q, args):
    """Confirm a concrete input diverges. Returns (old_str, new_str)
    outcome renderings, or None when the pair agrees (or the input
    is outside either fn's reqs)."""
    old_decl = _find_decl(prog, old_q)
    new_decl = _find_decl(prog, new_q)
    if old_decl is None or new_decl is None:
        return None
    got = _diverges(make_machine, prog, old_q, new_q, old_decl, new_decl, list(args))
    if got is None:
        return None
    return (_outcome_str(got[0]), _outcome_str(got[1]))


def run_equiv_fuzz(make_machine, prog, old_q, new_q, iterations=200, seed=0):
    """Tier-1 differential fuzz. Returns a dict:
    {old, new, status: equivalent|divergent|error, iterations,
     skipped, counterexample: [fmt...]|None,
     old_outcome, new_outcome}."""
    out = {"old": old_q, "new": new_q, "status": "equivalent",
           "iterations": iterations, "skipped": 0,
           "counterexample": None, "old_outcome": None, "new_outcome": None}
    old_decl = _find_decl(prog, old_q)
    new_decl = _find_decl(prog, new_q)
    if old_decl is None or new_decl is None:
        out["status"] = "error"
        out["error"] = (f"equiv target not found: "
                        f"{old_q if old_decl is None else new_q}")
        return out
    if len(old_decl.params) != len(new_decl.params):
        out["status"] = "error"
        out["error"] = (f"signature mismatch: '{old_q}' takes "
                        f"{len(old_decl.params)} params, '{new_q}' takes "
                        f"{len(new_decl.params)}")
        return out
    param_tys = _param_tys(prog, old_q, old_decl)
    rng = random.Random(seed)
    for it in range(iterations):
        args = [_equiv_gen(param_tys[i] if i < len(param_tys) else ("any",),
                           rng, prog)
                for i in range(len(old_decl.params))]
        got = _diverges(make_machine, prog, old_q, new_q,
                        old_decl, new_decl, args)
        if got is None:
            if not _reqs_ok(old_decl, args, old_q) or not _reqs_ok(new_decl, args, new_q):
                out["skipped"] += 1
            continue
        best, pair = _shrink_to(make_machine, prog, old_q, new_q,
                                old_decl, new_decl, param_tys, args)
        out["status"] = "divergent"
        out["iterations"] = it + 1
        out["counterexample"] = [fmt_value(v) for v in best]
        out["counterexample_values"] = best
        out["old_outcome"] = _outcome_str(pair[0])
        out["new_outcome"] = _outcome_str(pair[1])
        if pair[0][2] != pair[1][2]:
            out["old_out"] = pair[0][2]
            out["new_out"] = pair[1][2]
        return out
    return out


def run_equiv(make_machine, prog, old_q, new_q, prove=False,
              iterations=200, seed=0):
    """Full equivalence verdict for one pair as a JSON-able payload.

    With prove=True, Tier-2 runs first: `proved` settles it; a
    `refuted` model counterexample is only believed once the
    interpreter reproduces the divergence on those concrete
    inputs (models can name inputs outside the req domain);
    anything else falls through to Tier-1 fuzz. Status is one of
    proved|equivalent|divergent|refuted|error."""
    payload = {"old": old_q, "new": new_q, "status": "unknown",
               "tier2": None, "iterations": iterations, "skipped": 0,
               "counterexample": None, "old_outcome": None,
               "new_outcome": None}
    if prove:
        from .prove import prove_equiv
        eq = prove_equiv(prog, old_q, new_q)
        payload["tier2"] = eq["status"]
        if eq["status"] == "proved":
            payload["status"] = "proved"
            payload["iterations"] = 0
            return payload
        if eq["status"] == "refuted":
            cx_args = eq.get("counterexample_args")
            conf = None
            if cx_args is not None and all(v is not None for v in cx_args):
                conf = check_pair_on_args(make_machine, prog, old_q, new_q, cx_args)
            if conf is not None:
                # Report the shrunk counterexample: deterministic
                # across engines regardless of the solver's model.
                od = _find_decl(prog, old_q)
                nd = _find_decl(prog, new_q)
                ptys = _param_tys(prog, old_q, od)
                best, pair = _shrink_to(make_machine, prog, old_q, new_q,
                                        od, nd, ptys, list(cx_args))
                payload["status"] = "refuted"
                payload["counterexample"] = [fmt_value(v) for v in best]
                payload["old_outcome"] = _outcome_str(pair[0])
                payload["new_outcome"] = _outcome_str(pair[1])
                if pair[0][2] != pair[1][2]:
                    payload["old_out"] = pair[0][2]
                    payload["new_out"] = pair[1][2]
                return payload
    fz = run_equiv_fuzz(make_machine, prog, old_q, new_q, iterations, seed)
    payload["iterations"] = fz["iterations"]
    payload["skipped"] = fz["skipped"]
    if fz["status"] == "error":
        payload["status"] = "error"
        payload["error"] = fz["error"]
        return payload
    payload["status"] = fz["status"]
    if fz["status"] == "divergent":
        payload["counterexample"] = fz["counterexample"]
        payload["old_outcome"] = fz["old_outcome"]
        payload["new_outcome"] = fz["new_outcome"]
        if "old_out" in fz:
            payload["old_out"] = fz["old_out"]
            payload["new_out"] = fz["new_out"]
    return payload
