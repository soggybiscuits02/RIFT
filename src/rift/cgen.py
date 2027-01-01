"""Native code generation: RIR -> C -> gcc (native) / zig cc (WASI).

One C source, two backends, identical semantics:

* integers are i64; arithmetic overflow and division by zero trap
  (`E152`) — values never wrap and never become unbounded;
* call depth is limited to 1000 nested calls (`E163`) on every backend;
* runtime errors print `<code> <msg> [<symbol>]` to stderr and exit 1
  on interp, native, and WASI alike;
* fallible capability failures (missing file, bad JSON) return an ERR
  sentinel that unwinds to the nearest `?` propagate site, exactly
  like the interpreter's _ReturnNone.

Constructs outside the native subset (capability mocks other than
FS/Net/IO) fail codegen with `E300` naming the construct — the
native subset is explicit, mirroring the interpreter's semantics
inside that subset.
"""
from __future__ import annotations

import json
import re
import shutil
import subprocess
import sys


class CodegenError(Exception):
    pass


def sanitize(name: str) -> str:
    s = re.sub(r"[^A-Za-z0-9_]", "_", name)
    return s


def _sy(qname: str) -> str:
    return "fn_" + sanitize(qname)


RUNTIME_C = r"""
#define _POSIX_C_SOURCE 200809L
#define _DEFAULT_SOURCE 1
#define _DEFAULT_SOURCE 1
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdbool.h>
#include <math.h>
#include <time.h>
#include <ctype.h>
#ifndef _WIN32
#include <unistd.h>
#endif

enum { T_NONE, T_INT, T_FLOAT, T_STR, T_BOOL, T_LIST, T_STRUCT, T_ENUM, T_ERR, T_PTR, T_DICT, T_CLOSURE };
typedef struct Val Val;
struct Val {
    int tag;
    int64_t i;
    double f;
    const char *s;          /* STR payload / ENUM name / STRUCT type */
    Val **elems;            /* LIST items / STRUCT field values / DICT values */
    char **fnames;          /* STRUCT field names */
    Val **dkeys;            /* DICT keys, parallel to elems */
    long *dtab;             /* DICT hash index: key positions+1, 0 = empty */
    long dtab_cap;          /* dtab capacity, power of two (0 = no index) */
    long len, cap;
    void *user;             /* PTR payload / threaded Mutex pthread_mutex_t* */
};

typedef struct RiftChunk { struct RiftChunk *next; size_t used, cap; } RiftChunk;

/* Per-thread runtime state (threaded mode: _Thread_local; default:
   single-threaded globals, same storage). Each par branch runs against
   its own child state; fuel is split so the total budget is preserved,
   and children merge usage back at join. */
static _Thread_local long long fuel_remaining = -1;
static _Thread_local long long mem_used = 0;
static _Thread_local long long mem_limit = -1;
static _Thread_local int call_depth = 0;
static _Thread_local const char *trap_code = "", *trap_msg = "", *trap_sym = "";
static _Thread_local int trap_fallible = 0;
static _Thread_local RiftChunk *rift_chunk = NULL;
static _Thread_local int tp_is_worker = 0;
static _Thread_local const char *tp_code = "", *tp_msg = "", *tp_sym = "";
static _Thread_local void *tp_hdr = NULL;
static void (*tp_on_worker_trap)(void) = NULL;

static void die_trap(void) {
    fprintf(stderr, "ERROR %s %s (at %s)\n", trap_code, trap_msg, trap_sym);
    exit(1);
}
static Val *trap_now(const char *code, const char *msg, const char *sym) {
    if (tp_is_worker && tp_on_worker_trap) {
        /* threaded par worker: record into the branch arg header and
           exit the thread; the parent re-traps deterministically at
           join (first trapping branch, in branch order, wins). */
        tp_code = code; tp_msg = msg; tp_sym = sym;
        tp_on_worker_trap();   /* never returns */
    }
    trap_code = code; trap_msg = msg; trap_sym = sym; trap_fallible = 0;
    die_trap();
    return NULL;
}
static Val *trap_fallible_ret(const char *code, const char *msg, const char *sym) {
    static Val errv;
    trap_code = code; trap_msg = msg; trap_sym = sym; trap_fallible = 1;
    errv.tag = T_ERR;
    return &errv;
}
static void clear_trap(void) { trap_fallible = 0; trap_code = ""; trap_msg = ""; trap_sym = ""; }

/* Val structs are never freed by generated code (memory accounting
   is the logical mem_used counter; lists/structs payloads are freed
   separately), so box() bump-allocates zeroed Vals from a growable
   arena instead of one calloc per value. Threaded builds give every
   worker thread its own arena (rift_chunk is _Thread_local there).
   Arena memory is reclaimed by the OS at process exit. */
static void *rift_arena_alloc(size_t n) {
    n = (n + 15) & ~(size_t)15;
    RiftChunk *ch = rift_chunk;
    if (!ch || ch->used + n > ch->cap) {
        size_t cap = (size_t)1 << 20;
        if (n > cap) cap = n;
        ch = (RiftChunk*)malloc(sizeof(RiftChunk) + cap);
        if (!ch) trap_now("E902", "memory limit exceeded", "std::alloc");
        ch->next = rift_chunk; ch->used = 0; ch->cap = cap;
        rift_chunk = ch;
    }
    void *p = (char*)(ch + 1) + ch->used;
    ch->used += n;
    memset(p, 0, n);
    return p;
}
static Val *box(int tag) { Val *v = (Val*)rift_arena_alloc(sizeof(Val)); v->tag = tag; return v; }
static Val *mk_none(void) { return box(T_NONE); }
static Val *mk_int(int64_t x) { Val *v = box(T_INT); v->i = x; return v; }
static Val *mk_float(double x) { Val *v = box(T_FLOAT); v->f = x; return v; }
static Val *mk_bool(int x) { Val *v = box(T_BOOL); v->i = x ? 1 : 0; return v; }
static Val *mk_ptr(void *p) { Val *v = box(T_PTR); v->user = p; return v; }
static Val *mk_strn(const char *s, size_t n) {
    Val *v = box(T_STR); char *p = (char*)malloc(n + 1);
    memcpy(p, s, n); p[n] = 0; v->s = p; v->len = (long)n; return v;
}
static Val *mk_str(const char *s) { return mk_strn(s, strlen(s)); }
static Val *mk_enum(const char *s) { Val *v = box(T_ENUM); v->s = s; return v; }
static Val *mk_list(Val **items, long n) {
    Val *v = box(T_LIST); v->len = n; v->cap = n + 4;
    v->elems = (Val**)malloc(sizeof(Val*) * (size_t)(v->cap));
    for (long k = 0; k < n; k++) v->elems[k] = items[k];
    return v;
}
static Val *mk_struct(const char *type, char **names, Val **vals, long n) {
    Val *v = box(T_STRUCT); v->s = type; v->len = n; v->cap = n + 2;
    v->fnames = (char**)malloc(sizeof(char*) * (size_t)(v->cap));
    v->elems = (Val**)malloc(sizeof(Val*) * (size_t)(v->cap));
    for (long k = 0; k < n; k++) { v->fnames[k] = names[k]; v->elems[k] = vals[k]; }
    return v;
}
static void list_push(Val *l, Val *x) {
    if (l->len >= l->cap) {
        l->cap = l->cap * 2 + 4;
        l->elems = (Val**)realloc(l->elems, sizeof(Val*) * (size_t)l->cap);
    }
    l->elems[l->len++] = x;
}
static int val_eq(Val *a, Val *b);
static Val *mk_dict(void) {
    Val *v = box(T_DICT); v->len = 0; v->cap = 4;
    v->elems = (Val**)malloc(sizeof(Val*) * 4);
    v->dkeys = (Val**)malloc(sizeof(Val*) * 4);
    v->dtab = NULL; v->dtab_cap = 0;
    return v;
}
/* DICT hash index: Val.dtab maps hash(key) -> position+1 (0 = empty),
   power-of-two open addressing. Mirrors val_eq exactly: integral
   floats hash as ints (1 == 1.0), bool stays distinct from int.
   Composite keys are never indexed (linear scan, as before);
   dkeys/elems insertion order is unchanged. dict_del rebuilds. */
static uint64_t dict_key_hash(Val *k, int *indexed) {
    *indexed = 1;
    switch (k->tag) {
        case T_INT: {
            uint64_t x = (uint64_t)k->i + 0x9E3779B97F4A7C15ULL;
            x = (x ^ (x >> 30)) * 0xBF58476D1CE4E5B9ULL;
            x = (x ^ (x >> 27)) * 0x94D049BB133111EBULL;
            return x ^ (x >> 31);
        }
        case T_FLOAT: {
            double f = k->f;
            if (f >= -9223372036854775808.0 && f < 9223372036854775808.0 && f == (double)(int64_t)f) {
                uint64_t x = (uint64_t)(int64_t)f + 0x9E3779B97F4A7C15ULL;
                x = (x ^ (x >> 30)) * 0xBF58476D1CE4E5B9ULL;
                x = (x ^ (x >> 27)) * 0x94D049BB133111EBULL;
                return x ^ (x >> 31);
            }
            uint64_t bits; memcpy(&bits, &f, sizeof(bits));
            return (bits ^ (bits >> 32)) * 0x9E3779B97F4A7C15ULL;
        }
        case T_BOOL: return ((uint64_t)(k->i ? 1 : 0) + 0xB00B5ULL) * 0xBF58476D1CE4E5B9ULL;
        case T_STR: case T_ENUM: {
            uint64_t h = 1469598103934665603ULL ^ ((uint64_t)(uint32_t)k->tag * 2654435761ULL);
            const unsigned char *p = (const unsigned char *)(k->s ? k->s : "");
            while (*p) { h ^= *p++; h *= 1099511628211ULL; }
            return h;
        }
        case T_NONE: return 0xADE1E57ULL;
        default: *indexed = 0; return 0;
    }
}
static long dict_find(Val *d, Val *k, uint64_t h) {
    long mask = d->dtab_cap - 1;
    long slot = (long)(h & (uint64_t)mask);
    while (d->dtab[slot] != 0) {
        long pos = d->dtab[slot] - 1;
        if (val_eq(d->dkeys[pos], k)) return pos;
        slot = (slot + 1) & mask;
    }
    return -1;
}
static void dict_rehash(Val *d, long newcap) {
    long *nt = (long*)calloc((size_t)newcap, sizeof(long));
    long mask = newcap - 1;
    for (long i = 0; i < d->len; i++) {
        int indexed = 0;
        uint64_t h = dict_key_hash(d->dkeys[i], &indexed);
        if (!indexed) continue;
        long slot = (long)(h & (uint64_t)mask);
        while (nt[slot] != 0) slot = (slot + 1) & mask;
        nt[slot] = i + 1;
    }
    free(d->dtab);
    d->dtab = nt; d->dtab_cap = newcap;
}
static void dict_index_insert(Val *d, long pos) {
    int indexed = 0;
    uint64_t h = dict_key_hash(d->dkeys[pos], &indexed);
    if (!indexed) return;
    if (!d->dtab || (d->len + 1) * 10 > d->dtab_cap * 7) {
        long nc = d->dtab_cap ? d->dtab_cap * 2 : 16;
        while ((d->len + 1) * 10 > nc * 7) nc *= 2;
        dict_rehash(d, nc);   /* len already includes pos */
        return;
    }
    long mask = d->dtab_cap - 1;
    long slot = (long)(h & (uint64_t)mask);
    while (d->dtab[slot] != 0) slot = (slot + 1) & mask;
    d->dtab[slot] = pos + 1;
}
static Val *dict_get(Val *d, Val *k) {
    if (!d || d->tag != T_DICT) return NULL;
    int indexed = 0;
    uint64_t h = dict_key_hash(k, &indexed);
    if (indexed && d->dtab) {
        long pos = dict_find(d, k, h);
        return pos >= 0 ? d->elems[pos] : NULL;
    }
    for (long i = 0; i < d->len; i++) if (val_eq(d->dkeys[i], k)) return d->elems[i];
    return NULL;
}
static int dict_set(Val *d, Val *k, Val *v) {
    /* returns 1 if the key already existed */
    if (!d || d->tag != T_DICT) return 0;
    int indexed = 0;
    uint64_t h = dict_key_hash(k, &indexed);
    if (indexed && d->dtab) {
        long pos = dict_find(d, k, h);
        if (pos >= 0) { d->elems[pos] = v; return 1; }
    } else {
        for (long i = 0; i < d->len; i++)
            if (val_eq(d->dkeys[i], k)) { d->elems[i] = v; return 1; }
    }
    if (d->len >= d->cap) {
        d->cap = d->cap * 2 + 4;
        d->elems = (Val**)realloc(d->elems, sizeof(Val*) * (size_t)d->cap);
        d->dkeys = (Val**)realloc(d->dkeys, sizeof(Val*) * (size_t)d->cap);
    }
    d->dkeys[d->len] = k; d->elems[d->len] = v; d->len++;
    dict_index_insert(d, d->len - 1);
    return 0;
}
static int dict_del(Val *d, Val *k) {
    if (!d || d->tag != T_DICT) return 0;
    for (long i = 0; i < d->len; i++) {
        if (val_eq(d->dkeys[i], k)) {
            for (long j = i + 1; j < d->len; j++) { d->dkeys[j - 1] = d->dkeys[j]; d->elems[j - 1] = d->elems[j]; }
            d->len--;
            if (d->dtab) dict_rehash(d, d->dtab_cap);   /* positions shifted */
            return 1;
        }
    }
    return 0;
}
static Val *dict_get_str(Val *d, const char *k) {
    if (!d || d->tag != T_DICT) return NULL;
    for (long i = 0; i < d->len; i++)
        if (d->dkeys[i] && d->dkeys[i]->tag == T_STR && strcmp(d->dkeys[i]->s, k) == 0) return d->elems[i];
    return NULL;
}
static Val *mk_result(int is_ok, Val *v) {
    Val *r = mk_dict();
    dict_set(r, mk_str("__type__"), mk_str("Result"));
    dict_set(r, mk_str("tag"), mk_str(is_ok ? "Ok" : "Err"));
    dict_set(r, mk_str("value"), v);
    return r;
}
static Val *mk_err_result(const char *code, const char *msg) {
    Val *e = mk_dict();
    dict_set(e, mk_str("code"), mk_str(code));
    dict_set(e, mk_str("msg"), mk_str(msg));
    return mk_result(0, e);
}
static int result_tag(Val *v) {
    Val *t = dict_get_str(v, "__type__");
    Val *tg = dict_get_str(v, "tag");
    if (!t || t->tag != T_STR || strcmp(t->s, "Result") != 0) return -1;
    if (!tg || tg->tag != T_STR) return -1;
    if (strcmp(tg->s, "Ok") == 0) return 1;
    if (strcmp(tg->s, "Err") == 0) return 0;
    return -1;
}
static Val *result_unwrap(Val *v, int *is_err) {
    *is_err = 0;
    int t = result_tag(v);
    if (t == 0) { *is_err = 1; return v; }
    if (t == 1) { Val *x = dict_get_str(v, "value"); return x ? x : mk_none(); }
    return v;
}
static Val *mk_closure(long id, const char *qname, char **names, Val **vals, long n) {
    Val *v = box(T_CLOSURE); v->i = id; v->s = qname; v->len = n; v->cap = n;
    v->fnames = (char**)malloc(sizeof(char*) * (size_t)(n > 0 ? n : 1));
    v->elems = (Val**)malloc(sizeof(Val*) * (size_t)(n > 0 ? n : 1));
    for (long k = 0; k < n; k++) { v->fnames[k] = names[k]; v->elems[k] = vals[k]; }
    return v;
}
static Val *closure_get_str(Val *c, const char *name) {
    if (!c || c->tag != T_CLOSURE) return NULL;
    for (long k = 0; k < c->len; k++) if (strcmp(c->fnames[k], name) == 0) return c->elems[k];
    return NULL;
}
static Val *snap_copy(Val *v) {
    if (!v) return v;
    if (v->tag == T_LIST) {
        Val *r = mk_list(NULL, 0);
        for (long k = 0; k < v->len; k++) list_push(r, v->elems[k]);
        return r;
    }
    if (v->tag == T_CLOSURE) return mk_closure(v->i, v->s, v->fnames, v->elems, v->len);
    if (v->tag == T_DICT) {
        Val *r = mk_dict();
        for (long k = 0; k < v->len; k++) dict_set(r, v->dkeys[k], v->elems[k]);
        return r;
    }
    if (v->tag == T_STRUCT) return mk_struct(v->s, v->fnames, v->elems, v->len);
    return v;
}

static int truthy(Val *v) {
    if (!v || v->tag == T_NONE || v->tag == T_ERR) return 0;
    if (v->tag == T_INT || v->tag == T_BOOL) return v->i != 0;
    if (v->tag == T_FLOAT) return v->f != 0.0;
    if (v->tag == T_STR) return v->len > 0;
    if (v->tag == T_LIST || v->tag == T_STRUCT || v->tag == T_DICT) return v->len > 0;
    return 1;
}
static int is_num(Val *v) { return v && (v->tag == T_INT || v->tag == T_FLOAT || v->tag == T_BOOL); }
static double as_double(Val *v) { return v->tag == T_FLOAT ? v->f : (double)v->i; }

static void fmt_float(double x, char *buf, size_t n) {
    snprintf(buf, n, "%.15g", x);
    if (!strstr(buf, ".") && !strstr(buf, "e") && !strstr(buf, "inf") && !strstr(buf, "nan"))
        strncat(buf, ".0", n - strlen(buf) - 1);
}

static char *fmt_val(Val *v, char *buf, size_t cap);
static char *repr_val(Val *v, char *buf, size_t cap);
static void repr_str_into(char *out, size_t cap, const char *s);
static void json_escape_into(char *out, size_t cap, const char *s) {
    size_t o = 0;
    for (const char *p = s; *p && o + 2 < cap; p++) {
        if (*p == '"' || *p == '\\') { out[o++] = '\\'; out[o++] = *p; }
        else if (*p == '\n') { out[o++] = '\\'; out[o++] = 'n'; }
        else if (*p == '\t') { out[o++] = '\\'; out[o++] = 't'; }
        else out[o++] = *p;
    }
    out[o] = 0;
}
static char *fmt_val(Val *v, char *buf, size_t cap) {
    if (!v) { snprintf(buf, cap, "None"); return buf; }
    switch (v->tag) {
        case T_NONE: snprintf(buf, cap, "None"); break;
        case T_BOOL: snprintf(buf, cap, "%s", v->i ? "true" : "false"); break;
        case T_INT: snprintf(buf, cap, "%lld", (long long)v->i); break;
        case T_FLOAT: fmt_float(v->f, buf, cap); break;
        case T_ENUM: snprintf(buf, cap, "%s", v->s); break;
        case T_PTR: snprintf(buf, cap, "ptr(%p)", v->user); break;
        case T_STR: snprintf(buf, cap, "%s", v->s); break;
        case T_LIST: {
            size_t o = 0; buf[0] = 0;
            if (cap > 1) { buf[o++] = '['; buf[o] = 0; }
            for (long k = 0; k < v->len && o < cap - 2; k++) {
                char tmp[256];
                if (k) { buf[o++] = ','; buf[o++] = ' '; buf[o] = 0; }
                fmt_val(v->elems[k], tmp, sizeof(tmp));
                size_t tl = strlen(tmp);
                if (o + tl >= cap) tl = cap - o - 1;
                memcpy(buf + o, tmp, tl); o += tl; buf[o] = 0;
            }
            if (o + 1 < cap) { buf[o++] = ']'; buf[o] = 0; }
            break;
        }
        case T_STRUCT: {
            size_t o = 0; buf[0] = 0;
            if (cap > 1) { buf[o++] = '{'; buf[o] = 0; }
            int first = 1;
            for (long k = 0; k < v->len && o < cap - 2; k++) {
                char tmp[256];
                if (!first) { buf[o++] = ','; buf[o++] = ' '; buf[o] = 0; }
                first = 0;
                fmt_val(v->elems[k], tmp, sizeof(tmp));
                int w = snprintf(buf + o, cap - o, "%s: %s", v->fnames[k], tmp);
                if (w > 0) o += (size_t)w < cap - o ? (size_t)w : cap - o - 1;
            }
            if (o + 1 < cap) { buf[o++] = '}'; buf[o] = 0; }
            break;
        }
        case T_CLOSURE: {
            char qb[300];
            repr_str_into(qb, sizeof(qb), v->s ? v->s : "");
            int w = snprintf(buf, cap, "('__closure__', %s, {", qb);
            size_t o = w > 0 ? (size_t)w : 0;
            int first = 1;
            for (long k = 0; k < v->len && o < cap - 2; k++) {
                char kb[256], vb[256];
                if (!first) { buf[o++] = ','; buf[o++] = ' '; buf[o] = 0; }
                first = 0;
                repr_str_into(kb, sizeof(kb), v->fnames[k]);
                repr_val(v->elems[k], vb, sizeof(vb));
                int w2 = snprintf(buf + o, cap - o, "%s: %s", kb, vb);
                if (w2 > 0) o += (size_t)w2 < cap - o ? (size_t)w2 : cap - o - 1;
            }
            if (o + 2 < cap) { buf[o++] = '}'; buf[o++] = ')'; buf[o] = 0; }
            break;
        }
        case T_DICT: {
            size_t o = 0; buf[0] = 0;
            if (cap > 1) { buf[o++] = '{'; buf[o] = 0; }
            int first = 1;
            for (long k = 0; k < v->len && o < cap - 2; k++) {
                Val *kk = v->dkeys[k];
                if (kk && kk->tag == T_STR && strcmp(kk->s, "__type__") == 0) continue;
                char tb[256], vb[256];
                if (!first) { buf[o++] = ','; buf[o++] = ' '; buf[o] = 0; }
                first = 0;
                fmt_val(kk, tb, sizeof(tb));
                fmt_val(v->elems[k], vb, sizeof(vb));
                int w = snprintf(buf + o, cap - o, "%s: %s", tb, vb);
                if (w > 0) o += (size_t)w < cap - o ? (size_t)w : cap - o - 1;
            }
            if (o + 1 < cap) { buf[o++] = '}'; buf[o] = 0; }
            break;
        }
        default: snprintf(buf, cap, "?"); break;
    }
    return buf;
}
static void repr_str_into(char *out, size_t cap, const char *s) {
    size_t o = 0;
    int hs = strchr(s, '\'') != NULL, hd = strchr(s, '"') != NULL;
    char q = (hs && !hd) ? '"' : '\'';
    if (o + 1 < cap) out[o++] = q;
    for (const unsigned char *p = (const unsigned char*)s; *p && o + 6 < cap; p++) {
        unsigned char c = *p;
        if (c == '\\') { out[o++] = '\\'; out[o++] = '\\'; }
        else if (c == (unsigned char)q) { out[o++] = '\\'; out[o++] = (char)c; }
        else if (c == '\n') { out[o++] = '\\'; out[o++] = 'n'; }
        else if (c == '\r') { out[o++] = '\\'; out[o++] = 'r'; }
        else if (c == '\t') { out[o++] = '\\'; out[o++] = 't'; }
        else if (c < 0x20 || c == 0x7f) { o += (size_t)snprintf(out + o, cap - o, "\\x%02x", c); }
        else out[o++] = (char)c;
    }
    if (o + 1 < cap) out[o++] = q;
    out[o] = 0;
}
static char *repr_val(Val *v, char *buf, size_t cap) {
    if (!v) { snprintf(buf, cap, "None"); return buf; }
    switch (v->tag) {
        case T_NONE: snprintf(buf, cap, "None"); break;
        case T_BOOL: snprintf(buf, cap, "%s", v->i ? "True" : "False"); break;
        case T_INT: snprintf(buf, cap, "%lld", (long long)v->i); break;
        case T_FLOAT: fmt_float(v->f, buf, cap); break;
        case T_STR: repr_str_into(buf, cap, v->s); break;
        case T_ENUM: { char nb[300]; repr_str_into(nb, sizeof(nb), v->s); snprintf(buf, cap, "('__enum__', %s)", nb); break; }
        case T_LIST: {
            size_t o = 0; buf[0] = 0;
            if (cap > 1) { buf[o++] = '['; buf[o] = 0; }
            for (long k = 0; k < v->len && o < cap - 2; k++) {
                char tmp[256];
                if (k) { buf[o++] = ','; buf[o++] = ' '; buf[o] = 0; }
                repr_val(v->elems[k], tmp, sizeof(tmp));
                size_t tl = strlen(tmp);
                if (o + tl >= cap) tl = cap - o - 1;
                memcpy(buf + o, tmp, tl); o += tl; buf[o] = 0;
            }
            if (o + 1 < cap) { buf[o++] = ']'; buf[o] = 0; }
            break;
        }
        case T_CLOSURE: {
            char qb[300];
            repr_str_into(qb, sizeof(qb), v->s ? v->s : "");
            int w = snprintf(buf, cap, "('__closure__', %s, {", qb);
            size_t o = w > 0 ? (size_t)w : 0;
            int first = 1;
            for (long k = 0; k < v->len && o < cap - 2; k++) {
                char kb[256], vb[256];
                if (!first) { buf[o++] = ','; buf[o++] = ' '; buf[o] = 0; }
                first = 0;
                repr_str_into(kb, sizeof(kb), v->fnames[k]);
                repr_val(v->elems[k], vb, sizeof(vb));
                int w2 = snprintf(buf + o, cap - o, "%s: %s", kb, vb);
                if (w2 > 0) o += (size_t)w2 < cap - o ? (size_t)w2 : cap - o - 1;
            }
            if (o + 2 < cap) { buf[o++] = '}'; buf[o++] = ')'; buf[o] = 0; }
            break;
        }
        case T_DICT: {
            size_t o = 0; buf[0] = 0;
            if (cap > 1) { buf[o++] = '{'; buf[o] = 0; }
            int first = 1;
            for (long k = 0; k < v->len && o < cap - 2; k++) {
                char tb[256], vb[256];
                if (!first) { buf[o++] = ','; buf[o++] = ' '; buf[o] = 0; }
                first = 0;
                repr_val(v->dkeys[k], tb, sizeof(tb));
                repr_val(v->elems[k], vb, sizeof(vb));
                int w = snprintf(buf + o, cap - o, "%s: %s", tb, vb);
                if (w > 0) o += (size_t)w < cap - o ? (size_t)w : cap - o - 1;
            }
            if (o + 1 < cap) { buf[o++] = '}'; buf[o] = 0; }
            break;
        }
        default: fmt_val(v, buf, cap); break;
    }
    return buf;
}
static const char *py_type_name_c(Val *v) {
    if (!v) return "NoneType";
    switch (v->tag) {
        case T_NONE: return "NoneType";
        case T_BOOL: return "bool";
        case T_INT: return "int";
        case T_FLOAT: return "float";
        case T_STR: return "str";
        case T_LIST: return "list";
        case T_STRUCT: case T_DICT: return "dict";
        case T_ENUM: case T_CLOSURE: return "tuple";
        case T_PTR: return "PtrVal";
        default: return "object";
    }
}
static char *py_str_val(Val *v, char *buf, size_t cap) {
    /* Python str(v) for hash/json dict keys */
    if (!v) { snprintf(buf, cap, "None"); return buf; }
    switch (v->tag) {
        case T_STR: snprintf(buf, cap, "%s", v->s); break;
        case T_BOOL: snprintf(buf, cap, "%s", v->i ? "True" : "False"); break;
        case T_LIST: case T_DICT: case T_ENUM: repr_val(v, buf, cap); break;
        default: fmt_val(v, buf, cap); break;
    }
    return buf;
}
static int val_in(Val *cont, Val *item, const char *sym) {
    if (cont && cont->tag == T_LIST) {
        for (long k = 0; k < cont->len; k++) if (val_eq(cont->elems[k], item)) return 1;
        return 0;
    }
    if (cont && cont->tag == T_STR) {
        if (!item || item->tag != T_STR) {
            char m[128];
            snprintf(m, sizeof(m), "'in <string>' requires string as left operand, not %s", py_type_name_c(item));
            trap_now("E153", m, sym);
        }
        return item->len == 0 || strstr(cont->s, item->s) != NULL;
    }
    if (cont && cont->tag == T_DICT) {
        return dict_get(cont, item) != NULL;
    }
    if (cont && cont->tag == T_ENUM) {
        if (val_eq(mk_str("__enum__"), item)) return 1;
        if (cont->s && val_eq(mk_str(cont->s), item)) return 1;
        return 0;
    }
    if (cont && cont->tag == T_CLOSURE) {
        if (val_eq(mk_str("__closure__"), item)) return 1;
        if (cont->s && val_eq(mk_str(cont->s), item)) return 1;
        Val *d = mk_dict();
        for (long k = 0; k < cont->len; k++) dict_set(d, mk_str(cont->fnames[k]), cont->elems[k]);
        return val_eq(d, item) != 0;
    }
    {
        char m[128];
        snprintf(m, sizeof(m), "argument of type '%s' is not iterable", py_type_name_c(cont));
        trap_now("E153", m, sym);
    }
    return 0;
}
static int val_eq(Val *a, Val *b) {
    if (!a || !b) return a == b;
    if (is_num(a) && is_num(b) && a->tag != T_BOOL && b->tag != T_BOOL) {
        if (a->tag == T_FLOAT || b->tag == T_FLOAT) return as_double(a) == as_double(b);
        return a->i == b->i;
    }
    if (a->tag != b->tag) return 0;
    switch (a->tag) {
        case T_NONE: return 1;
        case T_INT: case T_BOOL: return a->i == b->i;
        case T_FLOAT: return a->f == b->f;
        case T_PTR: return a->user == b->user;
        case T_STR: case T_ENUM: return strcmp(a->s, b->s) == 0;
        case T_LIST:
            if (a->len != b->len) return 0;
            for (long k = 0; k < a->len; k++) if (!val_eq(a->elems[k], b->elems[k])) return 0;
            return 1;
        case T_CLOSURE: {
            if (a->i != b->i || a->len != b->len) return 0;
            for (long k = 0; k < a->len; k++) {
                Val *bv = NULL;
                for (long j = 0; j < b->len; j++)
                    if (strcmp(a->fnames[k], b->fnames[j]) == 0) { bv = b->elems[j]; break; }
                if (!bv || !val_eq(a->elems[k], bv)) return 0;
            }
            return 1;
        }
        case T_DICT:
            if (a->len != b->len) return 0;
            for (long k = 0; k < a->len; k++) {
                Val *bv = dict_get(b, a->dkeys[k]);
                if (!bv || !val_eq(a->elems[k], bv)) return 0;
            }
            return 1;
        case T_STRUCT:
            if (a->len != b->len) return 0;
            for (long k = 0; k < a->len; k++) {
                if (strcmp(a->fnames[k], b->fnames[k]) != 0) return 0;
                if (!val_eq(a->elems[k], b->elems[k])) return 0;
            }
            return 1;
    }
    return 0;
}
static int val_cmp(Val *a, Val *b, const char *sym) {
    if (is_num(a) && is_num(b)) {
        if (a->tag == T_FLOAT || b->tag == T_FLOAT) {
            double x = as_double(a), y = as_double(b);
            return x < y ? -1 : x > y ? 1 : 0;
        }
        return a->i < b->i ? -1 : a->i > b->i ? 1 : 0;
    }
    if (a && b && a->tag == T_STR && b->tag == T_STR) {
        int c = strcmp(a->s, b->s);
        return c < 0 ? -1 : c > 0 ? 1 : 0;
    }
    trap_now("E153", "bad operands for comparison", sym);
    return 0;
}


/* deterministic FNV-1a hash over a canonical tagged encoding;
   mirrored byte-for-byte by Machine._hash_value in interp.py */
static void hash_feed(uint64_t *h, unsigned char b) { *h ^= (uint64_t)b; *h *= 1099511628211ULL; }
static void hash_bytes(uint64_t *h, const unsigned char *p, size_t n) { for (size_t k = 0; k < n; k++) hash_feed(h, p[k]); }
static void hash_u64(uint64_t *h, uint64_t x) { for (int k = 0; k < 8; k++) hash_feed(h, (unsigned char)((x >> (8 * k)) & 0xff)); }
static void hash_strn(uint64_t *h, const char *s, long long n) {
    if (!s) { hash_u64(h, 0); return; }
    if (n <= 0) n = (long long)strlen(s);
    hash_u64(h, (uint64_t)n);
    hash_bytes(h, (const unsigned char *)s, (size_t)n);
}
static void hash_val(uint64_t *h, Val *v) {
    if (!v || v->tag == T_NONE || v->tag == T_ERR) { hash_feed(h, 0); return; }
    switch (v->tag) {
        case T_BOOL: hash_feed(h, 1); hash_feed(h, v->i ? 1 : 0); break;
        case T_INT: hash_feed(h, 2); hash_u64(h, (uint64_t)v->i); break;
        case T_FLOAT: { hash_feed(h, 3); uint64_t bits; memcpy(&bits, &v->f, 8); hash_u64(h, bits); break; }
        case T_STR: hash_feed(h, 4); hash_strn(h, v->s, v->len); break;
        case T_LIST:
            hash_feed(h, 6); hash_u64(h, (uint64_t)v->len);
            for (long k = 0; k < v->len; k++) hash_val(h, v->elems[k]);
            break;
        case T_STRUCT:
            hash_feed(h, 7); hash_strn(h, v->s, 0); hash_u64(h, (uint64_t)v->len);
            for (long k = 0; k < v->len; k++) { hash_strn(h, v->fnames[k], 0); hash_val(h, v->elems[k]); }
            break;
        case T_ENUM: hash_feed(h, 8); hash_strn(h, v->s, 0); break;
        case T_CLOSURE: {
            hash_feed(h, 6); hash_u64(h, 3);
            hash_feed(h, 4); hash_strn(h, "__closure__", 11);
            hash_feed(h, 4); hash_strn(h, v->s ? v->s : "", 0);
            hash_feed(h, 7); hash_strn(h, "dict", 4); hash_u64(h, (uint64_t)v->len);
            for (long k = 0; k < v->len; k++) { hash_strn(h, v->fnames[k], 0); hash_val(h, v->elems[k]); }
            break;
        }
        case T_DICT: {
            hash_feed(h, 7);
            Val *tn = dict_get_str(v, "__type__");
            hash_strn(h, (tn && tn->tag == T_STR) ? tn->s : "dict", 0);
            long cnt = 0;
            for (long k = 0; k < v->len; k++)
                if (!(v->dkeys[k] && v->dkeys[k]->tag == T_STR && strcmp(v->dkeys[k]->s, "__type__") == 0)) cnt++;
            hash_u64(h, (uint64_t)cnt);
            for (long k = 0; k < v->len; k++) {
                Val *kk = v->dkeys[k];
                if (kk && kk->tag == T_STR && strcmp(kk->s, "__type__") == 0) continue;
                char kb[512];
                py_str_val(kk, kb, sizeof(kb));
                hash_strn(h, kb, (long long)strlen(kb));
                hash_val(h, v->elems[k]);
            }
            break;
        }
        default: hash_feed(h, 5); break;
    }
}
static uint64_t hash_value(Val *v) {
    uint64_t h = 14695981039346656037ULL;
    hash_val(&h, v);
    return h & 0x7fffffffffffffffULL;
}

static void charge_fuel(long long cost, const char *sym) {
    if (fuel_remaining < 0) return;
    fuel_remaining -= cost;
    if (fuel_remaining < 0) trap_now("E901", "fuel exhausted", sym);
}
static void charge_mem(long long n, const char *sym) {
    mem_used += n;
    if (mem_limit >= 0 && mem_used > mem_limit)
        trap_now("E902", "memory limit exceeded", sym);
}
static void free_mem(long long n) { mem_used -= n; if (mem_used < 0) mem_used = 0; }

/* ---- arithmetic with i64 trap semantics ---- */
static Val *arith(const char *op, Val *a, Val *b, const char *sym) {
    if (a->tag == T_INT && b->tag == T_INT) {
        int64_t r;
        if (op[0] == '+' && !__builtin_add_overflow(a->i, b->i, &r)) return mk_int(r);
        if (op[0] == '-' && op[1] == 0 && !__builtin_sub_overflow(a->i, b->i, &r)) return mk_int(r);
        if (op[0] == '*' && op[1] == 0 && !__builtin_mul_overflow(a->i, b->i, &r)) return mk_int(r);
        if (strcmp(op, "/") == 0) {
            if (b->i == 0) trap_now("E152", "division by zero", sym);
            if (a->i == INT64_MIN && b->i == -1) trap_now("E152", "integer overflow", sym);
            return mk_int(a->i / b->i);
        }
        if (strcmp(op, "%") == 0) {
            if (b->i == 0) trap_now("E152", "division by zero", sym);
            if (a->i == INT64_MIN && b->i == -1) return mk_int(0);
            return mk_int(a->i % b->i);
        }
        if (strcmp(op, "&") == 0) return mk_int(a->i & b->i);
        if (strcmp(op, "^") == 0) return mk_int(a->i ^ b->i);
        trap_now("E152", "integer overflow", sym);
    }
    if (op[0] == '+' && a->tag == T_STR && b->tag == T_STR) {
        char *p = (char*)malloc((size_t)(a->len + b->len + 1));
        strcpy(p, a->s); strcat(p, b->s);
        return mk_strn(p, (size_t)(a->len + b->len));
    }
    if (op[0] == '+' && a->tag == T_LIST && b->tag == T_LIST) {
        Val *r = mk_list(a->elems, a->len);
        for (long k = 0; k < b->len; k++) list_push(r, b->elems[k]);
        return r;
    }
    if (is_num(a) && is_num(b)) {
        double x = as_double(a), y = as_double(b), r = 0;
        if (strcmp(op, "+") == 0) r = x + y;
        else if (strcmp(op, "-") == 0) r = x - y;
        else if (strcmp(op, "*") == 0) r = x * y;
        else if (strcmp(op, "/") == 0) { if (y == 0) trap_now("E152", "division by zero", sym); r = x / y; }
        else if (strcmp(op, "%") == 0) { if (y == 0) trap_now("E152", "division by zero", sym); r = fmod(x, y); }
        else trap_now("E153", "bad operands for arithmetic", sym);
        return mk_float(r);
    }
    trap_now("E153", "bad operands for arithmetic", sym);
    return NULL;
}
static Val *negate(Val *a, const char *sym) {
    if (a->tag == T_INT) {
        if (a->i == INT64_MIN) trap_now("E152", "integer overflow", sym);
        return mk_int(-a->i);
    }
    if (a->tag == T_FLOAT) return mk_float(-a->f);
    if (a->tag == T_BOOL) return mk_int(-a->i);
    trap_now("E153", "bad operand for unary -", sym);
    return NULL;
}
static long long len_of(Val *v, const char *sym) {
    if (!v) trap_now("E153", "len of None", sym);
    if (v->tag == T_CLOSURE) return 3;
    if (v->tag == T_LIST || v->tag == T_STRUCT || v->tag == T_DICT) return v->len;
    if (v->tag == T_STR) return v->len;
    if (v->tag == T_ENUM) return (long long)strlen(v->s);
    trap_now("E153", "len() argument has no length", sym);
    return 0;
}
static Val *index_get(Val *arr, Val *idxv, const char *sym, int elided) {
    if (arr && arr->tag == T_DICT) {
        Val *r = dict_get(arr, idxv);
        if (r) return r;
        if (elided) return mk_none();
        char kb[512], m[640];
        repr_val(idxv, kb, sizeof(kb));
        snprintf(m, sizeof(m), "key not found: %s", kb);
        trap_now("E150", m, sym);
        return NULL;
    }
    if (!idxv || idxv->tag != T_INT) trap_now("E150", "index is not an integer", sym);
    long long i = (long long)idxv->i;
    if (arr && arr->tag == T_LIST) {
        if (i < 0 || i >= arr->len) {
            char m[128]; snprintf(m, sizeof(m), "index out of bounds: %lld (len %lld)", i, arr->len);
            trap_now("E150", m, sym);
        }
        return arr->elems[i];
    }
    if (arr && arr->tag == T_STR) {
        if (i < 0 || i >= arr->len) {
            char m[128]; snprintf(m, sizeof(m), "index out of bounds: %lld (len %lld)", i, arr->len);
            trap_now("E150", m, sym);
        }
        return mk_strn(arr->s + i, 1);
    }
    trap_now("E150", "cannot index value", sym);
    return NULL;
}
static Val *field_get(Val *o, const char *f, const char *sym) {
    if (o && o->tag == T_DICT) {
        Val *r = dict_get_str(o, f);
        if (r) return r;
    }
    if (o && o->tag == T_STRUCT) {
        for (long k = 0; k < o->len; k++)
            if (strcmp(o->fnames[k], f) == 0) return o->elems[k];
    }
    char m[256], fb[96];
    fmt_val(o, fb, sizeof(fb));
    snprintf(m, sizeof(m), "no field '%s' on %s", f, fb);
    trap_now("E151", m, sym);
    return NULL;
}
static void field_set(Val *o, const char *f, Val *val, const char *sym) {
    if (o && o->tag == T_DICT) { dict_set(o, mk_str(f), val); return; }
    if (!o || o->tag != T_STRUCT) trap_now("E151", "field set on non-struct", sym);
    for (long k = 0; k < o->len; k++)
        if (strcmp(o->fnames[k], f) == 0) { o->elems[k] = val; return; }
    if (o->len >= o->cap) {
        o->cap = o->cap * 2 + 2;
        o->fnames = (char**)realloc(o->fnames, sizeof(char*) * (size_t)o->cap);
        o->elems = (Val**)realloc(o->elems, sizeof(Val*) * (size_t)o->cap);
    }
    o->fnames[o->len] = (char*)f;
    o->elems[o->len] = val;
    o->len++;
}

/* ---- JSON ---- */
typedef struct { const char *p; int failed; } JParse;
static Val *json_parse_value(JParse *j);
static void jws(JParse *j) { while (*j->p && isspace((unsigned char)*j->p)) j->p++; }
static int hexv(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return 0;
}
static void utf8_encode(char *out, unsigned cp, int *n) {
    if (cp < 0x80) { out[(*n)++] = (char)cp; }
    else if (cp < 0x800) { out[(*n)++] = (char)(0xC0 | (cp >> 6)); out[(*n)++] = (char)(0x80 | (cp & 0x3F)); }
    else { out[(*n)++] = (char)(0xE0 | (cp >> 12)); out[(*n)++] = (char)(0x80 | ((cp >> 6) & 0x3F)); out[(*n)++] = (char)(0x80 | (cp & 0x3F)); }
}
static Val *json_parse_string(JParse *j) {
    if (*j->p != '"') { j->failed = 1; return mk_none(); }
    j->p++;
    size_t cap = 64, n = 0;
    char *buf = (char*)malloc(cap);
    while (*j->p && *j->p != '"') {
        unsigned char c = (unsigned char)*j->p++;
        if (c == '\\') {
            char e = *j->p ? *j->p++ : 0;
            if (e == 'u') {
                unsigned cp = 0;
                for (int k = 0; k < 4 && *j->p; k++) { cp = cp * 16 + (unsigned)hexv(*j->p++); }
                if (cp >= 0xD800 && cp <= 0xDBFF && j->p[0] == '\\' && j->p[1] == 'u') {
                    j->p += 2; unsigned lo = 0;
                    for (int k = 0; k < 4 && *j->p; k++) { lo = lo * 16 + (unsigned)hexv(*j->p++); }
                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                }
                if (n + 4 >= cap) { cap *= 2; buf = (char*)realloc(buf, cap); }
                utf8_encode(buf, cp, (int*)&n);
                continue;
            }
            c = e == 'n' ? '\n' : e == 't' ? '\t' : e == 'r' ? '\r' : e == 'b' ? '\b' : e == 'f' ? '\f' : (unsigned char)e;
        }
        if (n + 1 >= cap) { cap *= 2; buf = (char*)realloc(buf, cap); }
        buf[n++] = (char)c;
    }
    if (*j->p == '"') j->p++; else j->failed = 1;
    return mk_strn(buf, n);
}
static Val *json_parse_value(JParse *j) {
    jws(j);
    char c = *j->p;
    if (c == '{') {
        j->p++;
        Val *d = mk_dict();
        jws(j);
        if (*j->p == '}') { j->p++; return d; }
        while (1) {
            jws(j);
            Val *k = json_parse_string(j);
            jws(j);
            if (*j->p == ':') j->p++; else j->failed = 1;
            Val *v = json_parse_value(j);
            dict_set(d, k, v);
            jws(j);
            if (*j->p == ',') { j->p++; continue; }
            if (*j->p == '}') { j->p++; break; }
            j->failed = 1; break;
        }
        return d;
    }
    if (c == '[') {
        j->p++;
        Val *lst = mk_list(NULL, 0);
        jws(j);
        if (*j->p == ']') { j->p++; return lst; }
        while (1) {
            list_push(lst, json_parse_value(j));
            jws(j);
            if (*j->p == ',') { j->p++; continue; }
            if (*j->p == ']') { j->p++; break; }
            j->failed = 1; break;
        }
        return lst;
    }
    if (c == '"') return json_parse_string(j);
    if (!strncmp(j->p, "true", 4)) { j->p += 4; return mk_bool(1); }
    if (!strncmp(j->p, "false", 5)) { j->p += 5; return mk_bool(0); }
    if (!strncmp(j->p, "null", 4)) { j->p += 4; return mk_none(); }
    {
        char *end = NULL;
        /* scan number token */
        const char *st = j->p;
        int isfloat = 0;
        if (*j->p == '-') j->p++;
        while (isdigit((unsigned char)*j->p)) j->p++;
        if (*j->p == '.') { isfloat = 1; j->p++; while (isdigit((unsigned char)*j->p)) j->p++; }
        if (*j->p == 'e' || *j->p == 'E') {
            isfloat = 1; j->p++;
            if (*j->p == '+' || *j->p == '-') j->p++;
            while (isdigit((unsigned char)*j->p)) j->p++;
        }
        size_t tl = (size_t)(j->p - st);
        if (tl == 0) { j->failed = 1; return mk_none(); }
        char tok[64];
        if (tl >= sizeof(tok)) tl = sizeof(tok) - 1;
        memcpy(tok, st, tl); tok[tl] = 0;
        end = tok + tl;
        if (isfloat) return mk_float(strtod(tok, NULL));
        long long ll = strtoll(tok, &end, 10);
        return mk_int((int64_t)ll);
    }
}
/* struct descriptors generated by codegen */
typedef struct { const char *name; const char *spec; } FieldDesc;
typedef struct { const char *type; const FieldDesc *fields; long nfields; } StructDesc;
extern const StructDesc rift_structs[];
extern const long rift_struct_count;

static const StructDesc *find_struct(const char *type) {
    for (long k = 0; k < rift_struct_count; k++)
        if (!strcmp(rift_structs[k].type, type)) return &rift_structs[k];
    return NULL;
}
static Val *decode_convert(Val *v, const char *spec);
static Val *decode_convert(Val *v, const char *spec) {
    if (!v || !spec) return v;
    if (spec[0] == '[') {
        /* spec like [User] or [int] */
        char inner[128]; size_t n = strlen(spec);
        if (n < 3) return v;
        size_t m = n - 2; if (m >= sizeof(inner)) m = sizeof(inner) - 1;
        memcpy(inner, spec + 1, m); inner[m] = 0;
        if (v->tag == T_LIST) {
            Val *r = mk_list(NULL, 0);
            for (long k = 0; k < v->len; k++) list_push(r, decode_convert(v->elems[k], inner));
            return r;
        }
        return v;
    }
    if (!strcmp(spec, "enum")) {
        if (v->tag == T_STR) return mk_enum(v->s);
        return v;
    }
    const StructDesc *d = find_struct(spec);
    if (d && v->tag == T_STRUCT) {
        char **names = (char**)malloc(sizeof(char*) * (size_t)(d->nfields + 1));
        Val **vals = (Val**)malloc(sizeof(Val*) * (size_t)(d->nfields + 1));
        long n = 0;
        for (long k = 0; k < d->nfields; k++) {
            Val *fv = NULL;
            for (long m = 0; m < v->len; m++)
                if (!strcmp(v->fnames[m], d->fields[k].name)) { fv = v->elems[m]; break; }
            names[n] = (char*)d->fields[k].name;
            vals[n] = fv ? decode_convert(fv, d->fields[k].spec) : mk_none();
            n++;
        }
        return mk_struct(spec, names, vals, n);
    }
    return v;
}
static Val *json_decode(const char *raw, const char *type, const char *sym) {
    JParse j; j.p = raw; j.failed = 0;
    Val *v = json_parse_value(&j);
    jws(&j);
    if (j.failed || *j.p) return trap_fallible_ret("E160", "json.decode failed", sym);
    if (type && *type) return decode_convert(v, type);
    return v;
}
static void json_encode_into(Val *v, char **outp, size_t *lenp, size_t *capp) {
    char tmp[1024];
    const char *piece = NULL;
    char esc[1024];
    switch (v ? v->tag : T_NONE) {
        case T_INT: snprintf(tmp, sizeof(tmp), "%lld", (long long)v->i); piece = tmp; break;
        case T_FLOAT: fmt_float(v->f, tmp, sizeof(tmp)); piece = tmp; break;
        case T_BOOL: piece = v->i ? "true" : "false"; break;
        case T_NONE: piece = "null"; break;
        case T_ENUM: {
            json_escape_into(esc, sizeof(esc), v->s);
            snprintf(tmp, sizeof(tmp), "\"%s\"", esc); piece = tmp; break;
        }
        case T_STR: {
            json_escape_into(esc, sizeof(esc), v->s);
            snprintf(tmp, sizeof(tmp), "\"%s\"", esc); piece = tmp; break;
        }
        default: piece = NULL; break;
    }
    if (piece) {
        size_t pl = strlen(piece);
        if (*lenp + pl + 1 >= *capp) { *capp = (*lenp + pl + 64) * 2; *outp = (char*)realloc(*outp, *capp); }
        memcpy(*outp + *lenp, piece, pl); *lenp += pl; (*outp)[*lenp] = 0;
        return;
    }
    if (v->tag == T_LIST) {
        /* '[' */
        if (*lenp + 2 >= *capp) { *capp = (*capp) * 2 + 64; *outp = (char*)realloc(*outp, *capp); }
        (*outp)[(*lenp)++] = '['; (*outp)[*lenp] = 0;
        for (long k = 0; k < v->len; k++) {
            if (k) { (*outp)[(*lenp)++] = ','; (*outp)[*lenp] = 0; }
            json_encode_into(v->elems[k], outp, lenp, capp);
        }
        (*outp)[(*lenp)++] = ']'; (*outp)[*lenp] = 0;
        return;
    }
    if (v->tag == T_STRUCT) {
        if (*lenp + 2 >= *capp) { *capp = (*capp) * 2 + 64; *outp = (char*)realloc(*outp, *capp); }
        (*outp)[(*lenp)++] = '{'; (*outp)[*lenp] = 0;
        int first = 1;
        for (long k = 0; k < v->len; k++) {
            if (!first) { (*outp)[(*lenp)++] = ','; (*outp)[*lenp] = 0; }
            first = 0;
            char ne[256]; json_escape_into(ne, sizeof(ne), v->fnames[k]);
            char pb[300]; snprintf(pb, sizeof(pb), "\"%s\":", ne);
            size_t pl = strlen(pb);
            if (*lenp + pl + 1 >= *capp) { *capp = (*lenp + pl + 64) * 2; *outp = (char*)realloc(*outp, *capp); }
            memcpy(*outp + *lenp, pb, pl); *lenp += pl; (*outp)[*lenp] = 0;
            json_encode_into(v->elems[k], outp, lenp, capp);
        }
        (*outp)[(*lenp)++] = '}'; (*outp)[*lenp] = 0;
        return;
    }
    if (v && v->tag == T_DICT) {
        if (*lenp + 2 >= *capp) { *capp = (*capp) * 2 + 64; *outp = (char*)realloc(*outp, *capp); }
        (*outp)[(*lenp)++] = '{'; (*outp)[*lenp] = 0;
        int first = 1;
        for (long k = 0; k < v->len; k++) {
            Val *kk = v->dkeys[k];
            if (kk && kk->tag == T_STR && strcmp(kk->s, "__type__") == 0) continue;
            if (!first) { (*outp)[(*lenp)++] = ','; (*outp)[*lenp] = 0; }
            first = 0;
            char kb[512], ne[600];
            py_str_val(kk, kb, sizeof(kb));
            json_escape_into(ne, sizeof(ne), kb);
            char pb[700]; snprintf(pb, sizeof(pb), "\"%s\":", ne);
            size_t pl = strlen(pb);
            if (*lenp + pl + 1 >= *capp) { *capp = (*lenp + pl + 64) * 2; *outp = (char*)realloc(*outp, *capp); }
            memcpy(*outp + *lenp, pb, pl); *lenp += pl; (*outp)[*lenp] = 0;
            json_encode_into(v->elems[k], outp, lenp, capp);
        }
        (*outp)[(*lenp)++] = '}'; (*outp)[*lenp] = 0;
        return;
    }
    piece = "null";
    size_t pl = strlen(piece);
    if (*lenp + pl + 1 >= *capp) { *capp = (*lenp + pl + 64) * 2; *outp = (char*)realloc(*outp, *capp); }
    memcpy(*outp + *lenp, piece, pl); *lenp += pl; (*outp)[*lenp] = 0;
}
static char *json_encode(Val *v) {
    size_t cap = 256, len = 0;
    char *out = (char*)malloc(cap); out[0] = 0;
    json_encode_into(v, &out, &len, &cap);
    return out;
}

/* ---- capability builtins ---- */
static Val *call_print(Val *a) {
    char buf[4096];
    fmt_val(a, buf, sizeof(buf));
    printf("%s\n", buf);
    fflush(stdout);
    return mk_none();
}
/* capability mock table (mirrors interp MockHandler) */
static Val *mock_stack[3][16];
static int mock_depth2[3];
static char trap_buf[512];
static Val *mock_lookup(int idx, const char *key) {
    if (mock_depth2[idx] <= 0) return NULL;
    Val *m = mock_stack[idx][mock_depth2[idx] - 1];
    if (m && m->tag == T_DICT) return dict_get_str(m, key);
    if (!m || m->tag != T_STRUCT) return NULL;
    for (long k = 0; k < m->len; k++)
        if (!strcmp(m->fnames[k], key)) return m->elems[k];
    return NULL;
}
static void mock_push(int idx, Val *m) {
    if (mock_depth2[idx] < 16) mock_stack[idx][mock_depth2[idx]++] = m;
}
static void mock_pop(int idx) { if (mock_depth2[idx] > 0) mock_depth2[idx]--; }
static Val *mock_str_result(Val *v, const char *eff, const char *key, const char *sym) {
    if (!v) {
        snprintf(trap_buf, sizeof(trap_buf), "mock !%s miss: no entry for '%s'", eff, key);
        return trap_fallible_ret("E905", trap_buf, sym);
    }
    if (v->tag == T_STR) return v;
    char b[4096]; fmt_val(v, b, sizeof(b));
    return mk_str(b);
}
static Val *fs_read(const char *path, const char *sym) {
    if (mock_depth2[0] > 0) {
        Val *hit = mock_lookup(0, path);
        /* writes go to the mock map too (struct field set) */
        if (!hit) {
            snprintf(trap_buf, sizeof(trap_buf), "mock !FS miss: no entry for '%s'", path);
            return trap_fallible_ret("E905", trap_buf, sym);
        }
        return mock_str_result(hit, "FS", path, sym);
    }
    FILE *f = fopen(path, "rb");
    if (!f) {
        char m[512]; snprintf(m, sizeof(m), "!FS read: file not found: %s", path);
        return trap_fallible_ret("E904", m, sym);
    }
    size_t cap = 4096, len = 0;
    char *buf = (char*)malloc(cap);
    size_t r;
    while ((r = fread(buf + len, 1, cap - len - 1, f)) > 0) {
        len += r;
        if (cap - len < 1024) { cap *= 2; buf = (char*)realloc(buf, cap); }
    }
    fclose(f);
    buf[len] = 0;
    return mk_strn(buf, len);
}
static void init_limits(void) {
    const char *e;
    e = getenv("RIFT_FUEL");
    if (e && *e) fuel_remaining = strtoll(e, NULL, 10);
    e = getenv("RIFT_MEM");
    if (e && *e) mem_limit = strtoll(e, NULL, 10);
    e = getenv("RIFT_SEED");
    srand(e && *e ? (unsigned int)strtoul(e, NULL, 10) : 0u);
}
"""


