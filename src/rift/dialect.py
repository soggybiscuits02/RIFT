"""Dialect tolerance: Python/TS-accented RIFT -> canonical RIFT.

LLM priors emit `def`/`return`/`elif`/`null`/`True`/`False` and
missing colons before indented blocks. The loader retries parsing
on a deterministically normalized source, and `--fix`/auto_fix
write the canonical text back (dialect auto-fixes). Token swaps are
length-preserving (spans stay aligned); colon insertion appends at
end-of-line; `elif` restructuring (indent-aware, fixpoint) is
fallback-only. The normalizer runs ONLY when the raw source fails
to parse, so canonical programs are never rewritten.

Rust mirror: crates/rift-core/src/dialect.rs (same algorithm).
"""
from .lexer import LexError
from .parser import ParseError, parse_source

_IDENT_START = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_"
_IDENT_CONT = _IDENT_START + b"0123456789"
_COLON_KEYWORDS = {"if", "elif", "else", "for", "while", "fn", "test",
                   "prop", "verify", "match", "enum", "type", "extern",
                   "async"}


def _scan(src_b):
    """One pass over the bytes applying length-preserving token swaps
    outside strings/comments. Returns (out_bytes, line_info) with
    line_info[idx] = (starts_in_string, bracket_depth_at_start,
    comment_start_offset|None)."""
    out = bytearray(src_b)
    n = len(src_b)
    i = 0
    line = 0
    depth = 0
    in_str = False
    info = {0: [False, 0, None]}

    def new_line():
        nonlocal line
        line += 1
        info[line] = [in_str, depth, None]

    while i < n:
        c = src_b[i]
        if in_str:
            if src_b[i:i + 3] == b'"""':
                in_str = False
                i += 3
                continue
            if c == 0x0A:
                i += 1
                new_line()
                continue
            i += 1
            continue
        if c == 0x0A:
            i += 1
            new_line()
            continue
        if c == 0x23:  # comment
            info[line][2] = i
            while i < n and src_b[i] != 0x0A:
                i += 1
            continue
        if c == 0x22:  # string, "..." or """..."""
            if src_b[i:i + 3] == b'"""':
                in_str = True
                i += 3
                continue
            i += 1
            while i < n:
                ch = src_b[i]
                if ch == 0x5C:
                    i += 2
                    continue
                if ch == 0x22:
                    i += 1
                    break
                if ch == 0x0A:
                    break
                i += 1
            continue
        if c in b"([{":
            depth += 1
            i += 1
            continue
        if c in b")]}":
            depth -= 1
            i += 1
            continue
        if c in _IDENT_START:
            j = i + 1
            while j < n and src_b[j] in _IDENT_CONT:
                j += 1
            word = bytes(src_b[i:j])
            prev = src_b[i - 1] if i > 0 else 0x20
            if prev != 0x2E:  # not .field
                if word == b"def":
                    k = j
                    while k < n and src_b[k] == 0x20:
                        k += 1
                    m = k
                    while m < n and src_b[m] in _IDENT_CONT:
                        m += 1
                    if m > k:
                        p = m
                        while p < n and src_b[p] == 0x20:
                            p += 1
                        if p < n and src_b[p] == 0x28:  # (
                            out[i:j] = b"fn "
                elif word == b"return":
                    if j >= n or src_b[j] in (0x20, 0x09, 0x0A):
                        out[i:j] = b"ret   "
                elif word == b"null":
                    out[i:j] = b"None"
                elif word == b"True":
                    out[i:j] = b"true"
                elif word == b"False":
                    out[i:j] = b"false"
            i = j
            continue
        i += 1
    return bytes(out), info


def _indent_of(s):
    return len(s) - len(s.lstrip(" "))


def _first_word(s):
    s = s.lstrip(" ")
    w = []
    for ch in s:
        if ch.isalnum() or ch == "_":
            w.append(ch)
        else:
            break
    return "".join(w)


def _colon_pass(text):
    src_b = text.encode("utf-8")
    _, info = _scan(src_b)
    lines = text.split("\n")
    offsets = []
    pos = 0
    for lnb in lines:
        offsets.append(pos)
        pos += len(lnb.encode("utf-8")) + 1
    out = []
    for idx, line in enumerate(lines):
        starts_str, depth0, cstart = info.get(idx, (False, 0, None))
        if starts_str or depth0 > 0 or not line.strip() \
                or line.lstrip(" ").startswith("#"):
            out.append(line)
            continue
        if _first_word(line) not in _COLON_KEYWORDS:
            out.append(line)
            continue
        code = line
        if cstart is not None:
            rel = cstart - offsets[idx]
            code = line.encode("utf-8")[:rel].decode("utf-8", "ignore")
        code = code.rstrip()
        if not code or code.endswith(":") \
                or code[-1] in ",([+-*/%=<>!&|?.\\":
            out.append(line)
            continue
        ind = _indent_of(line)
        nxt = None
        for j in range(idx + 1, len(lines)):
            if lines[j].strip() == "":
                continue
            nxt = j
            break
        if nxt is None or info.get(nxt, (False, 0, None))[0]:
            out.append(line)
            continue
        if _indent_of(lines[nxt]) > ind:
            cut = len(code)
            line = line[:cut] + ":" + line[cut:]
        out.append(line)
    return "\n".join(out)


