"""`rift mutate`: AST-guided mutation testing for agent-written tests.

Generates small, deterministic mutants of one symbol (relational and
arithmetic operator swaps, `and`/`or` flips, `!` removal, integer
literal +/-1) from AST byte spans, then runs the program's existing
test/prop suites (plus a property check of the mutated fn's own
contracts when it declares req/ens) against each mutant in memory.
Only surviving mutants are reported: each one is a boundary or branch
the current tests/contracts fail to pin down.

A mutant is killed by a parse/check failure, a failing test/prop, or a
contract violation under generated inputs. The original program must
pass its own suite first; otherwise mutation testing is meaningless
and we say so instead of reporting noise.
"""
from __future__ import annotations

import os

from .prove import _walk_nodes
from .runtime import Ctx, RiftTrap

_OP_SWAPS = {
    "<": "<=", "<=": "<", ">": ">=", ">=": ">",
    "==": "!=", "!=": "==",
    "+": "-", "-": "+", "*": "+",
    "and": "or", "or": "and",
}


def _load_modules(target, overrides=None):
    """Parse + prepare + Tier-0 check, optionally with per-file source
    overrides ({abspath or display: source}). Returns
    (prog, checker, files, diags); raises ValueError on parse failure."""
    from .cli import discover_files
    from .lexer import LexError
    from .parser import ParseError, parse_source
    from .types import prepare_program

    overrides = overrides or {}
    files = discover_files(target)
    modules = {}
    out_files = []
    for display, module, abspath, src in files:
        src = overrides.get(abspath) or overrides.get(display) or src
        out_files.append((display, module, abspath, src))
        try:
            fast = parse_source(src, module, display)
        except (LexError, ParseError) as e:
            raise ValueError(f"{display}:{e.span.line}:{e.span.col}: {e.code} {e.msg}")
        if module in modules:
            modules[module].imports.extend(fast.imports)
            modules[module].items.extend(fast.items)
        else:
            modules[module] = fast
    prog, checker = prepare_program(modules)
    return prog, checker, out_files, checker.check_program()


def _find_decl(prog, symbol):
    """(qname, decl, module) for a fn symbol by qualified or short name."""
    if symbol in prog.fns:
        sig = prog.fns[symbol]
        return symbol, sig.decl, symbol.split("::")[0]
    for mod, f in sorted(prog.modules.items()):
        for it in f.items:
            if type(it).__name__ == "FnDef" and it.kind == "fn" and it.name == symbol:
                return f"{mod}::{it.name}", it, mod
    return None, None, None


def collect_mutants(src, decl):
    """Deterministic mutants of `decl` as byte-span splices into `src`."""
    bsrc = src.encode("utf-8")
    out = []

    def add(span, repl, op):
        orig = bsrc[span.start:span.end].decode("utf-8", "replace")
        out.append({"start": span.start, "end": span.end, "repl": repl,
                    "orig": orig, "op": op,
                    "line": span.line if span else 0})

    for node in _walk_nodes([decl.reqs, decl.enss, decl.body]):
        kind = getattr(node, "kind", "")
        if kind == "binop" and node.value in _OP_SWAPS and node.span:
            want = _OP_SWAPS[node.value]
            if bsrc[node.span.start:node.span.end].decode("utf-8", "replace") == node.value:
                add(node.span, want, f"{node.value}->{want}")
        elif kind == "unop" and node.value == "!" and node.span:
            add(node.span, "", "!-remove")
        elif kind == "int" and node.span:
            orig = bsrc[node.span.start:node.span.end].decode("utf-8", "replace")
            try:
                v = int(orig)
            except ValueError:
                continue
            add(node.span, str(v + 1), "int+1")
            add(node.span, str(v - 1), "int-1")
    out.sort(key=lambda m: (m["start"], m["op"]))
    # dedupe identical splices (overlapping walks can see a node twice)
    seen, uniq = set(), []
    for m in out:
        key = (m["start"], m["end"], m["repl"])
        if key not in seen:
            seen.add(key)
            uniq.append(m)
    return uniq


