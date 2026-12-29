"""Deterministic indentation lexer for RIFT.

2-space indentation is significant (INDENT/DEDENT tokens). Tabs are
rejected (E002) so the canonical textual form is byte-exact — which is
what maximises LLM KV-cache hit rates across agent turns.
"""
from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class Span:
    start: int
    end: int
    line: int
    col: int

    def __str__(self) -> str:
        return f"{self.line}:{self.col}"


@dataclass(frozen=True)
class Token:
    kind: str
    value: object = None
    span: Span = Span(0, 0, 0, 0)

    def __repr__(self) -> str:  # pragma: no cover - debug aid
        return f"{self.kind}({self.value!r})@{self.span.line}:{self.span.col}"


class LexError(Exception):
    def __init__(self, code: str, msg: str, span: Span):
        super().__init__(msg)
        self.code = code
        self.msg = msg
        self.span = span


HARD_KEYWORDS = {
    "fn": "KwFn", "let": "KwLet", "mut": "KwMut", "type": "KwType",
    "enum": "KwEnum", "if": "KwIf", "else": "KwElse", "for": "KwFor",
    "in": "KwIn", "match": "KwMatch", "ret": "KwRet", "use": "KwUse",
    "pub": "KwPub", "test": "KwTest", "prop": "KwProp", "req": "KwReq",
    "ens": "KwEns", "with": "KwWith", "as": "KwAs", "await": "KwAwait",
}

# Contextual keywords: lexed as Ident, recognised by the parser only in
# their syntactic slot (where, own, verify, old, while, assert, dec).
CONTEXTUAL = {"where", "own", "verify", "old", "while", "assert", "dec", "par"}

_MULTI = [
    (b"->", "Arrow"), (b"==", "EqEq"), (b"!=", "BangEq"), (b"<=", "LtEq"),
    (b">=", "GtEq"), (b"..=", "DotDotEq"), (b"..", "DotDot"),
]
_SINGLE = {
    0x3A: "Colon", 0x2C: "Comma", 0x2E: "Dot", 0x7C: "Pipe",
    0x28: "LParen", 0x29: "RParen", 0x5B: "LBracket", 0x5D: "RBracket",
    0x7B: "LBrace", 0x7D: "RBrace", 0x40: "At", 0x21: "Bang",
    0x3F: "Question", 0x7E: "Tilde", 0x2F: "Slash", 0x3D: "Eq",
    0x3C: "Lt", 0x3E: "Gt", 0x2B: "Plus", 0x2D: "Minus",
    0x2A: "Star", 0x25: "Percent", 0x26: "Amp", 0x5E: "Caret",
}