RUNTIME_THREAD_C = r"""
__RUNTIME_BASE__
#include <pthread.h>
/* Branch arg headers: first member of every ParArg struct. A worker
   that traps records code/msg/sym here and pthread_exits; the parent
   re-traps at join in branch order. take/consumed/mem_used mirror the
   normal fuel+memory merge so the trap path merges identically. */
typedef struct { const char *code, *msg, *sym; long long take, consumed, mem_used; } ParTrapHdr;
static void rift_on_worker_trap(void) {
    ParTrapHdr *h = (ParTrapHdr*)tp_hdr;
    if (h) {
        h->code = tp_code; h->msg = tp_msg; h->sym = tp_sym;
        h->consumed = (h->take < 0) ? 0 : (h->take - fuel_remaining);
        h->mem_used = mem_used;
    }
    pthread_exit(NULL);
}
__attribute__((constructor)) static void rift_trap_hook(void) {
    tp_on_worker_trap = rift_on_worker_trap;
}
static Val *mutex_new_val(Val *init, long long level, const char *sym) {
    char *names[3] = { "value", "locked", "level" };
    Val *vals[3] = { init, mk_bool(0), mk_int(level) };
    Val *v = mk_struct("Mutex", names, vals, 3);
    pthread_mutex_t *mm = (pthread_mutex_t*)malloc(sizeof(pthread_mutex_t));
    if (!mm || pthread_mutex_init(mm, NULL) != 0)
        trap_now("E300", "pthread_mutex_init failed", sym);
    v->user = mm;
    return v;
}
/* Per-thread held-lock stack: same-thread re-lock traps E166 instead
   of deadlocking, and unlock validates ownership by this thread.
   (The shared "locked" field is kept for program-visible state but
   must never gate contention decisions — reading it pre-lock races
   with the holder and spuriously traps E166 under normal contention.) */
static _Thread_local Val *rift_held[64];
static _Thread_local int rift_held_n = 0;
static Val *mutex_lock_val(Val *m, const char *sym) {
    if (!m || m->tag != T_STRUCT || !m->user)
        trap_now("E166", "lock of non-mutex value", sym);
    for (int i = 0; i < rift_held_n; i++)
        if (rift_held[i] == m)
            trap_now("E166", "mutex already locked (deadlock)", sym);
    if (rift_held_n >= 64)
        trap_now("E166", "lock depth exceeded", sym);
    pthread_mutex_lock((pthread_mutex_t*)m->user);
    rift_held[rift_held_n++] = m;
    field_set(m, "locked", mk_bool(1), sym);
    return mk_none();
}
static Val *mutex_unlock_val(Val *m, const char *sym) {
    if (!m || m->tag != T_STRUCT || !m->user)
        trap_now("E166", "unlock of non-mutex value", sym);
    int idx = -1;
    for (int i = 0; i < rift_held_n; i++)
        if (rift_held[i] == m) { idx = i; break; }
    if (idx < 0)
        trap_now("E166", "unlock of mutex not held by this thread", sym);
    rift_held[idx] = rift_held[--rift_held_n];
    field_set(m, "locked", mk_bool(0), sym);
    pthread_mutex_unlock((pthread_mutex_t*)m->user);
    return mk_none();
}
"""

