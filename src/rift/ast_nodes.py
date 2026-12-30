"""Arena-style AST nodes for RIFT (dataclasses, span-carrying)."""
from __future__ import annotations

from dataclasses import dataclass, field

from .lexer import Span

ZERO = Span(0, 0, 0, 0)


# ---------------------------------------------------------------- types
@dataclass
class TyRef:
    """A syntactic type reference: ~[T], own T, T?, name[A, B], enum[A,B]."""
    name: str = ""                      # prim / named / "list" / "enum" / "vec"
    args: list = field(default_factory=list)   # TyRef | int(literal) | AttrArg
    own: str = ""                       # "", "~", "own"
    opt: bool = False
    span: Span = ZERO


@dataclass
class AttrArg:
    name: str = ""                      # @lvl(3) style generic argument
    text: str = ""


@dataclass
class Attr:
    name: str = ""
    args: list = field(default_factory=list)  # raw token texts (strings/ints/idents)
    span: Span = ZERO


# ---------------------------------------------------------------- exprs
@dataclass
class Expr:
    kind: str = ""       # int float str bool none var list dict paren call
                         # binop unop index field range lambda opt force
    span: Span = ZERO
    value: object = None                 # literal / var name / op
    args: list = field(default_factory=list)      # generic type-arg texts (call)
    a: object = None                     # primary sub-expr / callee expr
    b: object = None
    items: list = field(default_factory=list)     # list elems / dict (k,v) / call args
    params: list = field(default_factory=list)    # lambda params [(name, TyRef|None)]
    body: object = None                  # lambda body expr


# ---------------------------------------------------------------- stmts
@dataclass
class Stmt:
    kind: str = ""       # let ret expr if for match with assert assign while
    span: Span = ZERO
    name: str = ""
    own: str = ""                        # let: "", "own", "~"
    ty: object = None                    # TyRef annotation (let)
    expr: object = None
    cond: object = None
    then: list = field(default_factory=list)
    els: list = field(default_factory=list)
    var: str = ""                        # for-loop variable / assign target root
    target: object = None                # assign target expr
    cases: list = field(default_factory=list)  # match: [(pattern, expr|list, is_block)]
    mock_eff: str = ""                   # with: effect name when FS.mock(...) form
    mut: bool = False                    # let from `mut` keyword (reassignable)


@dataclass
class Pattern:
    kind: str = ""       # wild bind int str bool variant
    value: object = None
    span: Span = ZERO
    args: list = field(default_factory=list)  # payload sub-patterns (variant)


# ---------------------------------------------------------------- items
@dataclass
class Param:
    name: str = ""
    ty: object = None                    # TyRef | None
    own: str = ""                        # "", "~", "own"
    attrs: list = field(default_factory=list)  # e.g. [Attr("secret")]
    span: Span = ZERO

    @property
    def secret(self) -> bool:
        return any(a.name == "secret" for a in self.attrs)


@dataclass
class FnDef:
    name: str = ""
    pub: bool = False
    params: list = field(default_factory=list)   # [Param]
    generics: list = field(default_factory=list)  # [(name, bound_text)]
    ret: object = None                   # TyRef | None (-> void)
    effects: list = field(default_factory=list)  # ["IO", "FS", ...]
    err_ty: object = None              # TyRef | None: !Err(T) payload constraint
    effect_span_end: int = 0             # byte offset for agent fix insertion
    reqs: list = field(default_factory=list)     # [Expr]
    enss: list = field(default_factory=list)     # [Expr]
    body: list = field(default_factory=list)     # [Stmt]
    attrs: list = field(default_factory=list)    # [Attr]
    span: Span = ZERO
    kind: str = "fn"                     # fn | test | prop | verify
    title: str = ""                      # original test/prop/verify name
    is_async: bool = False               # async fn -> Task[T] at call sites
    is_extern: bool = False              # extern fn -> native FFI, no body


@dataclass
class TypeDef:
    name: str = ""
    pub: bool = False
    kind: str = "struct"                 # struct | alias(refined)
    fields: list = field(default_factory=list)   # [(name, TyRef)]
    base: object = None                  # TyRef for alias
    where: object = None                 # Expr for refined alias
    attrs: list = field(default_factory=list)
    span: Span = ZERO


@dataclass
class EnumDef:
    name: str = ""
    pub: bool = False
    variants: list = field(default_factory=list)  # [str]
    attrs: list = field(default_factory=list)
    span: Span = ZERO


@dataclass
class FileAST:
    imports: list = field(default_factory=list)  # [(path_text, [tree items], span)]
    items: list = field(default_factory=list)    # FnDef | TypeDef | EnumDef
    module: str = "main"
    path: str = ""
