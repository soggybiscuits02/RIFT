"""rift bindgen: C header -> Rift `extern fn` declarations.

Parses simple top-level C prototypes and emits FFI declarations the
Tier-0 checker accepts directly. Anything the v1 mapper cannot
express faithfully (function pointers, varargs, static/inline
functions, structs passed by value, arrays) becomes a
`# TODO(rift-bindgen)` comment — never a guessed signature.

Type mapping (C -> Rift), matching the locked FFI table:
  void                  -> (omitted return) / params: not allowed
  char* (incl. const)   -> str     (other T* -> Ptr, opaque handle)
  T** / void* / unknown -> Ptr     (out-params need a C shim, v1)
  int32_t, int          -> i32     uint32_t, unsigned int -> u32
  int64_t, long long    -> i64     uint64_t, unsigned long long -> u64
  long (LP64)           -> i64     unsigned long -> u64
  int8/16_t, short      -> i32     uint8/16_t, unsigned short -> u32
  float / double        -> f32 / f64    bool, _Bool -> bool
  size_t -> u64, ssize_t / ptrdiff_t / intptr_t -> i64, uintptr_t -> u64
  typedef'd names resolve through the alias table when recorded.
"""
import re

_BASE = {
    "int8_t": "i32", "uint8_t": "u32", "int16_t": "i32", "uint16_t": "u32",
    "int32_t": "i32", "uint32_t": "u32", "int64_t": "i64", "uint64_t": "u64",
    "char": "i32", "signed char": "i32", "unsigned char": "u32",
    "short": "i32", "short int": "i32", "unsigned short": "u32",
    "unsigned short int": "u32",
    "int": "i32", "signed int": "i32", "signed": "i32",
    "unsigned": "u32", "unsigned int": "u32",
    "long": "i64", "long int": "i64", "signed long": "i64",
    "unsigned long": "u64", "unsigned long int": "u64",
    "long long": "i64", "long long int": "i64",
    "unsigned long long": "u64", "unsigned long long int": "u64",
    "float": "f32", "double": "f64",
    "bool": "bool", "_Bool": "bool",
    "size_t": "u64", "ssize_t": "i64", "ptrdiff_t": "i64",
    "intptr_t": "i64", "uintptr_t": "u64",
}

_RIFT_KEYWORDS = {
    "fn", "let", "mut", "type", "enum", "if", "else", "for", "in",
    "match", "ret", "use", "pub", "test", "prop", "req", "ens", "with",
    "as", "await", "where", "own", "verify", "old", "while", "assert",
    "extern", "async", "par",
}

_STRIP_WORDS = {
    "const", "volatile", "restrict", "__restrict", "__restrict__",
    "__const", "__const__", "__volatile__", "extern", "__extern",
    "__inline", "__inline__", "__stdcall", "__cdecl", "__fastcall",
    "API_ENTRY", "__declspec",
}


def _strip_comments(text):
    text = re.sub(r"/\*.*?\*/", " ", text, flags=re.S)
    text = re.sub(r"//[^\n]*", "", text)
    return text


def _strip_preprocessor(text):
    return "\n".join(l for l in text.splitlines()
                     if not l.lstrip().startswith("#"))


def _remove_brace_blocks(text):
    """Remove balanced {...} regions (struct/enum bodies, function
    definitions). Returns (clean_text, n_removed)."""
    out = []
    depth = 0
    removed = 0
    for ch in text:
        if ch == "{":
            if depth == 0:
                removed += 1
            depth += 1
            out.append(" ")
        elif ch == "}":
            depth -= 1
            out.append(" ")
        elif depth == 0:
            out.append(ch)
        else:
            out.append(" ")
    return "".join(out), removed


def _clean_type(raw):
    raw = re.sub(r"__attribute__\s*\(\(.*?\)\)", " ", raw, flags=re.S)
    raw = re.sub(r"__declspec\s*\(.*?\)", " ", raw)
    words = [w for w in re.split(r"\s+", raw.strip()) if w and w not in _STRIP_WORDS]
    return " ".join(words)


def _map_type(base, stars, aliases):
    """Map (base words, star count) -> Rift type name or None."""
    if stars >= 2:
        return "Ptr"
    if stars == 1:
        if base == "char":
            return "str"
        return "Ptr"
    if base == "void":
        return "void"
    if base in _BASE:
        return _BASE[base]
    if base in aliases:
        return aliases[base]
    words = base.split()
    if len(words) == 1:
        # Unknown single identifier: typedef'd or struct-tagged opaque
        # handle passed by value is not expressible; a bare unknown
        # name most often appears pointer-less in prototypes only via
        # typedefs we failed to resolve. Treat as unsupported.
        return None
    return None