_THREAD_GLOBALS = """static _Thread_local long long fuel_remaining = -1;
static _Thread_local long long mem_used = 0;
static _Thread_local long long mem_limit = -1;
static _Thread_local int call_depth = 0;
static _Thread_local const char *trap_code = "", *trap_msg = "", *trap_sym = "";
static _Thread_local int trap_fallible = 0;
static _Thread_local RiftChunk *rift_chunk = NULL;
static _Thread_local int tp_is_worker = 0;
static _Thread_local const char *tp_code = "", *tp_msg = "", *tp_sym = "";
static _Thread_local void *tp_hdr = NULL;
static void (*tp_on_worker_trap)(void) = NULL;"""
_PLAIN_GLOBALS = """static long long fuel_remaining = -1;
static long long mem_used = 0;
static long long mem_limit = -1;
static int call_depth = 0;
static const char *trap_code = "", *trap_msg = "", *trap_sym = "";
static int trap_fallible = 0;
static RiftChunk *rift_chunk = NULL;
static int tp_is_worker = 0;
static const char *tp_code = "", *tp_msg = "", *tp_sym = "";
static void *tp_hdr = NULL;
static void (*tp_on_worker_trap)(void) = NULL;"""


def _c_str(s: str) -> str:
    return json.dumps(s, ensure_ascii=False)