def lex(src: str) -> list[Token]:
    b = src.encode("utf-8")
    n = len(b)
    toks: list[Token] = []
    stack = [0]
    i = 0
    line = 1
    line_start = 0
    at_start = True
    depth = 0  # bracket depth: suppresses NEWLINE/INDENT inside ()[]{} 

    def span(s: int, e: int, ln: int, ls: int) -> Span:
        return Span(s, e, ln, s - ls + 1)

    while i < n:
        if at_start and depth == 0:
            spaces = 0
            while i < n and b[i] == 0x20:
                spaces += 1
                i += 1
            if i < n and b[i] == 0x09:
                raise LexError("E002", "tabs forbidden; use 2-space indentation",
                               span(i, i + 1, line, line_start))
            # Blank / comment-only line: emit nothing, keep indent stack.
            if i < n and b[i] in (0x0A, 0x0D, 0x23):
                if b[i] == 0x23:
                    while i < n and b[i] != 0x0A:
                        i += 1
                if i < n and b[i] == 0x0D:
                    i += 1
                if i < n and b[i] == 0x0A:
                    i += 1
                    line += 1
                    line_start = i
                continue
            if i >= n:
                break
            cur = stack[-1]
            sp = Span(line_start, i, line, 1)
            if spaces > cur:
                if (spaces - cur) % 2 != 0:
                    raise LexError("E003", "indentation must increase by multiples of 2 spaces", sp)
                stack.append(spaces)
                toks.append(Token("Indent", None, sp))
            else:
                while spaces < stack[-1]:
                    stack.pop()
                    toks.append(Token("Dedent", None, sp))
                if spaces != stack[-1]:
                    raise LexError("E004", "inconsistent dedent level", sp)
            at_start = False

        start = i
        col_line, col_ls = line, line_start
        c = b[i]

        if c in (0x20, 0x0D):
            i += 1
            continue
        if c == 0x09:
            raise LexError("E002", "tabs forbidden; use 2-space indentation",
                           span(start, start + 1, line, line_start))
        if c == 0x0A:
            if depth == 0:
                toks.append(Token("Newline", None, span(start, i + 1, line, line_start)))
                at_start = True
            i += 1
            line += 1
            line_start = i
            continue
        if c == 0x23:  # comment
            while i < n and b[i] != 0x0A:
                i += 1
            continue

        if c == 0x22:  # string literal, "..." or """..."""
            triple = i + 2 < n and b[i + 1] == 0x22 and b[i + 2] == 0x22
            if triple:
                close = b.find(b'"""', i + 3)
                if close < 0:
                    raise LexError("E005", "unterminated string literal",
                                   span(start, n, line, line_start))
                val = b[i + 3:close].decode("utf-8")
                line += val.count("\n")
                i = close + 3
                line_start = b.rfind(b"\n", 0, i) + 1
            else:
                i += 1
                chars: list[str] = []
                closed = False
                while i < n:
                    ch = b[i]
                    if ch == 0x5C and i + 1 < n:
                        esc = b[i + 1]
                        chars.append({0x6E: "\n", 0x74: "\t", 0x72: "\r",
                                      0x22: '"', 0x5C: "\\"}.get(esc, chr(esc)))
                        i += 2
                    elif ch == 0x22:
                        i += 1
                        closed = True
                        break
                    elif ch == 0x0A:
                        break
                    else:
                        ch_len = 1 if ch < 0x80 else 2 if ch >= 0xC0 and ch < 0xE0 else 3 if ch < 0xF0 else 4
                        chars.append(b[i:i + ch_len].decode("utf-8"))
                        i += ch_len
                if not closed:
                    raise LexError("E005", "unterminated string literal",
                                   span(start, i, line, line_start))
                val = "".join(chars)
            toks.append(Token("Str", val, span(start, i, col_line, col_ls)))
            continue

        if 0x30 <= c <= 0x39:  # number
            while i < n and (0x30 <= b[i] <= 0x39 or b[i] == 0x5F):
                i += 1
            is_float = False
            if i + 1 < n and b[i] == 0x2E and 0x30 <= b[i + 1] <= 0x39:
                is_float = True
                i += 1
                while i < n and (0x30 <= b[i] <= 0x39 or b[i] == 0x5F):
                    i += 1
            raw = b[start:i].decode().replace("_", "")
            if is_float:
                toks.append(Token("Float", raw, span(start, i, col_line, col_ls)))
            else:
                try:
                    v = int(raw)
                except ValueError:
                    raise LexError("E006", "integer literal overflow",
                                   span(start, i, col_line, col_ls))
                if v > 0xFFFF_FFFF_FFFF_FFFF:
                    raise LexError("E006", "integer literal overflow",
                                   span(start, i, col_line, col_ls))
                toks.append(Token("Int", v, span(start, i, col_line, col_ls)))
            continue

        if (0x41 <= c <= 0x5A) or (0x61 <= c <= 0x7A) or c == 0x5F:
            while i < n and ((0x41 <= b[i] <= 0x5A) or (0x61 <= b[i] <= 0x7A)
                             or (0x30 <= b[i] <= 0x39) or b[i] == 0x5F):
                i += 1
            word = b[start:i].decode()
            kind = HARD_KEYWORDS.get(word, "Ident")
            toks.append(Token(kind, word if kind == "Ident" else None,
                              span(start, i, col_line, col_ls)))
            continue

        matched = False
        for mb, mk in _MULTI:
            if b[i:i + len(mb)] == mb:
                toks.append(Token(mk, None, span(start, i + len(mb), col_line, col_ls)))
                i += len(mb)
                matched = True
                break
        if matched:
            continue
        kind = _SINGLE.get(c)
        if kind is None:
            raise LexError("E001", f"unexpected character {chr(c)!r}",
                           span(start, start + 1, line, line_start))
        if kind in ("LParen", "LBracket", "LBrace"):
            depth += 1
        elif kind in ("RParen", "RBracket", "RBrace"):
            depth = max(0, depth - 1)
        toks.append(Token(kind, None, span(start, i + 1, col_line, col_ls)))
        i += 1

    eof = Span(i, i, line, 1)
    if toks and toks[-1].kind not in ("Newline", "Dedent"):
        toks.append(Token("Newline", None, eof))
    while len(stack) > 1:
        stack.pop()
        toks.append(Token("Dedent", None, eof))
    toks.append(Token("Eof", None, eof))
    return toks