def _parse_param(text, aliases, idx):
    """-> (name, rift_type) or ('*todo*', reason)."""
    p = text.strip()
    if not p:
        return (f"arg{idx}", None)
    if p == "...":
        return (None, "varargs")
    if "(" in p:
        return (None, "function-pointer parameter")
    is_array = p.endswith("]")
    if is_array:
        p = re.sub(r"\[[^\]]*\]\s*$", "", p).strip()
    stars = p.count("*")
    p_nostar = p.replace("*", " ")
    words = [w for w in re.split(r"\s+", p_nostar.strip()) if w]
    if not words:
        return (None, "unnamed pointer parameter")
    # name = last word if >1 word and last word is not a known type word
    joined = " ".join(words)
    if len(words) >= 2 and words[-1] not in _BASE and words[-1] not in aliases \
            and not (len(words) == 2 and joined in _BASE):
        name = words[-1]
        base = " ".join(words[:-1])
    else:
        name = f"arg{idx}"
        base = joined
    base = _clean_type(base)
    if is_array:
        stars = max(stars, 1)
    rt = _map_type(base, stars, aliases)
    if rt is None or rt == "void":
        return (None, f"parameter type '{base}'{'*' * stars}")
    if name in _RIFT_KEYWORDS:
        name = name + "_"
    return (name, rt)


def bindgen_header(text, source_name="header.h"):
    """C header text -> Rift source with extern fn declarations."""
    text = _strip_comments(text)
    text = _strip_preprocessor(text)
    text, n_blocks = _remove_brace_blocks(text)
    aliases = {}
    out = [f"# generated by rift bindgen from {source_name} — review before use",
           "# types: char* -> str, other pointers -> Ptr (opaque); "
           "double-pointers/out-params need a C shim"]
    if n_blocks:
        out.append(f"# TODO(rift-bindgen): {n_blocks} brace block(s) removed "
                   "(struct/enum bodies, function definitions) — "
                   "bind those by hand if needed")
    for stmt in text.split(";"):
        s = " ".join(stmt.split())
        if not s:
            continue
        if s.startswith("typedef"):
            _handle_typedef(s, aliases, out)
            continue
        decl = _handle_prototype(s, aliases)
        if decl:
            out.append(decl)
    return "\n".join(out) + "\n"


def _handle_typedef(s, aliases, out):
    body = s[len("typedef"):].strip()
    if "(" in body:
        out.append(f"# TODO(rift-bindgen): function-pointer typedef skipped: "
                   f"{body[:60]}")
        return
    stars = body.count("*")
    words = [w for w in re.split(r"\s+", body.replace("*", " ").strip()) if w]
    if len(words) < 2:
        return
    name = words[-1]
    base = _clean_type(" ".join(words[:-1]))
    if stars >= 1 or base.startswith("struct ") or base.startswith("enum ") \
            or base.startswith("union "):
        aliases[name] = "Ptr"
        return
    rt = _map_type(base, 0, aliases)
    if rt and rt != "void":
        aliases[name] = rt


def _handle_prototype(s, aliases):
    m = re.match(r"^(.*?)\**\s*([A-Za-z_]\w*)\s*\((.*)\)\s*$", s, flags=re.S)
    if not m:
        return f"# TODO(rift-bindgen): unparsed declaration skipped: {s[:60]}"
    ret_raw, name, params_raw = m.group(1), m.group(2), m.group(3)
    if name in _RIFT_KEYWORDS:
        return f"# TODO(rift-bindgen): '{name}' is a Rift keyword: {s[:60]}"
    # stars may have been absorbed by the regex \**; count them in
    # the full prefix before the function name instead
    ret_stars = s[:m.start(2)].count("*")
    ret_base = _clean_type(ret_raw.replace("*", " "))
    if ret_raw.strip().startswith(("static", "inline")) or \
            re.search(r"\bstatic\b", ret_raw):
        return f"# TODO(rift-bindgen): static/inline function cannot be bound: {name}"
    params_raw = params_raw.strip()
    fparams = []
    if params_raw and params_raw != "void":
        parts = _split_params(params_raw)
        for i, p in enumerate(parts):
            pname, pty = _parse_param(p, aliases, i)
            if pname is None:
                return (f"# TODO(rift-bindgen): {name} skipped "
                        f"({pty} in parameter {i + 1})")
            fparams.append(f"{pname}: {pty}")
    ret = _map_type(ret_base, ret_stars, aliases)
    if ret is None:
        return f"# TODO(rift-bindgen): {name} skipped (return type '{ret_base}') " \
               f"— struct-by-value or unknown; wrap in a C shim returning Ptr"
    sig = f"extern fn {name}({', '.join(fparams)})"
    if ret != "void":
        sig += f" -> {ret}"
    sig += " !Unsafe"
    return sig


def _split_params(text):
    parts, depth, cur = [], 0, ""
    for ch in text:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append(cur)
            cur = ""
        else:
            cur += ch
    if cur.strip():
        parts.append(cur)
    return parts