def _ty_spec(ty):
    if ty is None:
        return ""
    k = ty[0]
    if k == "int":
        return "int"
    if k == "float":
        return "float"
    if k == "bool":
        return "bool"
    if k == "str":
        return "str"
    if k == "bytes":
        return "str"
    if k == "list":
        return "[" + _ty_spec(ty[1]) + "]"
    if k == "vec":
        return "[" + _ty_spec(ty[1]) + "]"
    if k == "opt":
        return _ty_spec(ty[1])
    if k == "enum":
        return "enum"
    if k == "struct":
        return ty[1]
    if k == "refined":
        return _ty_spec(ty[1])
    return ""


class CGen:
    def __init__(self, prog, fns, threaded=False, release=False,
                 proven=None, total_fns=None):
        self.prog = prog
        self.fns = fns
        self.threaded = threaded
        # release profile: no fuel/depth metering (opt-in via
        # `rift build --release`). `proven` fns (Tier-2 obligations
        # proved unsat by the caller) additionally skip overflow /
        # div-zero checks in the scalar fast-path; `total_fns`
        # (@total termination proved) skip metering even outside
        # release because termination is already established.
        self.release = bool(release)
        self.proven = set(proven or ())
        self.total_fns = set(total_fns or ())
        self.errors = []
        self.structs_c = self._struct_tables()

    def _struct_tables(self):
        lines = []
        descs = []
        for name in sorted(getattr(self.prog, "struct_fields", {})):
            fields = self.prog.struct_fields[name]
            fname = f"desc_{sanitize(name)}"
            lines.append(f"static const FieldDesc {fname}[] = {{")
            for fname2, fty in fields:
                lines.append(f"    {{{_c_str(fname2)}, {_c_str(_ty_spec(fty))}}},")
            lines.append("};")
            descs.append((name, fname, len(fields)))
        lines.append("const StructDesc rift_structs[] = {")
        for name, fname, n in descs:
            lines.append(f"    {{{_c_str(name)}, {fname}, {n}}},")
        lines.append("};")
        lines.append(f"const long rift_struct_count = {len(descs)};")
        return "\n".join(lines)

    def generate(self, entry_qname):
        if entry_qname not in self.fns:
            raise CodegenError(f"E300: entry function '{entry_qname}' not in RIR")
        if self.threaded:
            runtime = RUNTIME_THREAD_C.replace("__RUNTIME_BASE__", RUNTIME_C)
        else:
            runtime = RUNTIME_C.replace(_THREAD_GLOBALS, _PLAIN_GLOBALS)
        out = [runtime, self.structs_c]
        self.scalar = self._compute_scalar()
        self._lambda_caps = {}
        for _fn in self.fns.values():
            for _blk in _fn["blocks"].values():
                for _inst in _blk["insts"]:
                    if _inst.get("op") == "closure":
                        self._lambda_caps[_inst["fn"]] = list((_inst.get("captures") or {}).keys())
        self._lambda_ids = {q: i for i, q in enumerate(sorted(self._lambda_caps))}
        # forward declarations
        for qname, fn in sorted(self.fns.items()):
            params = ", ".join("Val *a%d" % i for i in range(len(fn.get("params", []))))
            if qname in self._lambda_caps and qname not in self.prog.fns:
                params = "Val *__cl" + (", " + params if params else "")
            out.append(f"static Val *{_sy(qname)}_impl({params});")
            out.append(f"static Val *{_sy(qname)}({params});")
            if qname in self.scalar:
                meta = self.scalar[qname]
                cps = ", ".join(_SCALAR_CTYPE[k] for k in meta["params"]) or "void"
                out.append(f"static {_SCALAR_CTYPE[meta['ret']]} {_sy(qname)}_s({cps});")
        if self._lambda_ids:
            out.append("static Val *closure_call(Val *, Val **, long, const char *);")
        _pollers = sorted(q for q in self.fns if q.endswith("__poll"))
        if _pollers:
            out.append("\n".join(self._task_helpers(_pollers)))
        for qname, fn in sorted(self.fns.items()):
            out.append(self._wrapper(qname, fn))
            if qname in self.scalar:
                out.append(self._scalar_impl(qname, fn, self.scalar[qname]))
            out.append(self._impl(qname, fn))
        if self._lambda_ids:
            out.append(self._closure_dispatch())
        out.append("int main(void) {")
        out.append("    init_limits();")
        nargs = len(self.fns[entry_qname].get("params", []))
        args = ", ".join("mk_none()" for _ in range(nargs))
        out.append(f"    Val *r = {_sy(entry_qname)}({args});")
        out.append("    if (r && r->tag == T_ERR) die_trap();")
        out.append("    fflush(stdout);")
        out.append("    return 0;")
        out.append("}")
        src = "\n".join(out)
        if self.errors:
            raise CodegenError("E300: native backend does not support: "
                               + "; ".join(sorted(set(self.errors))))
        return src

    def _task_helpers(self, pollers):
        lines = [
            "static Val *task_field_or_none(Val *o, const char *f) {",
            "    if (o && o->tag == T_STRUCT)",
            "        for (long k = 0; k < o->len; k++)",
            "            if (!strcmp(o->fnames[k], f)) return o->elems[k];",
            "    return mk_none();",
            "}",
            "static Val *task_slot_get(Val *t, const char *f) {",
            "    return task_field_or_none(task_field_or_none(t, \"slots\"), f);",
            "}",
            "static void task_slot_set(Val *t, const char *f, Val *v, const char *sym) {",
            "    Val *s = task_field_or_none(t, \"slots\");",
            "    if (s && s->tag == T_STRUCT) field_set(s, f, v, sym);",
            "}",
            "static Val *task_poll_dispatch(Val *t, const char *sym) {",
            "    Val *p = task_field_or_none(t, \"poller\");",
            "    const char *n = (p && p->tag == T_STR) ? p->s : \"\";",
        ]
        for q in pollers:
            lines.append(f"    if (!strcmp(n, {_c_str(q)})) return {_sy(q)}(t);")
        lines += [
            "    trap_now(\"E300\", \"unknown task poller\", sym);",
            "    return mk_none();",
            "}",
            "static int task_poll_once(Val *t, const char *sym) {",
            "    Val *d = task_field_or_none(t, \"done\");",
            "    if (d && d->i) return 1;",
            "    Val *r = task_field_or_none(t, \"running\");",
            "    if (r && r->i) return 0;",
            "    Val *s = task_field_or_none(t, \"slots\");",
            "    Val *snv = task_field_or_none(t, \"state_slot\");",
            "    const char *sn = (snv && snv->tag == T_STR) ? snv->s : \"__tstate\";",
            "    if (s && s->tag == T_STRUCT) field_set(s, sn, task_field_or_none(t, \"state\"), sym);",
            "    field_set(t, \"running\", mk_int(1), sym);",
            "    (void)task_poll_dispatch(t, sym);",
            "    field_set(t, \"running\", mk_int(0), sym);",
            "    if (s && s->tag == T_STRUCT) field_set(t, \"state\", task_field_or_none(s, sn), sym);",
            "    d = task_field_or_none(t, \"done\");",
            "    return (d && d->i) ? 1 : 0;",
            "}",
            "static Val *task_await(Val *t, const char *sym) {",
            "    for (;;) {",
            "        if (task_poll_once(t, sym)) break;",
            "        Val *w = t;",
            "        for (long _k = 0; _k < 4096; _k++) {",
            "            Val *wd = task_field_or_none(w, \"done\");",
            "            Val *nxt = (wd && wd->i) ? NULL : task_field_or_none(w, \"waiting\");",
            "            Val *nd = nxt ? task_field_or_none(nxt, \"done\") : NULL;",
            "            if (!nxt || nxt->tag != T_STRUCT || nxt == w || (nd && nd->i)) break;",
            "            w = nxt;",
            "        }",
            "        if (w && w->tag == T_STRUCT && w != t) (void)task_poll_once(w, sym);",
            "    }",
            "    return task_field_or_none(t, \"result\");",
            "}",
        ]
        return lines

    def _meter_off(self, qname):
        return self.release or qname in self.total_fns

    def _closure_dispatch(self):
        lines = [
            "static Val *closure_call(Val *__cl, Val **__args, long __n, const char *__sym) {",
            "    if (!__cl || __cl->tag != T_CLOSURE) { char fb[61]; fmt_val(__cl, fb, sizeof(fb)); char m[160]; snprintf(m, sizeof(m), \"value is not callable: %s\", fb); trap_now(\"E162\", m, __sym); }",
            "    switch (__cl->i) {",
        ]
        for qname, lid in sorted(self._lambda_ids.items(), key=lambda kv: kv[1]):
            fn = self.fns[qname]
            cargs = ", ".join((["__cl"] if qname not in self.prog.fns else [])
                              + [f"__args[{i}]" for i in range(len(fn.get("params", [])))])
            lines.append(f"        case {lid}: return {_sy(qname)}({cargs});")
        lines.append("        default: { char m[160]; snprintf(m, sizeof(m), \"missing closure fn %s\", __cl->s ? __cl->s : \"\"); trap_now(\"E162\", m, __sym); }")
        lines.append("    }")
        lines.append("    return mk_none();")
        lines.append("}")
        return "\n".join(lines)

    def _wrapper(self, qname, fn):
        _np = len(fn.get("params", []))
        if qname in getattr(self, "_lambda_caps", {}) and qname not in self.prog.fns:
            params = ", ".join(["Val *__cl"] + ["Val *a%d" % i for i in range(_np)])
            arglist = ", ".join(["__cl"] + ["a%d" % i for i in range(_np)])
        else:
            params = ", ".join("Val *a%d" % i for i in range(_np))
            arglist = ", ".join("a%d" % i for i in range(_np))
        if self.release:
            return "\n".join([
                f"static Val *{_sy(qname)}({params}) {{",
                f"    return {_sy(qname)}_impl({arglist});",
                "}",
            ])
        return "\n".join([
            f"static Val *{_sy(qname)}({params}) {{",
            f"    if (++call_depth > 1000) trap_now(\"E163\", \"call depth exceeded (possible unbounded recursion)\", {_c_str(qname)});",
            f"    Val *r = {_sy(qname)}_impl({arglist});",
            "    call_depth--;",
            "    return r;",
            "}",
        ])

    def _ffi_impl(self, qname, fn):
        """Marshalling wrapper for an extern fn: RIFT Val* calling
        convention (the _impl signature) -> C11 types -> C symbol."""
        sig = self.prog.fns.get(qname)
        csym = fn["extern"]
        sym = _c_str(qname)
        params = ", ".join("Val *a%d" % i for i in range(len(fn.get("params", []))))
        lines = [f"static Val *{_sy(qname)}_impl({params}) {{"]
        ctypes = []
        for i, (_pn, pty, _own, _sec) in enumerate(sig.params):
            ct = _ffi_ctype(pty)
            ctypes.append(ct)
            lines.extend(_ffi_unmarshal(i, pty, sym))
        ret_ty = sig.ret
        cret = _ffi_ctype(ret_ty)
        lines.append(f"    extern {cret} {csym}({', '.join(ctypes) if ctypes else 'void'});")
        call_args = ", ".join(f"c{i}" for i in range(len(sig.params)))
        if cret == "void":
            lines.append(f"    {csym}({call_args});")
            lines.append("    return mk_none();")
        else:
            lines.append(f"    {cret} __r = {csym}({call_args});")
            lines.append(f"    {_ffi_marshal_return(ret_ty, sym)}")
        lines.append("}")
        return "\n".join(lines)

