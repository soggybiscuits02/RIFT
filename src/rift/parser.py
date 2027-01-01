"""Indentation-aware Pratt parser for RIFT v0.1 (see docs/spec.md).

Contracts (req/ens) are the first indented lines of a function body.
Effect sets (!IO, !FS) live on the signature line. Top-level items
always start at column 0, which is what makes `rift patch` safe.
"""
from __future__ import annotations

from dataclasses import dataclass

from .ast_nodes import (Attr, AttrArg, EnumDef, Expr, FileAST, FnDef, Param,
                        Pattern, Stmt, TypeDef, TyRef, ZERO)
from .lexer import Span, Token, lex


class ParseError(Exception):
    def __init__(self, code: str, msg: str, span: Span):
        super().__init__(msg)
        self.code, self.msg, self.span = code, msg, span


# binary operator precedence (higher binds tighter)
_BINOP = {
    "or": (1, "KwOr"), "and": (1, "KwAnd"),
}
_OPS = {
    "EqEq": (3, "=="), "BangEq": (3, "!="),
    "Lt": (4, "<"), "LtEq": (4, "<="), "Gt": (4, ">"), "GtEq": (4, ">="),
    "Plus": (5, "+"), "Minus": (5, "-"),
    "Star": (6, "*"), "Slash": (6, "/"), "Percent": (6, "%"),
    "Amp": (6, "&"), "Caret": (6, "^"),
}


