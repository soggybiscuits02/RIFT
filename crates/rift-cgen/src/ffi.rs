//! `_ty_spec`, `_ffi_ctype`, `_ffi_unmarshal`, `_ffi_marshal_return`
//! — direct ports operating on `rift_core::types::Ty` (the checker
//! type tuples of the Python emitter map 1:1 onto the variants).

use rift_core::types::Ty;

use crate::c_str;

/// `cgen._ty_spec`
pub fn ty_spec(ty: &Ty) -> String {
    match ty {
        Ty::Int(..) => "int".to_string(),
        Ty::Float(_) => "float".to_string(),
        Ty::Bool => "bool".to_string(),
        Ty::Str => "str".to_string(),
        Ty::Bytes => "str".to_string(),
        Ty::List(b) => format!("[{}]", ty_spec(b)),
        Ty::VecT(b, _) => format!("[{}]", ty_spec(b)),
        Ty::Opt(b) => ty_spec(b),
        Ty::Enum(..) => "enum".to_string(),
        Ty::Struct(name) => name.clone(),
        Ty::Refined(base, ..) => ty_spec(base),
        _ => String::new(),
    }
}

/// `cgen._ffi_ctype`
pub fn ffi_ctype(ty: &Ty) -> String {
    match ty {
        Ty::Opt(b) => ffi_ctype(b),
        Ty::Int(signed, bits) => {
            let t = match (*signed, *bits) {
                (true, 64) => "int64_t",
                (false, 64) => "uint64_t",
                (true, 32) => "int32_t",
                (false, 32) => "uint32_t",
                (true, 16) => "int32_t",
                (false, 16) => "uint32_t",
                (true, 8) => "int32_t",
                (false, 8) => "uint32_t",
                _ => "int64_t",
            };
            t.to_string()
        }
        Ty::Float(bits) => {
            if *bits == 32 {
                "float".to_string()
            } else {
                "double".to_string()
            }
        }
        Ty::Bool => "_Bool".to_string(),
        Ty::Str => "const char*".to_string(),
        Ty::Ptr => "void*".to_string(),
        Ty::Void => "void".to_string(),
        _ => "int64_t".to_string(),
    }
}

/// `cgen._ffi_unmarshal`: Val* a<i> -> C local c<i>.
pub fn ffi_unmarshal(i: usize, ty: &Ty, sym: &str) -> Vec<String> {
    let v = format!("a{}", i);
    let c = format!("c{}", i);
    let pre = format!(
        "    if (!{v}) trap_now(\"E153\", \"ffi argument is None\", {sym});"
    );
    match ty {
        Ty::Opt(inner) => {
            if let Ty::Ptr = **inner {
                return vec![
                    pre,
                    format!(
                        "    void *{c} = ({v}->tag == T_NONE) ? NULL : ({v}->tag == T_PTR ? {v}->user : (trap_now(\"E153\", \"ffi Ptr? argument is not a Ptr\", {sym}), NULL));"
                    ),
                ];
            }
            // unreachable (checker rejects)
            vec![pre, format!("    {} = {}->i;", c, v)]
        }
        Ty::Int(signed, bits) => {
            let ct = ffi_ctype(ty);
            if *bits == 32 && *signed {
                return vec![
                    format!(
                        "    if (!{v} || {v}->tag != T_INT || {v}->i < INT32_MIN || {v}->i > INT32_MAX) trap_now(\"E152\", \"ffi i32 argument out of range\", {sym});"
                    ),
                    format!("    {ct} {c} = ({ct}){v}->i;"),
                ];
            }
            if *bits == 32 {
                return vec![
                    format!(
                        "    if (!{v} || {v}->tag != T_INT || {v}->i < 0 || {v}->i > 4294967295LL) trap_now(\"E152\", \"ffi u32 argument out of range\", {sym});"
                    ),
                    format!("    {ct} {c} = ({ct}){v}->i;"),
                ];
            }
            vec![pre, format!("    {ct} {c} = ({ct}){v}->i;")]
        }
        Ty::Float(_) => {
            let ct = ffi_ctype(ty);
            vec![pre, format!("    {ct} {c} = ({ct})({v}->tag == T_FLOAT ? {v}->f : (double){v}->i);")]
        }
        Ty::Bool => vec![pre, format!("    _Bool {c} = {v}->i != 0;")],
        Ty::Str => vec![
            format!(
                "    if (!{v} || {v}->tag != T_STR) trap_now(\"E153\", \"ffi str argument is not a string\", {sym});"
            ),
            format!(
                "    if (strlen({v}->s) != (size_t){v}->len) trap_now(\"E153\", \"ffi str argument contains interior NUL\", {sym});"
            ),
            format!("    const char *{c} = {v}->s;"),
        ],
        Ty::Ptr => vec![
            format!(
                "    if (!{v} || {v}->tag != T_PTR) trap_now(\"E153\", \"ffi Ptr argument is not a Ptr\", {sym});"
            ),
            format!("    void *{c} = {v}->user;"),
        ],
        _ => vec![pre, format!("    int64_t {c} = {v}->i;")],
    }
}

/// `cgen._ffi_marshal_return`
pub fn ffi_marshal_return(ty: &Ty, sym: &str) -> String {
    match ty {
        Ty::Opt(inner) => match **inner {
            Ty::Str => "    return __r ? mk_str(__r) : mk_none();".to_string(),
            Ty::Ptr => "    return __r ? mk_ptr(__r) : mk_none();".to_string(),
            _ => "    return mk_none();".to_string(),
        },
        Ty::Int(signed, bits) => {
            if *bits == 64 && !*signed {
                "    return mk_int((int64_t)(uint64_t)__r);".to_string()
            } else {
                "    return mk_int((int64_t)__r);".to_string()
            }
        }
        Ty::Float(_) => "    return mk_float((double)__r);".to_string(),
        Ty::Bool => "    return mk_bool(__r ? 1 : 0);".to_string(),
        Ty::Str => format!(
            "    if (!__r) trap_now(\"E153\", \"ffi returned NULL for str\", {sym});\n    return mk_str(__r);"
        ),
        Ty::Ptr => format!(
            "    if (!__r) trap_now(\"E153\", \"ffi returned NULL for Ptr\", {sym});\n    return mk_ptr(__r);"
        ),
        _ => "    return mk_none();".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs() {
        assert_eq!(ty_spec(&Ty::Int(true, 32)), "int");
        assert_eq!(ty_spec(&Ty::List(Box::new(Ty::Str))), "[str]");
        assert_eq!(ty_spec(&Ty::Struct("User".into())), "User");
        assert_eq!(ffi_ctype(&Ty::Int(false, 64)), "uint64_t");
        assert_eq!(ffi_ctype(&Ty::Float(32)), "float");
        assert_eq!(ffi_ctype(&Ty::Ptr), "void*");
        let _ = c_str("x");
    }
}