# ------------------------------------------------------------ scalar fast-path
    def _compute_scalar(self):
        eligible = set()
        for qname, sig in self.prog.fns.items():
            if qname not in self.fns or self.fns[qname].get("extern"):
                continue
            if _scalar_sig_type(sig.ret) is None:
                continue
            if any(_scalar_sig_type(p[1]) is None for p in sig.params):
                continue
            eligible.add(qname)
        metas = {}
        changed = True
        while changed:
            changed = False
            for qname in list(eligible):
                meta = self._scalar_check(qname, eligible)
                if meta is None:
                    eligible.discard(qname)
                    metas.pop(qname, None)
                    changed = True
                else:
                    metas[qname] = meta
        return metas

    def _scalar_check(self, qname, eligible):
        sig = self.prog.fns.get(qname)
        fn = self.fns.get(qname)
        if sig is None or fn is None or fn.get("extern"):
            return None
        decl = sig.decl
        if decl is not None and (decl.reqs or decl.enss
                                 or getattr(decl, "is_async", False)):
            return None
        pk = [_scalar_sig_type(p[1]) for p in sig.params]
        rk = _scalar_sig_type(sig.ret)
        if rk is None or any(k is None for k in pk):
            return None
        param_slots = fn.get("param_slots", [])
        if len(param_slots) != len(pk):
            return None
        slottypes = dict(zip(param_slots, pk))
        regtypes = {}

        def set_reg(r, t):
            if not isinstance(r, int):
                return False
            old = regtypes.get(r)
            if old is None:
                regtypes[r] = t
                return True
            return False

        reach = _reachable_blocks(fn)
        insts = [inst for b in reach for inst in fn["blocks"][str(b)]["insts"]]
        for _ in range(len(insts) + len(fn["blocks"]) + 4):
            changed = False
            for inst in insts:
                op = inst.get("op")
                if op == "const":
                    v = inst.get("val")
                    if isinstance(v, bool):
                        t = "bool"
                    elif isinstance(v, (int, float)):
                        t = ("const", v)
                    else:
                        return None
                    r = inst.get("dst")
                    if r in regtypes and regtypes[r] != t:
                        return None
                    if set_reg(r, t):
                        changed = True
                elif op == "load":
                    st = slottypes.get(inst.get("slot"))
                    if st is None:
                        continue
                    r = inst.get("dst")
                    if r in regtypes and regtypes[r] != st:
                        return None
                    if set_reg(r, st):
                        changed = True
                elif op == "store":
                    st = regtypes.get(inst.get("src"))
                    if st is None:
                        continue
                    slot = inst.get("slot")
                    cur = slottypes.get(slot)
                    if isinstance(st, tuple):
                        ck = _sc_const_kind(st[1])
                        if ck is None:
                            return None
                        if cur is None:
                            slottypes[slot] = ck
                            changed = True
                        elif _sc_unify_kind(cur, st[1]) is None:
                            return None
                    else:
                        if cur is None:
                            slottypes[slot] = st
                            changed = True
                        elif cur != st:
                            return None
                elif op == "binop":
                    ta = regtypes.get(inst.get("a"))
                    tb = regtypes.get(inst.get("b"))
                    if ta is None or tb is None:
                        continue
                    bop = inst.get("bin")
                    if bop in _CMP_OPS:
                        if _sc_unify(ta, tb) is None:
                            return None
                        t = "bool"
                    elif bop in ("and", "or"):
                        ka = ta if not isinstance(ta, tuple) else "bool"
                        kb = tb if not isinstance(tb, tuple) else "bool"
                        if ka != "bool" or kb != "bool":
                            return None
                        t = "bool"
                    elif bop in ("+", "-", "*", "/", "%"):
                        t = _sc_unify(ta, tb)
                        if t not in ("i64", "u64", "f64"):
                            return None
                    else:
                        return None
                    r = inst.get("dst")
                    if r in regtypes and regtypes[r] != t:
                        return None
                    if set_reg(r, t):
                        changed = True
                elif op == "unop":
                    ta = regtypes.get(inst.get("a"))
                    if ta is None:
                        continue
                    k = ta if not isinstance(ta, tuple) \
                        else _sc_const_kind(ta[1])
                    if inst.get("un") == "!":
                        if k != "bool":
                            return None
                        t = "bool"
                    elif inst.get("un") == "-":
                        if k not in ("i64", "f64"):
                            return None
                        t = k
                    else:
                        return None
                    r = inst.get("dst")
                    if r in regtypes and regtypes[r] != t:
                        return None
                    if set_reg(r, t):
                        changed = True
                elif op == "call":
                    callee = inst.get("callee") or ""
                    if callee not in eligible or inst.get("propagate") or inst.get("presult"):
                        return None
                    csig = self.prog.fns.get(callee)
                    if csig is None:
                        return None
                    cpk = [_scalar_sig_type(p[1]) for p in csig.params]
                    crk = _scalar_sig_type(csig.ret)
                    args = inst.get("args", [])
                    if crk is None or len(args) != len(cpk):
                        return None
                    ready = True
                    for a, want in zip(args, cpk):
                        ta = regtypes.get(a)
                        if ta is None:
                            ready = False
                            break
                        if isinstance(ta, tuple):
                            if _sc_unify_kind(want, ta[1]) is None:
                                return None
                        elif ta != want:
                            return None
                    if not ready:
                        continue
                    r = inst.get("dst")
                    if r in regtypes and regtypes[r] != crk:
                        return None
                    if set_reg(r, crk):
                        changed = True
                elif op in ("fueltick", "drop", "dup"):
                    pass
                else:
                    return None
            if not changed:
                break
        # final validation: every referenced slot typed, every inst
        # operand typed, every term's value typed compatibly
        referenced_slots = set(param_slots)
        for blk in fn["blocks"].values():
            for inst in blk["insts"]:
                if inst.get("slot"):
                    referenced_slots.add(inst["slot"])
        for slot in referenced_slots:
            if slot not in slottypes:
                return None

        def t_of(reg):
            return regtypes.get(reg)

        def kind_matches(reg, want):
            t = t_of(reg)
            if t is None:
                return False
            if isinstance(t, tuple):
                return _sc_unify_kind(want, t[1]) is not None
            return t == want

        for b in reach:
            blk = fn["blocks"][str(b)]
            for inst in blk["insts"]:
                op = inst.get("op")
                if op == "binop":
                    if t_of(inst.get("a")) is None or t_of(inst.get("b")) is None:
                        return None
                elif op == "call":
                    for a in inst.get("args", []):
                        if t_of(a) is None:
                            return None
                    if t_of(inst.get("dst")) is None:
                        return None
                elif op == "load":
                    if t_of(inst.get("dst")) is None:
                        return None
                elif op == "store":
                    if t_of(inst.get("src")) is None:
                        return None
            term = blk.get("term") or {}
            if term.get("kind") == "ret":
                if not kind_matches(term.get("val"), rk):
                    return None
            elif term.get("kind") == "branch":
                if not kind_matches(term.get("cond"), "bool"):
                    return None
        return {"params": pk, "ret": rk, "regtypes": regtypes,
                "slottypes": slottypes}

    def _scalar_impl(self, qname, fn, meta):
        sym = _c_str(qname)
        regtypes = meta["regtypes"]
        slottypes = meta["slottypes"]
        pk, rk = meta["params"], meta["ret"]
        cparams = ", ".join(f"{_SCALAR_CTYPE[k]} a{i}"
                            for i, k in enumerate(pk)) or "void"
        lines = [f"static {_SCALAR_CTYPE[rk]} {_sy(qname)}_s({cparams}) {{"]
        meter_off = self._meter_off(qname)
        if not meter_off:
            lines.append(f"    if (++call_depth > 1000) trap_now(\"E163\", \"call depth exceeded (possible unbounded recursion)\", {sym});")
        for slot in sorted(slottypes):
            lines.append(f"    {_SCALAR_CTYPE[slottypes[slot]]} slot_{sanitize(slot)} = {_sc_zero(slottypes[slot])};")
        for i, slot in enumerate(fn.get("param_slots", [])):
            lines.append(f"    slot_{sanitize(slot)} = a{i};")
        for r in sorted(regtypes):
            t = regtypes[r]
            kind = _sc_const_kind(t[1]) if isinstance(t, tuple) else t
            lines.append(f"    {_SCALAR_CTYPE[kind]} v{r} = {_sc_zero(kind)};")
        reach = sorted(_reachable_blocks(fn))
        entry_bid = reach[0] if reach else 0
        dec = "" if meter_off else "call_depth--; "
        for bid in reach:
            blk = fn["blocks"][str(bid)]
            lines.append(f"  L{bid}:;")
            insts = blk["insts"]
            term = blk.get("term") or {"kind": "ret", "val": None}
            # tail-call optimization (release / @total-proved only):
            # `ret f(args)` at the end of a block becomes temp-eval +
            # param reassign + goto entry, so deep tail recursion is
            # a loop: no stack growth, no E163 bookkeeping.
            tail_idx = None
            tail_inst = None
            if self.release or qname in self.total_fns:
                if term.get("kind") == "ret" and term.get("val") is not None:
                    for idx in range(len(insts) - 1, -1, -1):
                        inst = insts[idx]
                        if inst.get("op") in ("drop", "dup", "fueltick"):
                            continue
                        if (inst.get("op") == "call"
                                and inst.get("callee") == qname
                                and inst.get("dst") == term.get("val")):
                            tail_idx, tail_inst = idx, inst
                        break
            for idx, inst in enumerate(insts):
                if idx == tail_idx:
                    for ai, a in enumerate(tail_inst.get("args", [])):
                        lines.append(f"    {_SCALAR_CTYPE[pk[ai]]} __ta{ai} = ({_SCALAR_CTYPE[pk[ai]]})v{a};")
                    for ai, slot in enumerate(fn.get("param_slots", [])):
                        lines.append(f"    slot_{sanitize(slot)} = __ta{ai};")
                    lines.append(f"    goto L{entry_bid};")
                    break
                lines.extend(self._scalar_inst(qname, inst, meta))
            if tail_idx is not None:
                continue
            if term.get("kind") == "ret":
                v = term.get("val")
                ret = f"({_SCALAR_CTYPE[rk]})v{v}" if v is not None else _sc_zero(rk)
                lines.append(f"    {dec}return {ret};")
            elif term.get("kind") == "jump":
                lines.append(f"    goto L{term['to']};")
            elif term.get("kind") == "branch":
                lines.append(f"    if (v{term['cond']}) goto L{term['then']}; else goto L{term['else']};")
        lines.append(f"    {dec}return {_sc_zero(rk)};")
        lines.append("}")
        return "\n".join(lines)

    def _scalar_inst(self, qname, inst, meta):
        sym = _c_str(qname)
        regtypes = meta["regtypes"]
        slottypes = meta["slottypes"]
        op = inst.get("op")
        dst = inst.get("dst")
        L = []
        if op == "fueltick":
            if not self._meter_off(qname):
                L.append(f"    charge_fuel({inst.get('cost', 1)}, {sym});")
        elif op == "const":
            L.append(f"    v{dst} = {_sc_literal(inst.get('val'))};")
        elif op == "load":
            L.append(f"    v{dst} = slot_{sanitize(inst['slot'])};")
        elif op == "store":
            sk = slottypes[inst["slot"]]
            L.append(f"    slot_{sanitize(inst['slot'])} = ({_SCALAR_CTYPE[sk]})v{inst['src']};")
        elif op == "binop":
            bop = inst["bin"]
            a, b = inst["a"], inst["b"]
            if bop in ("and", "or"):
                cop = "&&" if bop == "and" else "||"
                L.append(f"    v{dst} = (v{a} {cop} v{b});")
                return L
            common = _sc_unify(regtypes[a], regtypes[b])
            ct = _SCALAR_CTYPE[common]
            va, vb = f"({ct})v{a}", f"({ct})v{b}"
            if bop in _CMP_OPS or common == "f64":
                L.append(f"    v{dst} = ({va} {bop} {vb});")
            elif bop in ("+", "-", "*"):
                if qname in self.proven:
                    # Tier-2 proved this fn trap-free: plain op, same
                    # code a C compiler emits for unchecked code.
                    L.append(f"    v{dst} = ({va} {bop} {vb});")
                else:
                    fnname = {"+": "add", "-": "sub", "*": "mul"}[bop]
                    L.append(f"    {{ {ct} __r; if (__builtin_{fnname}_overflow({va}, {vb}, &__r)) trap_now(\"E152\", \"integer overflow\", {sym}); v{dst} = __r; }}")
            elif bop in ("/", "%"):
                if qname not in self.proven:
                    L.append(f"    if ({vb} == 0) trap_now(\"E152\", \"division by zero\", {sym});")
                    if common == "i64":
                        L.append(f"    if ({va} == INT64_MIN && {vb} == -1) trap_now(\"E152\", \"integer overflow\", {sym});")
                L.append(f"    v{dst} = ({va} {bop} {vb});")
        elif op == "unop":
            a = inst["a"]
            ta = regtypes[a]
            k = ta if not isinstance(ta, tuple) else _sc_const_kind(ta[1])
            if inst.get("un") == "!":
                L.append(f"    v{dst} = !v{a};")
            elif k == "i64":
                if qname not in self.proven:
                    L.append(f"    if (v{a} == INT64_MIN) trap_now(\"E152\", \"integer overflow\", {sym});")
                L.append(f"    v{dst} = -v{a};")
            else:
                L.append(f"    v{dst} = -v{a};")
        elif op == "call":
            callee = inst["callee"]
            csig = self.prog.fns[callee]
            cpk = [_scalar_sig_type(p[1]) for p in csig.params]
            args = ", ".join(f"({_SCALAR_CTYPE[k]})v{a}"
                             for a, k in zip(inst.get("args", []), cpk))
            L.append(f"    v{dst} = {_sy(callee)}_s({args});")
        elif op in ("drop", "dup"):
            pass
        return L

    def _scalar_adapter(self, qname, fn, meta):
        pk, rk = meta["params"], meta["ret"]
        params = ", ".join("Val *a%d" % i for i in range(len(pk)))
        args = ", ".join(_sc_unbox(f"a{i}", k) for i, k in enumerate(pk))
        return "\n".join([
            f"static Val *{_sy(qname)}_impl({params}) {{",
            f"    {_SCALAR_CTYPE[rk]} __r = {_sy(qname)}_s({args});",
            f"    return {_sc_box('__r', rk)};",
            "}",
        ])

    def _impl(self, qname, fn):
        if fn.get("extern"):
            return self._ffi_impl(qname, fn)
        if qname in getattr(self, "scalar", {}):
            return self._scalar_adapter(qname, fn, self.scalar[qname])
        sizes = {int(k): v for k, v in fn.get("val_sizes", {}).items()}
        # collect registers + slots (declare all)
        regs = set()
        slots = set(fn.get("slots", []))
        _caps = getattr(self, "_lambda_caps", {}).get(qname)
        if _caps is not None:
            _ps = set(fn.get("param_slots", []))
            slots.update(c for c in _caps if c not in _ps)
        for blk in fn["blocks"].values():
            for inst in blk["insts"]:
                for key in ("dst",):
                    if key in inst and isinstance(inst[key], int):
                        regs.add(inst[key])
            term = blk.get("term") or {}
            if term.get("val") is not None:
                regs.add(term["val"])
            if term.get("cond") is not None:
                regs.add(term["cond"])
        lines = []
        if _caps is not None and qname not in self.prog.fns:
            _plist = ["Val *__cl"] + ["Val *a%d" % i for i in range(len(fn.get("params", [])))]
            params = ", ".join(_plist)
        else:
            params = ", ".join("Val *a%d" % i for i in range(len(fn.get("params", []))))
        lines.append(f"static Val *{_sy(qname)}_impl({params}) {{")
        for slot in sorted(slots):
            lines.append(f"    Val *slot_{sanitize(slot)} = NULL;")
        for r in sorted(regs):
            lines.append(f"    Val *v{r} = NULL;")
        for i, slot in enumerate(fn.get("param_slots", [])):
            lines.append(f"    slot_{sanitize(slot)} = a{i};")
        if _caps:
            _ps = set(fn.get("param_slots", []))
            for _c in _caps:
                if _c not in _ps:
                    lines.append(f"    slot_{sanitize(_c)} = closure_get_str(__cl, {_c_str(_c)});")
        self._consts = {}
        for blk in fn["blocks"].values():
            for inst in blk["insts"]:
                if inst.get("op") == "const" and isinstance(inst.get("dst"), int):
                    self._consts[inst["dst"]] = inst.get("val")
        skip = {}
        spawn_info = {}
        pre = []
        if self.threaded:
            pre, skip, spawn_info = self._extract_pars(qname, fn, sizes)
        for bid in sorted(fn["blocks"], key=lambda x: int(x)):
            if int(bid) in skip:
                continue
            blk = fn["blocks"][bid]
            lines.append(f"  L{bid}:;")
            for inst in blk["insts"]:
                if id(inst) in spawn_info:
                    lines.extend(self._par_spawn_code(qname, spawn_info[id(inst)]))
                else:
                    lines.extend(self._inst(qname, inst, sizes))
            term = blk.get("term") or {"kind": "ret", "val": None}
            if term.get("kind") == "ret":
                v = term.get("val")
                lines.append(f"    return v{v};" if v is not None else "    return mk_none();")
            elif term.get("kind") == "jump":
                lines.append(f"    goto L{skip.get(term['to'], term['to'])};")
            elif term.get("kind") == "branch":
                lines.append(f"    if (truthy(v{term['cond']})) goto L{skip.get(term['then'], term['then'])}; else goto L{skip.get(term['else'], term['else'])};")
        lines.append("    return mk_none();")
        lines.append("}")
        return "\n".join(pre + lines)

    # ------------------------------------------------------------ threaded par
    def _extract_pars(self, qname, fn, sizes):
        """Threaded-par extraction: each par branch block-range becomes
        its own C function run on a pthread. Validation per site: no
        `ret` terms inside branches, no control flow escaping the
        branch ranges, disjoint ranges. Failing sites stay sequential
        (flow-through in the parent function, results identical)."""
        from .rir import _defs_uses
        blocks = fn["blocks"]
        pre, skip, spawn_info = [], {}, {}
        par_counter = 0

        def targets(term):
            k = (term or {}).get("kind")
            if k == "jump":
                return [term["to"]]
            if k == "branch":
                return [term["then"], term["else"]]
            return []

        for bid in sorted(blocks, key=lambda x: int(x)):
            for inst in blocks[bid]["insts"]:
                if inst.get("op") != "parbegin":
                    continue
                tasks = inst.get("tasks") or []
                join_bb = inst.get("join")
                if not tasks or join_bb is None:
                    continue
                entries = [t["entry"] for t in tasks]
                branch_sets, ok = [], True
                for e in entries:
                    stop_i = (set(entries) - {e}) | {join_bb}
                    inset, stack = set(), [e]
                    while stack:
                        b = stack.pop()
                        if b in inset or b in stop_i:
                            continue
                        if str(b) not in blocks:
                            ok = False
                            continue
                        inset.add(b)
                        term = blocks[str(b)].get("term") or {}
                        if term.get("kind") == "ret":
                            ok = False
                        stack.extend(targets(term))
                    for b in inset:
                        for t in targets(blocks[str(b)].get("term")):
                            if t not in inset and t not in stop_i:
                                ok = False
                    branch_sets.append(inset)
                seen = set()
                for sset in branch_sets:
                    if seen & sset:
                        ok = False
                    seen |= sset
                if not ok or seen & set(skip.keys()):
                    continue
                branches = []
                for bi, inset in enumerate(branch_sets):
                    stop_i = (set(entries) - {entries[bi]}) | {join_bb}
                    meta = self._par_branch_fn(qname, blocks, sizes,
                                               par_counter, bi, inset,
                                               stop_i, _defs_uses)
                    branches.append(meta)
                    pre.append(meta["src"])
                    for b in inset:
                        skip[b] = join_bb
                spawn_info[id(inst)] = {"branches": branches}
                par_counter += 1
        return pre, skip, spawn_info

    def _par_branch_fn(self, qname, blocks, sizes, par_idx, bi, inset,
                       stop, defs_uses):
        base = _sy(qname)
        argtype = f"ParArg_{base}_{par_idx}_{bi}"
        fnname = f"{base}__par{par_idx}_{bi}"
        slot_names, regs_ref, regs_def = set(), set(), set()
        for b in inset:
            blk = blocks[str(b)]
            for inst in blk["insts"]:
                defs, uses, _e, _c = defs_uses(inst)
                regs_def.update(x for x in defs if isinstance(x, int))
                regs_ref.update(x for x in uses if isinstance(x, int))
                if inst.get("slot"):
                    slot_names.add(inst["slot"])
                for sname in inst.get("slots") or []:
                    slot_names.add(sname)
                if inst.get("op") == "drop" and isinstance(inst.get("val"), int):
                    regs_ref.add(inst["val"])
                if inst.get("op") == "const":
                    regs_ref.discard(inst.get("val")) if isinstance(inst.get("val"), int) else None
            term = blk.get("term") or {}
            if isinstance(term.get("val"), int):
                regs_ref.add(term["val"])
            if isinstance(term.get("cond"), int):
                regs_ref.add(term["cond"])
        reg_ins = sorted(regs_ref - regs_def)
        slot_list = sorted(slot_names)
        fields = ["ParTrapHdr hdr;"]
        fields += [f"Val **f_slot_{sanitize(s)};" for s in slot_list]
        fields += [f"Val *f_v{r};" for r in reg_ins]
        fields.append("long long mem_limit; int depth;")
        L = [f"typedef struct {{ {' '.join(fields)} }} {argtype};",
             f"static void *{fnname}(void *arg) {{",
             f"    {argtype} *A = ({argtype}*)arg;",
             "    tp_is_worker = 1; tp_hdr = &A->hdr;",
             "    fuel_remaining = A->hdr.take;",
             "    mem_limit = A->mem_limit;",
             "    mem_used = 0;",
             "    call_depth = A->depth;"]
        for s in slot_list:
            L.append(f"    Val *slot_{sanitize(s)} = *A->f_slot_{sanitize(s)};")
        for r in reg_ins:
            L.append(f"    Val *v{r} = A->f_v{r};")
        for r in sorted((regs_ref | regs_def) - set(reg_ins)):
            L.append(f"    Val *v{r} = NULL;")

        def exit_lines():
            out = [f"    *A->f_slot_{sanitize(s)} = slot_{sanitize(s)};"
                   for s in slot_list]
            out.append("    A->hdr.consumed = (A->hdr.take < 0) ? 0 : (A->hdr.take - fuel_remaining);")
            out.append("    A->hdr.mem_used = mem_used;")
            out.append("    return NULL;")
            return out

        for b in sorted(inset):
            blk = blocks[str(b)]
            L.append(f"  L{b}:;")
            for inst in blk["insts"]:
                L.extend(self._inst(qname, inst, sizes))
            term = blk.get("term") or {}
            k = term.get("kind")
            if k == "jump":
                if term["to"] in stop:
                    L.extend(exit_lines())
                else:
                    L.append(f"    goto L{term['to']};")
            elif k == "branch":
                t_then, t_else = term["then"] in stop, term["else"] in stop
                if t_then and t_else:
                    L.extend(exit_lines())
                elif t_then:
                    L.append(f"    if (!truthy(v{term['cond']})) goto L{term['else']};")
                    L.extend(exit_lines())
                elif t_else:
                    L.append(f"    if (truthy(v{term['cond']})) goto L{term['then']};")
                    L.extend(exit_lines())
                else:
                    L.append(f"    if (truthy(v{term['cond']})) goto L{term['then']}; else goto L{term['else']};")
            else:
                L.extend(exit_lines())
        L.append("    return NULL;")
        L.append("}")
        return {"src": "\n".join(L), "fnname": fnname, "argtype": argtype,
                "slots": slot_list, "reg_ins": reg_ins}

    def _par_spawn_code(self, qname, info):
        sym = _c_str(qname)
        L = ["    {"]
        branches = info["branches"]
        for i, m in enumerate(branches):
            L.append(f"    {m['argtype']} A{i}; pthread_t th{i};")
        for i, m in enumerate(branches):
            for s in m["slots"]:
                L.append(f"    A{i}.f_slot_{sanitize(s)} = &slot_{sanitize(s)};")
            for r in m["reg_ins"]:
                L.append(f"    A{i}.f_v{r} = v{r};")
            L.append(f"    A{i}.hdr.code = NULL; A{i}.hdr.take = fuel_remaining;"
                     f" A{i}.hdr.consumed = 0; A{i}.hdr.mem_used = 0;"
                     f" A{i}.mem_limit = mem_limit; A{i}.depth = call_depth;")
        for i, m in enumerate(branches):
            L.append(f"    pthread_create(&th{i}, NULL, {m['fnname']}, &A{i});")
        for i, m in enumerate(branches):
            L.append(f"    pthread_join(th{i}, NULL);")
        for i, m in enumerate(branches):
            L.append(f"    if (A{i}.hdr.code) trap_now(A{i}.hdr.code, A{i}.hdr.msg, A{i}.hdr.sym);")
        cons = " + ".join(f"A{i}.hdr.consumed" for i in range(len(branches)))
        mems = " + ".join(f"A{i}.hdr.mem_used" for i in range(len(branches)))
        L.append(f"    if (fuel_remaining >= 0) {{ fuel_remaining -= ({cons});"
                 f" if (fuel_remaining < 0) trap_now(\"E901\", \"fuel exhausted\", {sym}); }}")
        L.append(f"    mem_used += ({mems});"
                 f" if (mem_limit >= 0 && mem_used > mem_limit)"
                 f" trap_now(\"E902\", \"memory limit exceeded\", {sym});")
        L.append("    }")
        return L

    def _err_check(self, var, propagate, presult=False):
        parts = []
        if presult:
            parts.append(f"if ({var} && {var}->tag == T_ERR && trap_fallible) {{ {var} = mk_err_result(trap_code, trap_msg); clear_trap(); }}")
        if propagate:
            parts.append(f"if ({var} && {var}->tag == T_ERR) {{ clear_trap(); return mk_none(); }}")
        elif not presult:
            parts.append(f"if ({var} && {var}->tag == T_ERR) return {var};")
        return " ".join(parts)

    def _inst(self, qname, inst, sizes):
        op = inst.get("op")
        sym = _c_str(qname)
        dst = inst.get("dst")
        L = []
        if op == "fueltick":
            if not self.release:
                L.append(f"    charge_fuel({inst.get('cost',1)}, {sym});")
        elif op == "const":
            v = inst.get("val")
            if isinstance(v, list) and len(v) == 2 and v[0] == "__enum__":
                L.append(f"    v{dst} = mk_enum({_c_str(str(v[1]))});")
            elif v is None:
                L.append(f"    v{dst} = mk_none();")
            elif v is True:
                L.append(f"    v{dst} = mk_bool(1);")
            elif v is False:
                L.append(f"    v{dst} = mk_bool(0);")
            elif isinstance(v, int):
                if v < -(2**63) or v > 2**63 - 1:
                    L.append(f"    trap_now(\"E152\", \"integer overflow\", {sym});")
                    L.append(f"    v{dst} = mk_none();")
                else:
                    L.append(f"    v{dst} = mk_int({v}LL);")
            elif isinstance(v, float):
                L.append(f"    v{dst} = mk_float({v!r});")
            elif isinstance(v, str):
                L.append(f"    v{dst} = mk_str({_c_str(v)});")
            else:
                L.append(f"    v{dst} = mk_none();")
        elif op == "load":
            L.append(f"    v{dst} = slot_{sanitize(inst['slot'])};")
        elif op == "store":
            L.append(f"    slot_{sanitize(inst['slot'])} = v{inst['src']};")
        elif op == "alloc":
            L.append(f"    charge_mem({inst.get('size',32)}, {sym});")
            L.append(f"    v{dst} = mk_none();")
        elif op == "reusealloc":
            L.append(f"    charge_mem({inst.get('size',32)}, {sym});")
            L.append(f"    v{dst} = mk_none();")
        elif op == "dup":
            pass
        elif op == "drop":
            sz = sizes.get(inst.get("val"), 0)
            if sz:
                L.append(f"    free_mem({sz});")
        elif op == "listlit":
            elems = inst.get("elems", [])
            arr = "{" + ", ".join(f"v{e}" for e in elems) + "}"
            L.append(f"    {{ Val *__items[] = {arr}; v{dst} = mk_list(__items, {len(elems)}); }}")
        elif op == "dictlit":
            pairs = inst.get("pairs", [])
            sets = "".join(f" dict_set(v{dst}, v{kk}, v{vv});" for kk, vv in pairs)
            L.append(f"    {{ v{dst} = mk_dict();{sets} }}")
        elif op == "structlit":
            fields = inst.get("fields", [])
            arr = "{" + ", ".join(f"v{v}" for _n, v in fields) + "}"
            narr = "{" + ", ".join(f"(char*){_c_str(n)}" for n, _v in fields) + "}"
            L.append(f"    {{ Val *__fvals[] = {arr}; char *__fnames[] = {narr}; "
                     f"v{dst} = mk_struct({_c_str(inst.get('type',''))}, __fnames, __fvals, {len(fields)}); }}")
        elif op == "indexget":
            L.append(f"    v{dst} = index_get(v{inst['arr']}, v{inst['idx']}, {sym}, {1 if inst.get('elided') else 0});")
        elif op == "indexset":
            L.append(f"    {{ Val *__a = v{inst['arr']}; Val *__i = v{inst['idx']};"
                     f" if (__a && __a->tag == T_DICT) dict_set(__a, __i, v{inst['val']});"
                     f" else if (!__a || __a->tag != T_LIST || !__i || __i->tag != T_INT || __i->i < 0 || __i->i >= __a->len)"
                     f" trap_now(\"E150\", \"index out of bounds\", {sym});"
                     f" else __a->elems[__i->i] = v{inst['val']}; }}")
        elif op == "fieldget":
            L.append(f"    v{dst} = field_get(v{inst['obj']}, {_c_str(inst.get('field',''))}, {sym});")
        elif op == "fieldset":
            L.append(f"    field_set(v{inst['obj']}, {_c_str(inst.get('field',''))}, v{inst['val']}, {sym});")
        elif op == "len":
            L.append(f"    v{dst} = mk_int((int64_t)len_of(v{inst['obj']}, {sym}));")
        elif op == "binop":
            b = inst.get("bin")
            a, bb = f"v{inst['a']}", f"v{inst['b']}"
            if b in ("+", "-", "*", "/", "%", "&", "^"):
                if qname in self.proven:
                    # Tier-2 proved this fn trap-free: unchecked int
                    # fast path, generic checked arith() as fallback.
                    guard = ""
                    if b in ("/", "%"):
                        guard = f" && __b->i != 0 && !(__a->i == INT64_MIN && __b->i == -1)"
                    L.append(
                        f"    {{ Val *__a = {a}; Val *__b = {bb};"
                        f" if (__a->tag == T_INT && __b->tag == T_INT{guard})"
                        f" v{dst} = mk_int(__a->i {b} __b->i);"
                        f" else v{dst} = arith({_c_str(b)}, __a, __b, {sym}); }}")
                else:
                    L.append(f"    v{dst} = arith({_c_str(b)}, {a}, {bb}, {sym});")
            elif b in ("==", "!="):
                cmp_ = f"val_eq({a}, {bb})"
                L.append(f"    v{dst} = mk_bool({'!' if b=='!=' else ''}({cmp_}));")
            elif b in ("<", "<=", ">", ">="):
                ops = {"<": "__c < 0", "<=": "__c <= 0", ">": "__c > 0", ">=": "__c >= 0"}[b]
                L.append(f"    {{ int __c = val_cmp({a}, {bb}, {sym}); v{dst} = mk_bool({ops}); }}")
            elif b == "and":
                L.append(f"    v{dst} = mk_bool(truthy({a}) && truthy({bb}));")
            elif b == "or":
                L.append(f"    v{dst} = mk_bool(truthy({a}) || truthy({bb}));")
            elif b == "in":
                L.append(f"    v{dst} = mk_bool(val_in({bb}, {a}, {sym}));")
            else:
                self.errors.append(f"binop '{b}' in {qname}")
                L.append(f"    v{dst} = mk_none();")
        elif op == "unop":
            if inst.get("un") == "!":
                L.append(f"    v{dst} = mk_bool(!truthy(v{inst['a']}));")
            else:
                L.append(f"    v{dst} = negate(v{inst['a']}, {sym});")
        elif op == "range":
            incl = 1 if inst.get("incl") else 0
            L.append(f"    {{ Val *__l = mk_list(NULL, 0); long long __lo = v{inst['lo']}->i;"
                     f" long long __hi = v{inst['hi']}->i + {incl};"
                     f" for (long long __k = __lo; __k < __hi; __k++) list_push(__l, mk_int(__k));"
                     f" v{dst} = __l; }}")
        elif op == "optprop":
            L.append(f"    if (!v{inst['src']} || v{inst['src']}->tag == T_NONE) return mk_none();")
            L.append(f"    v{dst} = v{inst['src']};")
        elif op == "forceunwrap":
            L.append(f"    if (!v{inst['src']} || v{inst['src']}->tag == T_NONE)"
                     f" trap_now(\"E150\", \"force-unwrap (!) of None\", {sym});")
            L.append(f"    v{dst} = v{inst['src']};")
        elif op == "assert":
            L.append(f"    if (!truthy(v{inst['cond']})) trap_now(\"E170\", \"assertion failed\", {sym});")
        elif op == "refine":
            src = f"v{inst['src']}"
            if inst.get("lo") is not None:
                L.append(f"    if ({src}->tag == T_INT && ({src}->i < {inst['lo']}LL || {src}->i > {inst['hi']}LL))"
                         f" trap_now(\"E112\", \"refined type violated at runtime\", {sym});")
            if inst.get("min_len"):
                L.append(f"    if (({src}->tag == T_STR || {src}->tag == T_LIST) && {src}->len < {inst['min_len']})"
                         f" trap_now(\"E112\", \"refined type violated at runtime\", {sym});")
        elif op == "resultunwrap":
            L.append(f"    {{ int __e = 0; v{dst} = result_unwrap(v{inst['src']}, &__e); if (__e) return v{dst}; }}")
        elif op == "closure":
            caps = inst.get("captures") or {}
            _names = ", ".join(_c_str(s) for s in caps.keys())
            _vals = ", ".join(f"v{r}" for r in caps.values())
            _lid = getattr(self, "_lambda_ids", {}).get(inst.get("fn"), 0)
            L.append(f"    {{ char *__cn[] = {{{_names}}}; Val *__cv[] = {{{_vals}}}; v{dst} = mk_closure({_lid}, {_c_str(inst.get('fn', ''))}, __cn, __cv, {len(caps)}); }}")
        elif op == "mockbegin":
            cap = inst.get("cap") or "FS"
            idx = {"FS": 0, "Net": 1, "IO": 2}.get(cap)
            if idx is None:
                self.errors.append(f"{cap}.mock in {qname} (native subset: FS/Net/IO only)")
            else:
                L.append(f"    mock_push({idx}, v{inst.get('src')});")
        elif op == "mockend":
            cap = inst.get("cap") or "FS"
            idx = {"FS": 0, "Net": 1, "IO": 2}.get(cap)
            if idx is not None:
                L.append(f"    mock_pop({idx});")
        elif op == "tasknew":
            _names = list(inst.get("slots", [])) + [inst.get("task_slot")]
            _snames = ", ".join(_c_str(sanitize(nm)) for nm in _names)
            _svals = ", ".join([f"v{a}" for a in inst.get("args", [])] + ["mk_none()"])
            _tnames = ", ".join(_c_str(x) for x in
                                ("poller", "state", "done", "running", "result",
                                 "waiting", "slots", "state_slot"))
            L.append(f"    {{ Val *__sv[] = {{{_svals}}}; char *__sn[] = {{{_snames}}};"
                     f" Val *__slots = mk_struct(\"TaskSlots\", __sn, __sv, {len(_names)});"
                     f" Val *__tv[] = {{mk_str({_c_str(inst.get('poller'))}), mk_int(0), mk_int(0), mk_int(0), mk_none(), mk_none(), __slots, mk_str({_c_str(sanitize(inst.get('state_slot') or '__tstate'))})}};"
                     f" char *__tn[] = {{{_tnames}}};"
                     f" Val *__t = mk_struct(\"Task\", __tn, __tv, 8);"
                     f" field_set(__slots, {_c_str(sanitize(inst.get('task_slot')))}, __t, {sym});"
                     f" v{dst} = __t; }}")
        elif op == "taskget":
            L.append(f"    v{dst} = task_slot_get(v{inst['obj']}, {_c_str(sanitize(inst.get('name')))});")
        elif op == "taskset":
            L.append(f"    task_slot_set(v{inst['obj']}, {_c_str(sanitize(inst.get('name')))}, v{inst['src']}, {sym});")
        elif op == "taskdone":
            L.append(f"    {{ Val *__t = v{inst['obj']}; field_set(__t, \"done\", mk_int(1), {sym});"
                     f" field_set(__t, \"result\", v{inst['src']}, {sym}); field_set(__t, \"waiting\", mk_none(), {sym}); }}")
        elif op == "taskcheck":
            L.append(f"    {{ Val *__in = v{inst['obj']}; Val *__out = v{inst['task']};"
                     f" Val *__d = task_field_or_none(__in, \"done\");"
                     f" if (__d && __d->i) {{ v{dst} = task_field_or_none(__in, \"result\"); v{inst['ready']} = mk_bool(1); }}"
                     f" else {{ if (__out && __out->tag == T_STRUCT) field_set(__out, \"waiting\", __in, {sym}); v{dst} = mk_none(); v{inst['ready']} = mk_bool(0); }} }}")
        elif op == "taskpoll":
            L.append(f"    v{inst['ready']} = mk_bool(task_poll_once(v{inst['obj']}, {sym}));")
            L.append(f"    v{dst} = task_field_or_none(v{inst['obj']}, \"result\");")
        elif op == "taskawait":
            L.append(f"    v{dst} = task_await(v{inst['obj']}, {sym});")
        elif op == "mutexnew" and self.threaded:
            L.append(f"    v{dst} = mutex_new_val(v{inst.get('val')}, {int(inst.get('level', 0))}LL, {sym});")
        elif op == "mutexnew":
            L.append(f"    {{ Val *__vals[] = {{v{inst.get('val')}, mk_bool(0), mk_int({int(inst.get('level', 0))})}};"
                     f" char *__names[] = {{(char*)\"value\", (char*)\"locked\", (char*)\"level\"}};"
                     f" v{dst} = mk_struct(\"Mutex\", __names, __vals, 3); }}")
        elif op == "lock" and self.threaded:
            L.append(f"    v{dst} = mutex_lock_val(v{inst['obj']}, {sym});")
        elif op == "unlock" and self.threaded:
            L.append(f"    v{dst} = mutex_unlock_val(v{inst['obj']}, {sym});")
        elif op == "lock":
            L.append(f"    {{ Val *__m = v{inst['obj']};"
                     f" if (!__m || __m->tag != T_STRUCT) trap_now(\"E166\", \"lock of non-mutex value\", {sym});"
                     f" Val *__l = field_get(__m, \"locked\", {sym});"
                     f" if (__l && __l->i) trap_now(\"E166\", \"mutex already locked (deadlock)\", {sym});"
                     f" field_set(__m, \"locked\", mk_bool(1), {sym}); v{dst} = mk_none(); }}")
        elif op == "unlock":
            L.append(f"    {{ Val *__m = v{inst['obj']};"
                     f" if (!__m || __m->tag != T_STRUCT) trap_now(\"E166\", \"unlock of non-mutex value\", {sym});"
                     f" Val *__l = field_get(__m, \"locked\", {sym});"
                     f" if (!__l || !__l->i) trap_now(\"E166\", \"unlock of unlocked mutex\", {sym});"
                     f" field_set(__m, \"locked\", mk_bool(0), {sym}); v{dst} = mk_none(); }}")
        elif op == "contractcheck":
            kind = inst.get("kind", "req")
            code = "E171" if kind == "req" else "E172"
            L.append(f"    if (!truthy(v{inst.get('val')})) trap_now(\"{code}\", \"{kind} violated\", {sym});")
        elif op == "snapcopy":
            L.append(f"    v{dst} = snap_copy(v{inst.get('src')});")
        elif op == "parbegin":
            L.append("    /* parbegin: branches execute sequentially in branch order on native/WASI */")
        elif op == "parjoin":
            pushes = "".join(f" list_push(__l, slot_{sanitize(s)});"
                             for s in inst.get("slots", []))
            L.append(f"    {{ Val *__l = mk_list(NULL, 0);{pushes} v{dst} = __l; }}")
        elif op == "call":
            L.extend(self._call(qname, inst, sym))
        elif op == "callval":
            _cargs = inst.get("args", [])
            _arr = ", ".join(f"v{a}" for a in _cargs)
            L.append(f"    {{ Val *__a[] = {{{_arr}}}; v{dst} = closure_call(v{inst['fn']}, __a, {len(_cargs)}, {sym}); }}")
            L.append(f"    {self._err_check(f'v{dst}', bool(inst.get('propagate')), bool(inst.get('presult')))}")
        elif op == "method":
            L.extend(self._method(qname, inst, sym))
        else:
            self.errors.append(f"RIR op '{op}' in {qname}")
            L.append(f"    v{dst} = mk_none();")
        return L

    def _call(self, qname, inst, sym):
        dst = inst["dst"]
        callee = inst.get("callee") or ""
        args = [f"v{a}" for a in inst.get("args", [])]
        prop = bool(inst.get("propagate"))
        pres = bool(inst.get("presult"))
        typeargs = inst.get("typeargs") or []
        # builtin?
        short = callee[5:] if callee.startswith("std::") else callee
        if callee in self.fns:
            L = [f"    v{dst} = {_sy(callee)}({', '.join(args)});",
                 f"    {self._err_check(f'v{dst}', prop, pres)}"]
            return L
        if short == "print":
            a0 = args[0] if args else "mk_none()"
            return [f"    v{dst} = call_print({a0});"]
        if short == "len":
            a0 = args[0] if args else "mk_none()"
            return [f"    v{dst} = mk_int((int64_t)len_of({a0}, {sym}));"]
        if short == "str":
            a0 = args[0] if args else "mk_none()"
            return [f"    {{ char __b[4096]; fmt_val({a0}, __b, sizeof(__b)); v{dst} = mk_str(__b); }}"]
        if short == "redact":
            a0 = args[0] if args else "mk_none()"
            return [f"    v{dst} = ({a0} && ({a0}->tag == T_STR || {a0}->tag == T_INT || {a0}->tag == T_FLOAT)) ? mk_str(\"***\") : {a0};"]
        if short == "fs.read":
            a0 = args[0] if args else "mk_none()"
            L = [f"    v{dst} = fs_read({a0}->s, {sym});",
                 f"    {self._err_check(f'v{dst}', prop, pres)}"]
            return L
        if short == "fs.write":
            L = []
            L.append(f"    if (mock_depth2[0] > 0) {{ field_set(mock_stack[0][mock_depth2[0]-1], {args[0]}->s, {args[1]}, {sym}); v{dst} = mk_none(); }}")
            L.append(f"    else {{ FILE *__f = fopen({args[0]}->s, \"w\");"
                     f" if (!__f) {{ v{dst} = trap_fallible_ret(\"E904\", \"!FS write failed\", {sym}); }}"
                     f" else {{ char __b[4096]; fmt_val({args[1]}, __b, sizeof(__b)); fputs(__b, __f); fclose(__f); v{dst} = mk_none(); }} }}")
            L.append(f"    {self._err_check(f'v{dst}', prop, pres)}")
            return L
        if short == "fs.exists":
            return [f"    v{dst} = mk_bool(access({args[0]}->s, 0) == 0 || fopen({args[0]}->s, \"r\") != NULL);"]
        if short in ("net.get", "net.post", "http.get", "http.post"):
            a0 = args[0] if args else "mk_none()"
            return [f"    if (mock_depth2[1] > 0) {{ v{dst} = mock_str_result(mock_lookup(1, {a0}->s), \"Net\", {a0}->s, {sym}); }}"
                    f"    else {{ v{dst} = trap_fallible_ret(\"E903\", \"capability !Net denied (native backend)\", {sym}); }}",
                    f"    {self._err_check(f'v{dst}', prop, pres)}"]
        if short == "clock.now":
            return [f"    v{dst} = mk_int((int64_t)time(NULL));"]
        if short == "rand.int":
            return [f"    {{ long long __lo = {args[0]}->i, __hi = {args[1]}->i;"
                    f" if (__hi < __lo) trap_now(\"E152\", \"rand.int: empty range\", {sym});"
                    f" v{dst} = mk_int((int64_t)(__lo + (rand() % (long long)(__hi - __lo + 1)))); }}"]
        if short == "rand.float":
            return [f"    v{dst} = mk_float(rand() / (double)RAND_MAX);"]
        if short == "env":
            return [f"    {{ Val *__hit = (mock_depth2[2] > 0) ? mock_lookup(2, {args[0]}->s) : NULL; if (mock_depth2[2] > 0) {{ if (!__hit) {{ snprintf(trap_buf, sizeof(trap_buf), \"mock !IO miss: no entry for '%s'\", {args[0]}->s); v{dst} = trap_fallible_ret(\"E905\", trap_buf, {sym}); }} else v{dst} = __hit; }} else {{ const char *__e = getenv({args[0]}->s); v{dst} = mk_str(__e ? __e : \"\"); }} }}",
                    f"    {self._err_check(f'v{dst}', prop, pres)}"]
        if short == "log.info":
            return [f"    {{ char __b[2048]; fmt_val({args[0]}, __b, sizeof(__b)); fprintf(stderr, \"%s\\n\", __b); v{dst} = mk_none(); }}"]
        if short == "abort":
            return [f"    trap_now(\"E161\", \"abort\", {sym}); v{dst} = mk_none();"]
        if short == "hash":
            a0 = args[0] if args else "mk_none()"
            return [f"    v{dst} = mk_int((int64_t)hash_value({a0}));"]
        if short == "json.encode":
            a0 = args[0] if args else "mk_none()"
            return [f"    v{dst} = mk_str(json_encode({a0}));"]
        if short == "json.decode":
            a0 = args[0] if args else "mk_none()"
            tname = typeargs[0] if typeargs else ""
            if tname in self.prog.enums:
                tname = "enum"
            elif tname.startswith("[") and tname.endswith("]") and tname[1:-1] in self.prog.enums:
                tname = "[enum]"
            L = [f"    v{dst} = json_decode({a0}->s, {_c_str(tname)}, {sym});",
                 f"    {self._err_check(f'v{dst}', prop, pres)}"]
            return L
        # unresolved callee: maybe a user fn under a short name
        shortname = callee.rsplit("::", 1)[-1].rsplit(".", 1)[-1]
        for q in self.fns:
            if q.endswith("::" + shortname):
                return [f"    v{dst} = {_sy(q)}({', '.join(args)});",
                        f"    {self._err_check(f'v{dst}', prop, pres)}"]
        if short in ("Ok", "Err"):
            a0 = args[0] if args else "mk_none()"
            return [f"    v{dst} = mk_result({1 if short == 'Ok' else 0}, {a0});",
                    f"    {self._err_check(f'v{dst}', prop, pres)}"]
        self.errors.append(f"call to '{callee}' in {qname}")
        return [f"    v{dst} = mk_none();"]

    def _method(self, qname, inst, sym):
        dst = inst["dst"]
        obj = f"v{inst['obj']}"
        method = inst.get("method")
        args = [f"v{a}" for a in inst.get("args", [])]
        if method == "len":
            return [f"    v{dst} = mk_int((int64_t)len_of({obj}, {sym}));"]
        if method in ("push", "append"):
            return [f"    if ({obj}->tag != T_LIST) trap_now(\"E153\", \"push on non-list\", {sym});"
                    f"    list_push({obj}, {args[0]}); v{dst} = mk_none();"]
        if method == "pop":
            return [f"    {{ Val *__r = mk_none(); if ({obj}->tag == T_LIST && {obj}->len > 0) {{ __r = {obj}->elems[{obj}->len - 1]; {obj}->len--; }} v{dst} = __r; }}"]
        if method == "slice":
            return [f"    {{ long __lo = {args[0]} ? (long){args[0]}->i : 0; long __hi = {args[1]} ? (long){args[1]}->i : {obj}->len; long __n = {obj}->len;"
                    f" if (__lo < 0) __lo = 0; if (__lo > __n) __lo = __n; if (__hi < 0) __hi = 0; if (__hi > __n) __hi = __n;"
                    f" if (__hi < __lo) __hi = __lo;"
                    f" if ({obj}->tag == T_STR) v{dst} = mk_strn({obj}->s + __lo, __hi - __lo);"
                    f" else v{dst} = mk_list({obj}->elems + __lo, __hi - __lo); }}"]
        if method == "contains":
            a0 = args[0] if args else "mk_none()"
            return [f"    v{dst} = mk_bool(val_in({obj}, {a0}, {sym}));"]
        if method == "sum":
            return [f"    {{ Val *__t = mk_int(0); for (long k = 0; k < {obj}->len; k++) __t = arith(\"+\", __t, {obj}->elems[k], {sym}); v{dst} = __t; }}"]
        if method == "iter":
            return [f"    v{dst} = mk_list({obj}->elems, {obj}->len);"]
        if method == "keys":
            return [f"    {{ Val *__l = mk_list(NULL, 0); if ({obj} && {obj}->tag == T_DICT) {{ for (long k = 0; k < {obj}->len; k++) list_push(__l, {obj}->dkeys[k]); }} else if ({obj} && {obj}->tag == T_STRUCT) {{ for (long k = 0; k < {obj}->len; k++) list_push(__l, mk_str({obj}->fnames[k])); }} v{dst} = __l; }}"]
        if method == "values":
            return [f"    v{dst} = mk_list({obj}->elems, {obj}->len);"]
        if method == "get":
            if not args:
                return [f"    v{dst} = field_get({obj}, \"value\", {sym});"]
            dflt = args[1] if len(args) > 1 else "mk_none()"
            return [f"    {{ Val *__r = NULL; if ({obj} && {obj}->tag == T_DICT) __r = dict_get({obj}, {args[0]}); else if ({obj} && {obj}->tag == T_STRUCT && {args[0]}->tag == T_STR) {{ for (long k = 0; k < {obj}->len; k++) if (!strcmp({obj}->fnames[k], {args[0]}->s)) {{ __r = {obj}->elems[k]; break; }} }} v{dst} = __r ? __r : {dflt}; }}"]
        if method == "set":
            return [f"    field_set({obj}, \"value\", {args[0]}, {sym}); v{dst} = mk_none();"]
        if method == "join":
            return [f"    {{ char *__acc = (char*)malloc(8192); *__acc = 0; size_t __o = 0;"
                    f" for (long k = 0; k < {obj}->len; k++) {{ char __b[1024]; fmt_val({obj}->elems[k], __b, sizeof(__b));"
                    f" if (k) {{ strcpy(__acc + __o, {args[0]}->s); __o += strlen({args[0]}->s); }}"
                    f" strcpy(__acc + __o, __b); __o += strlen(__b); }} v{dst} = mk_strn(__acc, __o); }}"]
        if method in ("upper", "lower", "strip", "trim"):
            fn = {"upper": "toupper", "lower": "tolower"}.get(method)
            if fn:
                return [f"    {{ char *__b = strdup({obj}->s); for (char *__p = __b; *__p; __p++) *__p = {fn}((unsigned char)*__p); v{dst} = mk_str(__b); }}"]
            return [f"    {{ const char *__p = {obj}->s; while (*__p == ' ' || *__p == '\\t' || *__p == '\\n') __p++;"
                    f" const char *__e = __p + strlen(__p); while (__e > __p && (__e[-1] == ' ' || __e[-1] == '\\t' || __e[-1] == '\\n')) __e--;"
                    f" v{dst} = mk_strn(__p, (size_t)(__e - __p)); }}"]
        if method == "split":
            return [f"    {{ Val *__l = mk_list(NULL, 0); const char *__sep = {args[0]}->s; const char *__cur = {obj}->s;"
                    f" if (!__sep || !*__sep) {{ v{dst} = __l; }} else {{"
                    f" while (1) {{ const char *__hit = strstr(__cur, __sep);"
                    f" if (!__hit) {{ list_push(__l, mk_strn(__cur, strlen(__cur))); break; }}"
                    f" list_push(__l, mk_strn(__cur, (size_t)(__hit - __cur))); __cur = __hit + strlen(__sep); }} v{dst} = __l; }} }}"]
        if method == "insert":
            a0 = args[0] if args else "mk_none()"
            a1 = args[1] if len(args) > 1 else "mk_bool(1)"
            return [f"    {{ int __ex = 0; if ({obj} && {obj}->tag == T_DICT) __ex = dict_set({obj}, {a0}, {a1}); else trap_now(\"E153\", \"insert on non-dict\", {sym}); v{dst} = mk_bool(!__ex); }}"]
        if method == "add":
            a0 = args[0] if args else "mk_none()"
            return [f"    {{ if ({obj} && {obj}->tag == T_DICT) dict_set({obj}, {a0}, mk_bool(1)); else trap_now(\"E153\", \"add on non-dict\", {sym}); v{dst} = mk_none(); }}"]
        if method == "remove":
            a0 = args[0] if args else "mk_none()"
            return [f"    {{ int __ex = 0; if ({obj} && {obj}->tag == T_DICT) __ex = dict_del({obj}, {a0}); else trap_now(\"E153\", \"remove on non-dict\", {sym}); v{dst} = mk_bool(__ex); }}"]
        if method in ("is_ok", "is_err", "unwrap_or"):
            a0 = args[0] if args else "mk_none()"
            if method == "is_ok":
                tail = f"v{dst} = mk_bool(__t == 1);"
            elif method == "is_err":
                tail = f"v{dst} = mk_bool(__t == 0);"
            else:
                tail = f"{{ Val *__v = dict_get_str({obj}, \"value\"); v{dst} = (__t == 1 && __v) ? __v : {a0}; }}"
            return [f"    {{ int __t = result_tag({obj}); if (__t < 0) trap_now(\"E153\", \"{method} on non-Result\", {sym}); {tail} }}"]
        if method in ("map", "filter"):
            a0 = args[0] if args else "mk_none()"
            _elem = f"({obj} && {obj}->tag == T_DICT) ? {obj}->dkeys[k] : ({obj} && {obj}->tag == T_STR) ? mk_strn({obj}->s + k, 1) : {obj}->elems[k]"
            if method == "map":
                return [f"    {{ Val *__l = mk_list(NULL, 0); for (long k = 0; k < {obj}->len; k++) {{ Val *__e = {_elem}; Val *__a1[] = {{ __e }}; Val *__r = closure_call({a0}, __a1, 1, {sym}); if (__r && __r->tag == T_ERR) return __r; list_push(__l, __r); }} v{dst} = __l; }}"]
            return [f"    {{ Val *__l = mk_list(NULL, 0); for (long k = 0; k < {obj}->len; k++) {{ Val *__e = {_elem}; Val *__a1[] = {{ __e }}; Val *__r = closure_call({a0}, __a1, 1, {sym}); if (__r && __r->tag == T_ERR) return __r; if (truthy(__r)) list_push(__l, __e); }} v{dst} = __l; }}"]
        _derive_suffix = {"eq": "eq", "equals": "eq", "hash": "hash",
                          "to_json": "to_json", "to_cli": "to_cli"}.get(method)
        if _derive_suffix:
            lines = [f"    v{dst} = mk_none();"]
            found = False
            for q in sorted(self.fns):
                short = q.rsplit("::", 1)[-1]
                mark = "__" + _derive_suffix
                if short.endswith(mark):
                    tname = short[: -len(mark)]
                    call_args = ", ".join([obj] + args)
                    if tname in self.prog.enums:
                        _vs = self.prog.enums[tname]
                        if _vs:
                            _mem = " || ".join(f"!strcmp({obj}->s, {_c_str(v)})" for v in _vs)
                            lines.append(
                                f"    if ({obj} && {obj}->tag == T_ENUM && ({_mem})) "
                                f"v{dst} = {_sy(q)}({call_args});")
                    else:
                        lines.append(
                            f"    if ({obj} && {obj}->tag == T_STRUCT && !strcmp({obj}->s, {_c_str(tname)})) "
                            f"v{dst} = {_sy(q)}({call_args});")
                    found = True
            if found:
                return lines
        self.errors.append(f"method '.{method}' in {qname}")
        return [f"    v{dst} = mk_none();"]