@dataclass
class Parser:
    toks: list
    pos: int = 0

    # -- token helpers -------------------------------------------------
    def peek(self, k: int = 0) -> Token:
        return self.toks[min(self.pos + k, len(self.toks) - 1)]

    def next(self) -> Token:
        t = self.toks[self.pos]
        if self.pos < len(self.toks) - 1:
            self.pos += 1
        return t

    def at(self, kind: str, value=None) -> bool:
        t = self.peek()
        return t.kind == kind and (value is None or t.value == value)

    def eat(self, kind: str, value=None):
        if self.at(kind, value):
            return self.next()
        return None

    def expect(self, kind: str, value=None, what: str = "") -> Token:
        t = self.peek()
        if t.kind != kind or (value is not None and t.value != value):
            raise ParseError(
                "E010",
                f"expected {what or kind} but found {t.kind} {t.value!r}",
                t.span)
        return self.next()

    def at_ident(self, word: str) -> bool:
        t = self.peek()
        return t.kind == "Ident" and t.value == word

    def skip_newlines(self):
        while self.at("Newline"):
            self.next()

    def stmt_end(self, expr=None):
        """End of a simple statement. A match-expression already consumed
        its cases' Dedent (no trailing Newline token exists), so the
        newline expectation is skipped for it."""
        if self.at("Newline"):
            self.next()
            return
        if expr is not None and getattr(expr, "kind", "") == "match":
            return
        self.expect("Newline", what="newline after statement")

    # -- file ----------------------------------------------------------
    def parse_file(self, module: str = "main", path: str = "") -> FileAST:
        f = FileAST(module=module, path=path)
        self.skip_newlines()
        while self.at("KwUse"):
            f.imports.append(self.parse_import())
            self.skip_newlines()
        while not self.at("Eof"):
            self.skip_newlines()
            if self.at("Eof"):
                break
            item = self.parse_top_item()
            if item is not None:
                f.items.append(item)
            self.skip_newlines()
        return f

    def parse_import(self):
        start = self.expect("KwUse").span
        parts: list[str] = []
        tree: list[str] = []
        parts.append(self.expect("Ident", what="module path").value)
        while self.at("Slash"):
            self.next()
            if self.at("LBrace"):
                self.next()
                while True:
                    sub = self.expect("Ident").value
                    while self.at("Slash"):
                        self.next()
                        sub += "/" + self.expect("Ident").value
                    tree.append(sub)
                    if not self.eat("Comma"):
                        break
                self.expect("RBrace")
                break
            parts.append(self.expect("Ident").value)
        self.expect("Newline", what="end of import")
        return ("/".join(parts), tree, start)

    def parse_attrs(self) -> list:
        attrs = []
        while self.at("At"):
            sp = self.next().span
            name_tok = self.expect("Ident", what="attribute name")
            args = []
            if self.eat("LParen"):
                depth = 1
                while depth:
                    t = self.next()
                    if t.kind == "LParen":
                        depth += 1
                    elif t.kind == "RParen":
                        depth -= 1
                        if depth == 0:
                            break
                    elif t.kind == "Ident":
                        args.append(t.value)
                    elif t.kind == "Str":
                        args.append(t.value)
                    elif t.kind == "Int":
                        args.append(str(t.value))
                    elif t.kind == "Comma":
                        continue
                    else:
                        args.append(str(t.value) if t.value is not None else t.kind)
            attrs.append(Attr(name_tok.value, args, sp))
            self.expect("Newline", what="newline after attribute")
        return attrs

    def parse_top_item(self):
        attrs = self.parse_attrs()
        pub = bool(self.eat("KwPub"))
        t = self.peek()
        if t.kind == "KwType":
            return self.parse_type_def(pub, attrs)
        if t.kind == "KwEnum":
            return self.parse_enum_def(pub, attrs)
        if t.kind == "KwFn":
            return self.parse_fn_def(pub, attrs, "fn")
        if t.kind == "Ident" and t.value == "async" and self.peek(1).kind == "KwFn":
            self.next()
            return self.parse_fn_def(pub, attrs, "fn", is_async=True)
        if t.kind == "Ident" and t.value == "extern" and self.peek(1).kind == "KwFn":
            self.next()
            return self.parse_fn_def(pub, attrs, "fn", is_extern=True)
        if t.kind in ("KwTest", "KwProp") or self.at_ident("verify"):
            kind = "test" if t.kind == "KwTest" else "prop" if t.kind == "KwProp" else "verify"
            return self.parse_test_def(pub, attrs, kind)
        raise ParseError("E011", f"expected top-level item, found {t.kind}", t.span)

    # -- fn / test -----------------------------------------------------
    def parse_fn_def(self, pub, attrs, kind, is_async=False, is_extern=False):
        sp = self.expect("KwFn").span
        name = self.expect("Ident", what="function name").value
        generics = []
        if self.at("LBracket"):
            self.next()
            while not self.at("RBracket"):
                gname = self.expect("Ident", what="generic parameter").value
                bound = ""
                if self.eat("Colon"):
                    bound = self.parse_type().name
                generics.append((gname, bound))
                if not self.eat("Comma"):
                    break
            self.expect("RBracket")
        params = self.parse_params() if self.at("LParen") else []
        ret = None
        if self.eat("Arrow"):
            ret = self.parse_type()
        effects = []
        err_ty = None
        eff_end = self.peek().span.start
        if self.at("Bang"):
            self.next()
            while True:
                ename = self.expect("Ident", what="effect name").value
                effects.append(ename)
                eff_end = self.toks[self.pos - 1].span.end
                if ename == "Err" and self.at("LParen"):
                    self.next()
                    err_ty = self.parse_type()
                    self.expect("RParen")
                    eff_end = self.toks[self.pos - 1].span.end
                if not self.eat("Comma"):
                    break
        if is_extern:
            # extern declaration: header only, newline-terminated, no body
            self.expect("Newline", what="newline after extern declaration")
            return FnDef(name=name, pub=pub, params=params, generics=generics,
                         ret=ret, effects=effects, err_ty=err_ty, effect_span_end=eff_end,
                         reqs=[], enss=[], body=[], attrs=attrs,
                         span=sp, kind=kind, is_extern=True)
        self.expect("Colon", what="':' opening function body")
        body, reqs, enss = self.parse_fn_body()
        return FnDef(name=name, pub=pub, params=params, generics=generics,
                     ret=ret, effects=effects, err_ty=err_ty, effect_span_end=eff_end,
                     reqs=reqs, enss=enss, body=body, attrs=attrs,
                     span=sp, kind=kind, is_async=is_async)

    def parse_fn_body(self):
        """Block after ':' — leading req/ens lines are contracts."""
        self.expect("Newline", what="newline after ':'")
        self.expect("Indent", what="indented function body")
        reqs, enss = [], []
        while self.at("KwReq") or self.at("KwEns"):
            is_req = self.at("KwReq")
            self.next()
            expr = self.parse_expr()
            (reqs if is_req else enss).append(expr)
            self.expect("Newline", what="newline after contract")
        body = self.parse_block_stmts()
        self.expect("Dedent", what="end of function body")
        return body, reqs, enss

    def parse_test_def(self, pub, attrs, kind):
        sp = self.next().span
        name = self.expect("Str", what="test name string").value
        params = self.parse_params() if self.at("LParen") else []
        self.expect("Colon", what="':' opening test body")
        body, reqs, enss = self.parse_fn_body()
        safe = "".join(c if c.isalnum() or c == "_" else "_" for c in name)
        return FnDef(name=f"test_{safe}", pub=pub, params=params, ret=None,
                     effects=[], reqs=reqs, enss=enss, body=body, attrs=attrs,
                     span=sp, kind=kind, title=name)

    def parse_params(self) -> list:
        self.expect("LParen")
        params = []
        if self.eat("RParen"):
            return params
        while True:
            pattrs = []
            while self.at("At"):
                sp = self.next().span
                aname = self.expect("Ident").value
                aargs = []
                if self.eat("LParen"):
                    depth = 1
                    while depth:
                        t = self.next()
                        if t.kind == "LParen":
                            depth += 1
                        elif t.kind == "RParen":
                            depth -= 1
                            if depth == 0:
                                break
                        elif t.kind in ("Ident", "Str"):
                            aargs.append(t.value)
                        elif t.kind == "Int":
                            aargs.append(str(t.value))
                pattrs.append(Attr(aname, aargs, sp))
            own = ""
            if self.at("Tilde"):
                self.next()
                own = "~"
            elif self.at_ident("own"):
                self.next()
                own = "own"
            name_tok = self.expect("Ident", what="parameter name")
            ty = None
            if self.eat("Colon"):
                ty = self.parse_type()
            params.append(Param(name_tok.value, ty, own, pattrs, name_tok.span))
            if self.eat("RParen"):
                break
            self.expect("Comma", what="',' between parameters")
        return params

    # -- type / enum ---------------------------------------------------
    def parse_type_def(self, pub, attrs):
        sp = self.expect("KwType").span
        name = self.expect("Ident", what="type name").value
        self.expect("Colon", what="':' after type name")
        if self.at("Newline"):
            self.next()
            self.expect("Indent", what="indented struct fields")
            fields = []
            while not self.at("Dedent"):
                fname = self.expect("Ident", what="field name").value
                self.expect("Colon")
                fields.append((fname, self.parse_type()))
                self.expect("Newline")
            self.expect("Dedent")
            return TypeDef(name=name, pub=pub, kind="struct", fields=fields,
                           attrs=attrs, span=sp)
        if self.at("LBrace"):
            self.next()
            fields = []
            if not self.at("RBrace"):
                while True:
                    fname = self.expect("Ident").value
                    self.expect("Colon")
                    fields.append((fname, self.parse_type()))
                    if not self.eat("Comma"):
                        break
            self.expect("RBrace")
            self.expect("Newline")
            return TypeDef(name=name, pub=pub, kind="struct", fields=fields,
                           attrs=attrs, span=sp)
        base = self.parse_type()
        where = None
        if self.at_ident("where"):
            self.next()
            where = self.parse_expr()
        self.expect("Newline", what="newline after type definition")
        return TypeDef(name=name, pub=pub, kind="alias", base=base,
                       where=where, attrs=attrs, span=sp)

    def parse_enum_def(self, pub, attrs):
        sp = self.expect("KwEnum").span
        name = self.expect("Ident", what="enum name").value
        self.expect("Colon")
        variants = []
        if self.at("Newline"):
            self.next()
            self.expect("Indent")
            while not self.at("Dedent"):
                variants.append(self.expect("Ident", what="variant").value)
                self.expect("Newline")
            self.expect("Dedent")
        else:
            while True:
                variants.append(self.expect("Ident").value)
                if not self.eat("Comma"):
                    break
            self.expect("Newline")
        return EnumDef(name=name, pub=pub, variants=variants, attrs=attrs, span=sp)

    # -- types ---------------------------------------------------------
    def parse_type(self) -> TyRef:
        own = ""
        sp = self.peek().span
        if self.at("Tilde"):
            self.next()
            own = "~"
        elif self.at_ident("own"):
            self.next()
            own = "own"
        if self.at("LBracket"):
            self.next()
            inner = self.parse_type()
            self.expect("RBracket")
            ty = TyRef("list", [inner], own, False, sp)
        elif self.at("KwEnum"):
            # inline enum[Admin, Member]
            self.next()
            self.expect("LBracket")
            variants = []
            while not self.at("RBracket"):
                variants.append(self.expect("Ident").value)
                if not self.eat("Comma"):
                    break
            self.expect("RBracket")
            ty = TyRef("enum", variants, own, False, sp)
        elif self.at("KwFn"):
            self.next()
            self.expect("LParen")
            params = []
            while not self.at("RParen"):
                params.append(self.parse_type())
                if not self.eat("Comma"):
                    break
            self.expect("RParen")
            self.expect("Arrow", what="'->' in fn type")
            params.append(self.parse_type())
            ty = TyRef("fn", params, own, False, sp)
        elif self.at("Ident") and self.peek().value == "vec" and self.peek(1).kind == "LBracket":
            self.next()
            self.next()
            elem = self.parse_type()
            self.expect("Comma")
            n = self.expect("Int", what="vector width").value
            self.expect("RBracket")
            ty = TyRef("vec", [elem, n], own, False, sp)
        else:
            name = self.expect("Ident", what="type name").value
            args: list = []
            if self.at("LBracket"):
                self.next()
                while not self.at("RBracket"):
                    if self.at("At"):
                        self.next()
                        an = self.expect("Ident").value
                        atext = an
                        if self.eat("LParen"):
                            inner = []
                            depth = 1
                            while depth:
                                t = self.next()
                                if t.kind == "LParen":
                                    depth += 1
                                elif t.kind == "RParen":
                                    depth -= 1
                                    if depth == 0:
                                        break
                                elif t.kind == "Int":
                                    inner.append(str(t.value))
                                elif t.kind == "Ident":
                                    inner.append(t.value)
                            atext = f"@{an}({','.join(inner)})"
                        args.append(AttrArg(an, atext))
                    elif self.at("Int"):
                        args.append(self.next().value)
                        args[self.__class__ and -1]  # no-op guard
                        args[-1] = args[-1]
                    else:
                        args.append(self.parse_type())
                    if not self.eat("Comma"):
                        break
                self.expect("RBracket")
            ty = TyRef(name, args, own, False, sp)
        while self.at("Question"):
            self.next()
            ty.opt = True
        return ty

    # -- statements ----------------------------------------------------
    def parse_open_block(self) -> list:
        self.expect("Colon", what="':' opening block")
        self.expect("Newline", what="newline after ':'")
        self.expect("Indent", what="indented block")
        body = self.parse_block_stmts()
        self.expect("Dedent", what="end of block")
        return body

    def parse_block_stmts(self) -> list:
        stmts = []
        while not self.at("Dedent") and not self.at("Eof"):
            self.skip_newlines()
            if self.at("Dedent") or self.at("Eof"):
                break
            stmts.append(self.parse_stmt())
        return stmts

    def _looks_like_assign(self) -> bool:
        """Scan: Ident (.Ident | [..])* followed by Eq (depth 0)."""
        i = self.pos
        if self.toks[i].kind != "Ident":
            return False
        i += 1
        while i < len(self.toks):
            k = self.toks[i].kind
            if k == "Dot" and self.toks[i + 1].kind == "Ident":
                i += 2
            elif k == "LBracket":
                depth = 1
                i += 1
                while i < len(self.toks) and depth:
                    if self.toks[i].kind == "LBracket":
                        depth += 1
                    elif self.toks[i].kind == "RBracket":
                        depth -= 1
                    i += 1
            else:
                break
        return i < len(self.toks) and self.toks[i].kind == "Eq"

    def parse_stmt(self) -> Stmt:
        t = self.peek()
        if t.kind == "KwLet" or t.kind == "KwMut":
            self.next()
            own = ""
            if self.at_ident("own"):
                self.next()
                own = "own"
            elif self.at("Tilde"):
                self.next()
                own = "~"
            name_tok = self.expect("Ident", what="binding name")
            ty = None
            if self.eat("Colon"):
                ty = self.parse_type()
            self.expect("Eq", what="'=' in let binding")
            expr = self.parse_expr()
            self.stmt_end(expr)
            return Stmt(kind="let", span=t.span, name=name_tok.value,
                        own=own, ty=ty, expr=expr, mut=(t.kind == "KwMut"))
        if t.kind == "KwRet":
            self.next()
            expr = None
            if not self.at("Newline"):
                expr = self.parse_expr()
            self.stmt_end(expr)
            return Stmt(kind="ret", span=t.span, expr=expr)
        if t.kind == "KwIf":
            return self.parse_if()
        if t.kind == "KwFor":
            return self.parse_for()
        if t.kind == "KwMatch":
            return self.parse_match_stmt()
        if t.kind == "KwWith":
            return self.parse_with()
        if self.at_ident("while"):
            sp = self.next().span
            cond = self.parse_expr()
            body = self.parse_open_block()
            return Stmt(kind="while", span=sp, cond=cond, then=body)
        if self.at_ident("assert"):
            sp = self.next().span
            expr = self.parse_expr()
            self.stmt_end(expr)
            return Stmt(kind="assert", span=sp, expr=expr)
        if self._looks_like_assign():
            target = self.parse_postfix(self.parse_atom())
            self.expect("Eq")
            expr = self.parse_expr()
            self.stmt_end(expr)
            return Stmt(kind="assign", span=target.span, target=target, expr=expr)
        expr = self.parse_expr()
        self.stmt_end(expr)
        return Stmt(kind="expr", span=expr.span, expr=expr)

    def parse_if(self) -> Stmt:
        sp = self.expect("KwIf").span
        cond = self.parse_expr()
        then = self.parse_open_block()
        els = []
        # else may follow after Dedent on its own line (lexer emits it
        # after the dedent, at the outer indent level).
        if self.at("KwElse"):
            self.next()
            if self.at("KwIf"):
                els = [self.parse_if()]
            else:
                els = self.parse_open_block()
        return Stmt(kind="if", span=sp, cond=cond, then=then, els=els)

    def parse_for(self) -> Stmt:
        sp = self.expect("KwFor").span
        var = self.expect("Ident", what="loop variable").value
        self.expect("KwIn", what="'in' in for loop")
        expr = self.parse_expr()
        body = self.parse_open_block()
        return Stmt(kind="for", span=sp, var=var, expr=expr, then=body)

    def parse_with(self) -> Stmt:
        sp = self.expect("KwWith").span
        expr = self.parse_expr()
        body = self.parse_open_block()
        eff = ""
        if expr.kind == "call" and expr.a is not None and expr.a.kind == "field":
            eff = expr.a.a.value if expr.a.a and expr.a.a.kind == "var" else ""
        return Stmt(kind="with", span=sp, expr=expr, then=body, mock_eff=eff)

    def parse_pattern(self) -> Pattern:
        t = self.peek()
        if t.kind == "Ident" and t.value == "_":
            self.next()
            return Pattern("wild", None, t.span)
        if t.kind == "Int":
            self.next()
            return Pattern("int", t.value, t.span)
        if t.kind == "Float":
            self.next()
            return Pattern("float", t.value, t.span)
        if t.kind == "Str":
            self.next()
            return Pattern("str", t.value, t.span)
        if t.kind == "Minus" and self.peek(1).kind == "Int":
            self.next()
            v = self.next()
            return Pattern("int", -v.value, t.span)
        if t.kind == "Ident":
            self.next()
            word = t.value
            if word == "true":
                return Pattern("bool", True, t.span)
            if word == "false":
                return Pattern("bool", False, t.span)
            if word == "None":
                return Pattern("none", None, t.span)
            if word[:1].isupper():
                args = []
                if self.at("LParen"):
                    self.next()
                    if not self.at("RParen"):
                        while True:
                            args.append(self.parse_pattern())
                            if self.at("Comma"):
                                self.next()
                                continue
                            break
                    self.expect("RParen", what="')' after pattern payload")
                return Pattern("variant", word, t.span, args)
            return Pattern("bind", word, t.span)
        raise ParseError("E012", f"expected match pattern, found {t.kind}", t.span)

    def parse_match_stmt(self) -> Stmt:
        sp = self.expect("KwMatch").span
        subject = self.parse_expr()
        self.expect("Colon", what="':' opening match cases")
        self.expect("Newline")
        self.expect("Indent")
        cases = []
        while not self.at("Dedent") and not self.at("Eof"):
            self.skip_newlines()
            if self.at("Dedent"):
                break
            pat = self.parse_pattern()
            self.expect("Arrow", what="'->' in match case")
            if self.at("Colon"):
                body = self.parse_open_block()
                cases.append((pat, body, True))
            else:
                expr = self.parse_expr()
                self.expect("Newline")
                cases.append((pat, expr, False))
        self.expect("Dedent")
        # an `else` after a match-statement is not part of the grammar
        return Stmt(kind="match", span=sp, expr=subject, cases=cases)

    # -- expressions (Pratt) -------------------------------------------
    def parse_expr(self, min_bp: int = 0) -> Expr:
        lhs = self.parse_unary()
        while True:
            t = self.peek()
            # infix word operators
            if t.kind == "Ident" and t.value in ("and", "or"):
                bp = 1 if t.value == "or" else 2
                if bp <= min_bp:
                    break
                op = t.value
                self.next()
                rhs = self.parse_expr(bp)
                lhs = Expr("binop", t.span, op, a=lhs, b=rhs)
                continue
            if t.kind in ("DotDot", "DotDotEq"):
                if 2 <= min_bp:
                    break
                op = ".." if t.kind == "DotDot" else "..="
                self.next()
                rhs = self.parse_unary()
                lhs = Expr("range", t.span, op, a=lhs, b=rhs)
                continue
            info = _OPS.get(t.kind)
            if info is None:
                break
            bp, op = info
            if bp <= min_bp:
                break
            self.next()
            rhs = self.parse_expr(bp)
            lhs = Expr("binop", t.span, op, a=lhs, b=rhs)
        return lhs

    def parse_unary(self) -> Expr:
        t = self.peek()
        if t.kind == "Question" and self.peek(1).kind == "Question" and self.peek(2).kind == "Question":
            self.next(); self.next(); self.next()
            return Expr("hole", t.span, None)
        if t.kind == "Minus":
            self.next()
            inner = self.parse_unary()
            return Expr("unop", t.span, "-", a=inner)
        if t.kind == "Bang":
            self.next()
            inner = self.parse_unary()
            return Expr("unop", t.span, "!", a=inner)
        if t.kind == "KwAwait":
            self.next()
            inner = self.parse_unary()
            return Expr("await", t.span, None, a=inner)
        if t.kind == "Ident" and t.value == "not":
            self.next()
            inner = self.parse_unary()
            return Expr("unop", t.span, "!", a=inner)
        if t.kind == "Ident" and t.value == "try":
            self.next()
            inner = self.parse_unary()
            return Expr("try", t.span, None, a=inner)
        if t.kind == "KwMatch":
            # match used as an expression: wrap as stmt-kind expr node
            stmt = self.parse_match_stmt()
            return Expr("match", stmt.span, None, a=stmt.expr, items=stmt.cases)
        return self.parse_postfix(self.parse_atom())

    def parse_postfix(self, expr: Expr) -> Expr:
        while True:
            t = self.peek()
            if t.kind == "LParen":
                args = self.parse_call_args()
                expr = Expr("call", expr.span, None, a=expr, items=args)
            elif t.kind == "LBracket":
                # generic call f[T](x)? — type args then '('
                save = self.pos
                typeargs = self._try_type_args()
                if typeargs is not None and self.at("LParen"):
                    args = self.parse_call_args()
                    expr = Expr("call", expr.span, None, a=expr, items=args, args=typeargs)
                else:
                    self.pos = save
                    self.next()
                    idx = self.parse_expr()
                    self.expect("RBracket")
                    expr = Expr("index", expr.span, None, a=expr, b=idx)
            elif t.kind == "Dot":
                self.next()
                name_tok = self.expect("Ident", what="field name after '.'")
                expr = Expr("field", expr.span, name_tok.value, a=expr)
            elif t.kind == "Question":
                self.next()
                expr = Expr("opt", t.span, "?", a=expr)
            elif t.kind == "Bang":
                self.next()
                expr = Expr("force", t.span, "!", a=expr)
            else:
                break
        return expr

    def _try_type_args(self):
        """At '[': scan balanced brackets; return raw texts or None."""
        save = self.pos
        depth = 0
        texts: list[str] = []
        cur: list[str] = []
        while True:
            t = self.next()
            if t.kind == "Eof":
                self.pos = save
                return None
            if t.kind == "LBracket":
                depth += 1
                if depth > 1:
                    cur.append("[")
                continue
            if t.kind == "RBracket":
                depth -= 1
                if depth == 0:
                    if cur:
                        texts.append("".join(cur).strip())
                    return texts
                cur.append("]")
                continue
            if t.kind == "Comma" and depth == 1:
                texts.append("".join(cur).strip())
                cur = []
                continue
            cur.append(str(t.value) if t.value is not None else t.kind)
        return texts

    def parse_call_args(self) -> list:
        self.expect("LParen")
        args = []
        if self.eat("RParen"):
            return args
        while True:
            args.append(self.parse_expr())
            if self.eat("RParen"):
                break
            self.expect("Comma", what="',' between arguments")
        return args

    def parse_atom(self) -> Expr:
        t = self.peek()
        if t.kind == "Int":
            self.next()
            return Expr("int", t.span, t.value)
        if t.kind == "Float":
            self.next()
            return Expr("float", t.span, float(t.value))
        if t.kind == "Str":
            self.next()
            return Expr("str", t.span, t.value)
        if t.kind == "Minus" and self.peek(1).kind == "Int":
            self.next()
            v = self.next()
            return Expr("int", t.span, -v.value)
        if t.kind == "LParen":
            self.next()
            inner = self.parse_expr()
            self.expect("RParen")
            return self.parse_postfix(Expr("paren", t.span, None, a=inner))
        if t.kind == "LBracket":
            self.next()
            items = []
            if not self.at("RBracket"):
                while True:
                    items.append(self.parse_expr())
                    if self.eat("RBracket"):
                        break
                    self.expect("Comma")
            else:
                self.next()
            return Expr("list", t.span, None, items=items)
        if t.kind == "LBrace":
            self.next()
            if self.at("RBrace"):
                self.next()
                return Expr("dict", t.span, None, items=[])
            first = self.parse_expr()
            if self.eat("Colon"):
                pairs = []
                v = self.parse_expr()
                pairs.append((first, v))
                while not self.eat("RBrace"):
                    self.expect("Comma")
                    k = self.parse_expr()
                    self.expect("Colon")
                    v = self.parse_expr()
                    pairs.append((k, v))
                return Expr("dict", t.span, None, items=pairs)
            items = [first]
            while not self.eat("RBrace"):
                self.expect("Comma")
                items.append(self.parse_expr())
            return Expr("setlit", t.span, None, items=items)
        if t.kind == "Pipe":
            # lambda |a, b| expr   (also |a| and ||)
            self.next()
            params = []
            if not self.at("Pipe"):
                while True:
                    own = ""
                    if self.at("Tilde"):
                        self.next()
                        own = "~"
                    elif self.at_ident("own"):
                        self.next()
                        own = "own"
                    ntok = self.expect("Ident", what="lambda parameter")
                    ty = None
                    if self.eat("Colon"):
                        ty = self.parse_type()
                    params.append(Param(ntok.value, ty, own, [], ntok.span))
                    if not self.eat("Comma"):
                        break
            self.expect("Pipe", what="closing '|' of lambda")
            body = self.parse_expr()
            return Expr("lambda", t.span, None, params=params, body=body)
        if t.kind == "Ident":
            self.next()
            word = t.value
            if word == "true":
                return Expr("bool", t.span, True)
            if word == "false":
                return Expr("bool", t.span, False)
            if word == "None":
                return Expr("none", t.span, None)
            if word == "par" and self.at("LBracket"):
                # par [expr, ...] — deterministic parallel branches;
                # result is the list of branch values in branch order.
                self.next()
                branches = []
                if not self.at("RBracket"):
                    while True:
                        branches.append(self.parse_expr())
                        if self.eat("RBracket"):
                            break
                        self.expect("Comma", what="',' between par branches")
                else:
                    self.next()
                return Expr("par", t.span, None, items=branches)
            if word == "old" and self.at("LParen"):
                # old(x) in ens: bound by the contract evaluator
                args = self.parse_call_args()
                return Expr("old", t.span, word, items=args)
            return Expr("var", t.span, word)
        raise ParseError("E013", f"expected expression, found {t.kind} {t.value!r}", t.span)


def parse_source(src: str, module: str = "main", path: str = "") -> FileAST:
    return Parser(lex(src)).parse_file(module, path)
