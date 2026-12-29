"""Content-addressed item store: `rift map`, `rift slice`, `rift patch`.

Top-level items always start at column 0 in canonical RIFT, so symbol
byte-spans are exact and never overlap — patching by symbol with an
expected-hash guard (E090) eliminates the line/indentation corruption
agents hit with textual diffs.
"""
from __future__ import annotations

import hashlib
import json
import os
from dataclasses import dataclass, field

from .lexer import LexError, lex


def content_hash(text: str) -> str:
    return hashlib.blake2b(text.encode("utf-8"), digest_size=16).hexdigest()


def short_hash(text: str) -> str:
    return "b2_" + content_hash(text)[:8]


@dataclass
class IndexedItem:
    symbol: str                 # "mod::name"
    module: str
    file: str                   # display path
    abspath: str
    kind: str                   # fn|type|enum|test
    name: str
    signature: str              # header (+contracts) only
    full_source: str
    byte_span: tuple            # (start, end) in file bytes (utf-8 offsets)
    ast_hash: str
    deps: set = field(default_factory=set)


class ItemStore:
    def __init__(self):
        self.files: dict = {}          # abspath -> source text
        self.display: dict = {}        # abspath -> display path
        self.items: dict = {}          # symbol -> IndexedItem

    def index_file(self, module: str, display: str, abspath: str, src: str):
        toks = lex(src)
        bsrc = src.encode("utf-8")
        self.files[abspath] = src
        self.display[abspath] = display
        self.items = {k: v for k, v in self.items.items() if v.abspath != abspath}
        depth = 0
        i = 0
        while i < len(toks):
            t = toks[i]
            if t.kind == "Indent":
                depth += 1
                i += 1
                continue
            if t.kind == "Dedent":
                depth = max(0, depth - 1)
                i += 1
                continue
            if t.kind == "KwUse" and depth == 0:
                while i < len(toks) and toks[i].kind != "Newline":
                    i += 1
                i += 1
                continue
            if depth == 0 and t.kind in ("At", "KwPub", "KwFn", "KwType",
                                         "KwEnum", "KwTest", "KwProp") or \
                    (depth == 0 and t.kind == "Ident" and t.value in ("verify", "extern")):
                i = self._index_item(toks, i, module, display, abspath, bsrc)
                continue
            i += 1

    def _index_item(self, toks, idx, module, display, abspath, bsrc):
        item_start = toks[idx].span.start
        is_extern = toks[idx].kind == "Ident" and toks[idx].value == "extern"
        kind = "fn"
        name = ""
        refs: set = set()
        sig_end = item_start
        found_body = False
        j = idx
        while j < len(toks):
            tk = toks[j]
            if tk.kind == "KwFn":
                kind = "fn"
            elif tk.kind == "KwType":
                kind = "type"
            elif tk.kind == "KwEnum":
                kind = "enum"
            elif tk.kind in ("KwTest", "KwProp") or (tk.kind == "Ident" and tk.value == "verify"):
                kind = "test"
            elif tk.kind == "Ident":
                if not name and j > 0 and toks[j - 1].kind in ("KwFn", "KwType", "KwEnum"):
                    name = tk.value
                else:
                    refs.add(tk.value)
            elif tk.kind == "Str" and not name and j > 0 and \
                    toks[j - 1].kind in ("KwTest", "KwProp") or \
                    (tk.kind == "Str" and not name and j > 1 and toks[j - 2].value == "verify"):
                name = "test_" + "".join(c if c.isalnum() or c == "_" else "_"
                                          for c in tk.value)
            elif tk.kind == "Colon" and j + 2 < len(toks) and \
                    toks[j + 1].kind == "Newline" and toks[j + 2].kind == "Indent":
                sig_end = tk.span.start
                found_body = True
                j += 2
                break
            elif tk.kind == "Newline" and is_extern:
                sig_end = tk.span.end
                j += 1
                break
            elif tk.kind == "Newline" and kind in ("type", "enum"):
                sig_end = tk.span.end
                j += 1
                break
            j += 1
        item_end = sig_end
        if found_body:
            local = 1
            j += 1
            while j < len(toks) and local > 0:
                tk = toks[j]
                if tk.kind == "Indent":
                    local += 1
                elif tk.kind == "Dedent":
                    local -= 1
                    if local == 0:
                        item_end = tk.span.start
                elif tk.kind == "Ident":
                    refs.add(tk.value)
                j += 1
        if name:
            full = bsrc[item_start:item_end].decode("utf-8").rstrip("\n")
            sig = bsrc[item_start:sig_end].decode("utf-8").rstrip("\n")
            sym = f"{module}::{name}"
            self.items[sym] = IndexedItem(
                symbol=sym, module=module, file=display, abspath=abspath,
                kind=kind, name=name, signature=sig, full_source=full,
                byte_span=(item_start, item_end),
                ast_hash=short_hash(full), deps=refs)
        return j

    # ------------------------------------------------------------ queries
    def resolve(self, symbol: str):
        if symbol in self.items:
            return self.items[symbol]
        # allow short names and dotted module paths (net.http.get)
        cand = [it for it in self.items.values() if it.name == symbol]
        if len(cand) == 1:
            return cand[0]
        norm = symbol.replace(".", "::", 1) if "::" not in symbol else symbol
        # mod.sub::name forms
        for it in self.items.values():
            if it.symbol.replace("::", ".") == symbol or it.symbol == norm:
                return it
        if len(cand) > 1:
            return cand[0]
        return None

    def slice(self, symbol: str) -> str:
        target = self.resolve(symbol)
        if target is None:
            raise KeyError(f"E091: symbol '{symbol}' not found")
        by_short = {}
        for it in self.items.values():
            by_short.setdefault(it.name, it)
        out = [f"# SLICE {target.symbol} (hash:{target.ast_hash})"]
        seen = set()
        for dep in sorted(target.deps):
            d = by_short.get(dep)
            if d is None or d.symbol == target.symbol or d.symbol in seen:
                continue
            seen.add(d.symbol)
            if d.kind in ("type", "enum"):
                out.append(d.full_source)
                out.append("")
            elif d.kind == "fn":
                out.append(f"# sig {d.signature}")
        out.append("# target")
        out.append(target.full_source)
        return "\n".join(out) + "\n"

    def patch(self, symbol: str, new_source: str, expect_hash: str = None,
              write: bool = True) -> str:
        lex(new_source)  # validate before touching anything (LexError)
        target = self.resolve(symbol)
        if target is None:
            raise KeyError(f"E091: symbol '{symbol}' not found")
        if expect_hash and target.ast_hash != expect_hash:
            raise KeyError(
                f"E090: stale_hash (expected {expect_hash}, got {target.ast_hash})")
        src_b = self.files[target.abspath].encode("utf-8")
        start, end = target.byte_span
        updated = (src_b[:start]
                   + new_source.strip("\n").encode("utf-8")
                   + b"\n"
                   + src_b[end:]).decode("utf-8")
        self.index_file(target.module, target.file, target.abspath, updated)
        if write:
            with open(target.abspath, "w", encoding="utf-8") as fh:
                fh.write(updated)
        new_item = self.resolve(target.symbol)
        return new_item.ast_hash if new_item else ""

    def map_lines(self, module=None, query=None, level="full") -> list:
        """Scoped project map.

        level="full" (default): `# mod X` headers + one signature line
        per item. level="modules": one count line per module
        (`# mod X: N fns, M types`) — O(modules) discovery cost.
        module= restricts to one module; query= keeps only items whose
        name or signature contains the substring (case-insensitive).
        """
        by_mod: dict = {}
        for it in self.items.values():
            by_mod.setdefault(it.module, []).append(it)
        if level == "modules":
            out = []
            for mod in sorted(by_mod):
                if module and mod != module:
                    continue
                items = by_mod[mod]
                nf = sum(1 for it in items if it.kind in ("fn", "test"))
                nt = sum(1 for it in items if it.kind in ("type", "enum"))
                out.append(f"# mod {mod}: {nf} fns, {nt} types")
            return out
        q = query.lower() if query else None
        lines = []
        for mod in sorted(by_mod):
            if module and mod != module:
                continue
            rows = []
            for it in sorted(by_mod[mod], key=lambda x: x.name):
                if q and q not in it.name.lower() and q not in it.signature.lower():
                    continue
                rows.append(it.signature.split("\n")[0])
            if rows:
                lines.append(f"# mod {mod}")
                lines.extend(rows)
        return lines


# ---------------------------------------------------------------- cache
def cache_dir_for(root: str) -> str:
    return os.path.join(root, ".rift", "cache")


def cache_key_for_item(item: IndexedItem, dep_sigs: list) -> str:
    payload = item.ast_hash + "|" + "|".join(sorted(dep_sigs))
    return content_hash(payload)


def cache_get(root: str, key: str):
    p = os.path.join(cache_dir_for(root), key + ".json")
    if not os.path.exists(p):
        return None
    try:
        with open(p, "r", encoding="utf-8") as fh:
            return json.load(fh)
    except Exception:
        return None


def cache_put(root: str, key: str, payload) -> None:
    d = cache_dir_for(root)
    os.makedirs(d, exist_ok=True)
    p = os.path.join(d, key + ".json")
    tmp = p + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(payload, fh, separators=(",", ":"))
    os.replace(tmp, p)