# ------------------------------------------------------------ scalar fast-path
# Functions whose signature is all unboxed scalars (i64/u64/f64/bool)
# and whose RIR body stays within a scalar-safe op set get an unboxed
# C helper `{sy}_s` plus a thin Val adapter as their _impl. Call
# sites inside scalar helpers call `_s` directly (0 allocations);
# Val callers go through the wrapper -> adapter. Eligibility is
# conservative: any doubt (unknown types, mixed slots, unsafe ops,
# contracts, propagate calls) falls back to the Val path.
_SCALAR_CTYPE = {"i64": "int64_t", "u64": "uint64_t", "f64": "double",
                 "bool": "int"}
_CMP_OPS = {"==", "!=", "<", "<=", ">", ">="}


def _reachable_blocks(fn):
    """Block ids reachable from fn['entry'] via jump/branch terms.
    Dead blocks (e.g. fallthrough leftovers) must not poison scalar
    eligibility or emission."""
    blocks = fn["blocks"]
    reach = set()
    stack = [fn.get("entry", 0)]
    while stack:
        b = stack.pop()
        if b in reach or str(b) not in blocks:
            continue
        reach.add(b)
        term = blocks[str(b)].get("term") or {}
        if term.get("kind") == "jump":
            stack.append(term["to"])
        elif term.get("kind") == "branch":
            stack.extend([term["then"], term["else"]])
    return reach