def _run_suite(prog, checker, oracle=None):
    """Run test/prop items; returns list of failure labels ([] = pass).
    oracle=(qname, decl, sig) additionally property-checks the mutated
    fn's own contracts with generated inputs."""
    from .fuzz import run_prop
    from .interp import Machine
    from .rir import lower_program

    fns = lower_program(prog, checker)

    def make_machine(seed):
        ctx = Ctx(fuel=10_000_000, seed=int(seed), deterministic=True,
                  fs_root=os.getcwd(), net_allowed=False)
        return Machine(prog, fns, ctx, enforce_contracts=True)

    failures = []
    total = 0
    for mod, f in sorted(prog.modules.items()):
        for it in f.items:
            if type(it).__name__ != "FnDef" or it.kind not in ("test", "prop"):
                continue
            qname = f"{mod}::{it.name}"
            total += 1
            try:
                if it.kind == "test":
                    make_machine(0).call(qname, [])
                else:
                    ptys = [checker.tyref_to_ty(pp.ty) if pp.ty is not None else ("any",)
                            for pp in it.params]
                    res = run_prop(make_machine, prog, qname, iterations=50,
                                   seed=0, decl=it, param_tys=ptys)
                    if not res["ok"]:
                        failures.append(qname)
            except Exception:
                failures.append(qname)
    if oracle is not None:
        qname, decl, sig = oracle
        if decl is not None and (decl.reqs or decl.enss) and sig is not None:
            total += 1
            try:
                ptys = [pty for (_n, pty, _o, _s) in sig.params]
                res = run_prop(make_machine, prog, qname, iterations=50,
                               seed=0, decl=decl, param_tys=ptys)
                if not res["ok"]:
                    failures.append(qname + " (contract)")
            except Exception:
                failures.append(qname + " (contract)")
    return failures, total


def run_mutation(target=".", symbol=None, max_mutants=20):
    """Mutate `symbol` (or every fn when None) in `target` and run the
    suite against each mutant. Returns the report dict."""
    prog, checker, files, diags = _load_modules(target)
    if diags:
        raise ValueError("program has Tier-0 diagnostics; fix those first: "
                         + "; ".join(f"{d.id} {d.msg}" for d in diags[:3]))
    by_module = {module: (display, abspath, src) for display, module, abspath, src in files}

    if symbol:
        qname, decl, module = _find_decl(prog, symbol)
        if decl is None:
            raise KeyError(f"E091: symbol '{symbol}' not found")
        targets = [(qname, decl, module)]
        report_symbol = qname
    else:
        targets = []
        for mod, f in sorted(prog.modules.items()):
            for it in f.items:
                if type(it).__name__ == "FnDef" and it.kind == "fn":
                    targets.append((f"{mod}::{it.name}", it, mod))
        report_symbol = "*"

    base_failures, test_count = _run_suite(prog, checker)
    if base_failures:
        raise ValueError("original test suite fails "
                         f"({', '.join(base_failures)}); "
                         "mutation results would be meaningless")

    mutants = []
    for qname, decl, module in targets:
        display, abspath, src = by_module[module]
        sig = prog.fns.get(qname)
        for m in collect_mutants(src, decl):
            m = dict(m, symbol=qname, file=display, abspath=abspath, src=src, sig=sig)
            mutants.append(m)
    mutants = mutants[:max(0, int(max_mutants))]

    survived, killed = [], 0
    for m in mutants:
        bsrc = m["src"].encode("utf-8")
        mutated = (bsrc[:m["start"]] + m["repl"].encode("utf-8")
                   + bsrc[m["end"]:]).decode("utf-8")
        key = m["abspath"] or m["file"]
        try:
            mprog, mchecker, _f, mdiags = _load_modules(target, {key: mutated})
        except ValueError:
            killed += 1
            continue
        if mdiags:
            killed += 1
            continue
        try:
            failures, _n = _run_suite(mprog, mchecker,
                                      oracle=(m["symbol"], _find_decl(mprog, m["symbol"])[1],
                                              mprog.fns.get(m["symbol"])))
        except Exception:
            killed += 1
            continue
        if failures:
            killed += 1
        else:
            survived.append({"symbol": m["symbol"], "line": m["line"],
                             "orig": m["orig"], "mut": m["repl"], "op": m["op"]})
    report = {"ok": not survived, "symbol": report_symbol,
              "total": len(mutants), "killed": killed,
              "survived": survived, "tests_run": test_count}
    # No tests (and no req/ens contracts) covering the symbol: a
    # "survived" mutant then means nothing was watching, not that
    # a real test missed it — say so explicitly for agents.
    if test_count == 0 and not any(d.reqs or d.enss for _q, d, _m in targets):
        report["warning"] = "zero_tests_covering_symbol"
    return report