def _is_else_if(s):
    t = s.lstrip(" ")
    if not t.startswith("else"):
        return False
    rest = t[4:].lstrip(" ")
    if not rest.startswith("if"):
        return False
    after = rest[2:3]
    return after == "" or not (after.isalnum() or after == "_")


def _elif_once(text):
    """One restructuring pass: transforms the first elif-chain found
    (outermost first). Returns (new_text, changed)."""
    _, info = _scan(text.encode("utf-8"))
    lines = text.split("\n")

    def meta(idx):
        starts_str, depth0, _ = info.get(idx, (False, 0, None))
        return starts_str, depth0

    def block_end(i, base):
        while i < len(lines):
            if lines[i].strip() == "":
                i += 1
                continue
            s, _d = meta(i)
            if s:
                i += 1
                continue
            if _indent_of(lines[i]) > base:
                i += 1
                continue
            break
        return i

    def is_chain_header(idx, base):
        if _indent_of(lines[idx]) != base:
            return False
        s, d = meta(idx)
        if s or d > 0:
            return False
        return _first_word(lines[idx]) in ("elif", "else") \
            or _is_else_if(lines[idx])

    i = 0
    while i < len(lines):
        s, d = meta(i)
        if s or d > 0 or _first_word(lines[i]) != "if":
            i += 1
            continue
        base = _indent_of(lines[i])
        j = block_end(i + 1, base)
        if j >= len(lines) or not is_chain_header(j, base):
            i += 1
            continue
        # collect the whole chain
        headers = [i]
        k = j
        while True:
            headers.append(k)
            k = block_end(k + 1, base)
            if k < len(lines) and is_chain_header(k, base):
                if _first_word(lines[k]) == "else" \
                        and not _is_else_if(lines[k]):
                    headers.append(k)
                    k = block_end(k + 1, base)
                    break
                continue
            break
        out = list(lines[:i])
        for hj, hidx in enumerate(headers):
            hdr = lines[hidx]
            blk = lines[hidx + 1:block_end(hidx + 1, base)]
            if hj == 0:
                out.append(hdr)
                out.extend(blk)
                continue
            fw = _first_word(hdr)
            if fw == "else" and not _is_else_if(hdr):
                # final else: header at depth hj-1, block shifted so
                suffix = ""
                hashpos = hdr.find("#")
                if hashpos >= 0:
                    suffix = " " + hdr[hashpos:]
                out.append(" " * (base + 2 * (hj - 1)) + "else:" + suffix)
                shift = 2 * (hj - 1)
            else:
                out.append(" " * (base + 2 * (hj - 1)) + "else:")
                t = hdr.lstrip(" ")
                if fw == "elif":
                    new_hdr = "if" + t[4:]
                else:  # else if
                    new_hdr = t[4:].lstrip(" ")
                out.append(" " * (base + 2 * hj) + new_hdr)
                shift = 2 * hj
            pad = " " * shift
            for bl in blk:
                out.append(bl if bl.strip() == "" else pad + bl)
        out.extend(lines[k:])
        return "\n".join(out), True
    return text, False


def _elif_pass(text):
    # fixpoint: nested chains inside transformed blocks get picked
    # up by later passes (each pass removes >= 1 elif/else-if header)
    for _ in range(16):
        text, changed = _elif_once(text)
        if not changed:
            break
    return text


def normalize_source(src, full=False):
    """Dialect-normalize `src`. Preserving mode: token swaps + colon
    insertion. Full mode additionally restructures elif chains."""
    out_b, _ = _scan(src.encode("utf-8"))
    text = out_b.decode("utf-8")
    text = _colon_pass(text)
    if full:
        text = _elif_pass(text)
    return text


def parse_source_dialect(src, module, display):
    """parse_source with dialect fallback: raw -> preserving ->
    full. Re-raises the original error when all attempts fail."""
    try:
        return parse_source(src, module, display)
    except (LexError, ParseError) as e1:
        try:
            return parse_source(normalize_source(src, full=False),
                                module, display)
        except (LexError, ParseError):
            try:
                return parse_source(normalize_source(src, full=True),
                                    module, display)
            except (LexError, ParseError):
                raise e1


def normalize_for_fix(src, module="main", display="fix.rf"):
    """The text the loader would have used (raw -> preserving ->
    full), for --fix/auto_fix write paths. Identity when the raw
    source parses."""
    try:
        parse_source(src, module, display)
        return src
    except (LexError, ParseError):
        pass
    mid = normalize_source(src, full=False)
    try:
        parse_source(mid, module, display)
        return mid
    except (LexError, ParseError):
        return normalize_source(src, full=True)