def _scalar_sig_type(ty):
    if ty[0] == "int" and len(ty) > 2 and ty[2] == 64:
        return "i64" if ty[1] else "u64"
    if ty[0] == "float" and (len(ty) < 2 or ty[1] == 64):
        return "f64"
    if ty[0] == "bool":
        return "bool"
    return None


def _sc_fits(v, kind):
    if kind == "i64":
        return -(2 ** 63) <= v <= 2 ** 63 - 1
    if kind == "u64":
        return 0 <= v < 2 ** 64
    return False


def _sc_const_kind(v):
    if isinstance(v, bool):
        return "bool"
    if isinstance(v, int):
        if _sc_fits(v, "i64"):
            return "i64"
        if _sc_fits(v, "u64"):
            return "u64"
        return None
    if isinstance(v, float):
        return "f64"
    return None


def _sc_unify_kind(kind, v):
    if kind in ("i64", "u64"):
        return kind if isinstance(v, int) and not isinstance(v, bool) \
            and _sc_fits(v, kind) else None
    if kind == "f64":
        return "f64" if isinstance(v, (int, float)) \
            and not isinstance(v, bool) else None
    if kind == "bool":
        return "bool" if isinstance(v, bool) else None
    return None


def _sc_unify(ta, tb):
    ca = isinstance(ta, tuple)
    cb = isinstance(tb, tuple)
    if ca and cb:
        va, vb = ta[1], tb[1]
        if isinstance(va, float) or isinstance(vb, float):
            return "f64"
        if _sc_fits(va, "i64") and _sc_fits(vb, "i64"):
            return "i64"
        if _sc_fits(va, "u64") and _sc_fits(vb, "u64"):
            return "u64"
        return None
    if ca:
        return _sc_unify_kind(tb, ta[1])
    if cb:
        return _sc_unify_kind(ta, tb[1])
    return ta if ta == tb else None


def _sc_literal(v):
    if isinstance(v, bool):
        return "1" if v else "0"
    if isinstance(v, int):
        return f"{v}LL" if -(2 ** 63) <= v <= 2 ** 63 - 1 else f"{v}ULL"
    r = repr(float(v))
    return r if ("." in r or "e" in r or "E" in r) else r + ".0"


def _sc_unbox(v, kind):
    if kind == "i64":
        return f"(int64_t){v}->i"
    if kind == "u64":
        return f"(uint64_t){v}->i"
    if kind == "f64":
        return f"({v}->tag == T_FLOAT ? {v}->f : (double){v}->i)"
    return f"({v}->i != 0)"


def _sc_box(v, kind):
    if kind == "i64":
        return f"mk_int((int64_t)({v}))"
    if kind == "u64":
        return f"mk_int((int64_t)(uint64_t)({v}))"
    if kind == "f64":
        return f"mk_float((double)({v}))"
    return f"mk_bool({v})"


def _sc_zero(kind):
    return "0.0" if kind == "f64" else "0"


def _ffi_ctype(ty):
    """RIFT checker type -> C11 type for extern marshalling."""
    if ty[0] == "opt":
        return _ffi_ctype(ty[1])
    if ty[0] == "int":
        bits = ty[2] if len(ty) > 2 else 64
        return {(True, 64): "int64_t", (False, 64): "uint64_t",
                (True, 32): "int32_t", (False, 32): "uint32_t",
                (True, 16): "int32_t", (False, 16): "uint32_t",
                (True, 8): "int32_t", (False, 8): "uint32_t"}.get((bool(ty[1]), bits), "int64_t")
    if ty[0] == "float":
        return "float" if (len(ty) > 1 and ty[1] == 32) else "double"
    if ty[0] == "bool":
        return "_Bool"
    if ty[0] == "str":
        return "const char*"
    if ty[0] == "ptr":
        return "void*"
    if ty[0] == "void":
        return "void"
    return "int64_t"


def _ffi_unmarshal(i, ty, sym):
    """Val* a<i> -> C local c<i>, with safety checks."""
    v = f"a{i}"
    c = f"c{i}"
    pre = f"    if (!{v}) trap_now(\"E153\", \"ffi argument is None\", {sym});"
    if ty[0] == "opt":
        inner = ty[1]
        if inner[0] == "ptr":
            return [pre,
                    f"    void *{c} = ({v}->tag == T_NONE) ? NULL : "
                    f"({v}->tag == T_PTR ? {v}->user : (trap_now(\"E153\", \"ffi Ptr? argument is not a Ptr\", {sym}), NULL));"]
        return [pre, f"    {c} = {v}->i;"]  # unreachable (checker rejects)
    if ty[0] == "int":
        bits = ty[2] if len(ty) > 2 else 64
        ct = _ffi_ctype(ty)
        if bits == 32 and ty[1]:
            return [f"    if (!{v} || {v}->tag != T_INT || {v}->i < INT32_MIN || {v}->i > INT32_MAX) "
                    f"trap_now(\"E152\", \"ffi i32 argument out of range\", {sym});",
                    f"    {ct} {c} = ({ct}){v}->i;"]
        if bits == 32:
            return [f"    if (!{v} || {v}->tag != T_INT || {v}->i < 0 || {v}->i > 4294967295LL) "
                    f"trap_now(\"E152\", \"ffi u32 argument out of range\", {sym});",
                    f"    {ct} {c} = ({ct}){v}->i;"]
        return [pre, f"    {ct} {c} = ({ct}){v}->i;"]
    if ty[0] == "float":
        ct = _ffi_ctype(ty)
        return [pre, f"    {ct} {c} = ({ct})({v}->tag == T_FLOAT ? {v}->f : (double){v}->i);"]
    if ty[0] == "bool":
        return [pre, f"    _Bool {c} = {v}->i != 0;"]
    if ty[0] == "str":
        return [f"    if (!{v} || {v}->tag != T_STR) trap_now(\"E153\", \"ffi str argument is not a string\", {sym});",
                f"    if (strlen({v}->s) != (size_t){v}->len) trap_now(\"E153\", \"ffi str argument contains interior NUL\", {sym});",
                f"    const char *{c} = {v}->s;"]
    if ty[0] == "ptr":
        return [f"    if (!{v} || {v}->tag != T_PTR) trap_now(\"E153\", \"ffi Ptr argument is not a Ptr\", {sym});",
                f"    void *{c} = {v}->user;"]
    return [pre, f"    int64_t {c} = {v}->i;"]


def _ffi_marshal_return(ty, sym):
    """C __r -> Val* return line."""
    if ty[0] == "opt":
        inner = ty[1]
        if inner[0] == "str":
            return f"    return __r ? mk_str(__r) : mk_none();"
        if inner[0] == "ptr":
            return f"    return __r ? mk_ptr(__r) : mk_none();"
        return "    return mk_none();"
    if ty[0] == "int":
        bits = ty[2] if len(ty) > 2 else 64
        if bits == 64 and not ty[1]:
            return "    return mk_int((int64_t)(uint64_t)__r);"
        return "    return mk_int((int64_t)__r);"
    if ty[0] == "float":
        return "    return mk_float((double)__r);"
    if ty[0] == "bool":
        return "    return mk_bool(__r ? 1 : 0);"
    if ty[0] == "str":
        return (f"    if (!__r) trap_now(\"E153\", \"ffi returned NULL for str\", {sym});\n"
                "    return mk_str(__r);")
    if ty[0] == "ptr":
        return (f"    if (!__r) trap_now(\"E153\", \"ffi returned NULL for Ptr\", {sym});\n"
                "    return mk_ptr(__r);")
    return "    return mk_none();"


def generate_c(prog, fns, entry_qname, threaded=False, release=False,
               proven=None, total_fns=None) -> str:
    return CGen(prog, fns, threaded=threaded, release=release,
                proven=proven, total_fns=total_fns).generate(entry_qname)


def find_zig():
    """Return a zig command list or None."""
    z = shutil.which("zig")
    if z:
        return [z]
    try:
        import ziglang  # noqa: F401
        return [sys.executable, "-m", "ziglang"]
    except Exception:
        return None


def _native_cache_dir():
    """`~/.rift/cache/native` (or $RIFT_CACHE_DIR/native`); None if
    HOME is unavailable. Shared with the Rust engine — the key
    format below must stay identical in `rift-cgen`."""
    import os
    base = os.environ.get("RIFT_CACHE_DIR") or os.path.join(
        os.path.expanduser("~"), ".rift", "cache")
    if not base or base == "~/.rift/cache" and not os.path.expanduser("~"):
        return None
    return os.path.join(base, "native")


def _run_cc(cmd):
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=300)
    if p.returncode != 0:
        raise CodegenError("E300: C compilation failed:\n" + p.stderr[-4000:])


def compile_c(csrc: str, out_path: str, target: str = "native",
              link_args=(), threaded=False, release=False) -> str:
    """target: 'native' (gcc) or 'wasi' (zig cc). link_args are extra
    linker inputs (object paths / -l<lib>). Returns out_path.

    Native builds go through the content-addressed object cache
    (v0.4 #1): the generated C compiles once to
    `~/.rift/cache/native/<key>.o` (key = blake2b of opt level |
    threaded | link args | C source, identical in the Rust engine)
    and later builds just link it. `RIFT_NO_NATIVE_CACHE=1` opts out.
    """
    import os
    import tempfile
    src_path = out_path + ".c"
    with open(src_path, "w", encoding="utf-8") as fh:
        fh.write(csrc)
    if target == "native":
        cc = shutil.which("gcc") or shutil.which("cc") or shutil.which("clang")
        if not cc:
            raise CodegenError("E300: native backend needs gcc/cc/clang on PATH")
        opt = "-O3" if release else "-O2"
        cache_dir = None
        if os.environ.get("RIFT_NO_NATIVE_CACHE") != "1":
            cache_dir = _native_cache_dir()
        if cache_dir:
            try:
                from .store import content_hash
                os.makedirs(cache_dir, exist_ok=True)
                key = content_hash("native-v1|%s|%s|%s|%s" % (
                    opt, "1" if threaded else "0",
                    ",".join(link_args), csrc))
                obj_path = os.path.join(cache_dir, key + ".o")
                if not os.path.exists(obj_path):
                    c_path = os.path.join(cache_dir, key + ".c")
                    with open(c_path, "w", encoding="utf-8") as fh:
                        fh.write(csrc)
                    tmp_obj = obj_path + ".tmp%d" % os.getpid()
                    _run_cc([cc, opt, "-std=c11", "-Wall", "-Wextra",
                             "-Wno-unused-parameter", "-Wno-unused-variable",
                             "-c", c_path, "-o", tmp_obj])
                    os.replace(tmp_obj, obj_path)
                cmd = [cc, obj_path, "-o", out_path]
                if threaded:
                    cmd.append("-pthread")
                cmd += list(link_args) + ["-lm"]
                _run_cc(cmd)
                return out_path
            except CodegenError:
                raise
            except Exception:
                pass  # cache trouble falls back to the direct compile
        cmd = [cc, "-O3" if release else "-O2", "-std=c11", "-Wall", "-Wextra", "-Wno-unused-parameter",
               "-Wno-unused-variable", src_path, "-o", out_path]
        if threaded:
            cmd.append("-pthread")
        cmd += list(link_args) + ["-lm"]
    elif target == "wasi":
        if threaded:
            raise CodegenError("E095: threaded par not supported on wasm32-wasi")
        if link_args:
            raise CodegenError("E095: --link-obj/--link are native-only (not supported for --wasm)")
        zig = find_zig()
        if not zig:
            raise CodegenError("E300: WASI backend needs `zig` (pip install ziglang)")
        cmd = zig + ["cc", "-target", "wasm32-wasi", "-O3" if release else "-O2", "-Wno-unused-parameter",
                     "-Wno-unused-variable", src_path, "-o", out_path, "-lm"]
    else:
        raise ValueError(target)
    _run_cc(cmd)
    return out_path
