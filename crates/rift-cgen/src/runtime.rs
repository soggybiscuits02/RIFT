//! C runtime blobs, byte-identical to `RUNTIME_C` /
//! `RUNTIME_THREAD_C` in `src/rift/cgen.py` (extracted verbatim;
//! regeneration: `from rift.cgen import RUNTIME_C, RUNTIME_THREAD_C`).

pub const RUNTIME_C: &str = include_str!("runtime_c.txt");
pub const RUNTIME_THREAD_C: &str = include_str!("runtime_thread_c.txt");

/// v0.5 std-battery C sections (Rust-only feature; emitted by
/// codegen ONLY when the program uses the battery, so v0.4
/// programs' emitted C stays byte-identical to the Python emitter).
pub const RUNTIME_PROC_C: &str = include_str!("runtime_proc_c.txt");
pub const RUNTIME_REGEX_C: &str = include_str!("runtime_regex_c.txt");
pub const RUNTIME_DB_C: &str = include_str!("runtime_db_c.txt");

/// Unboxed scalar-list C section (Rust-only cgen divergence,
/// docs/spec.md sec.11): emitted ONLY when a scalar-path function uses
/// an unboxed `~[T]` kind, so boxed programs' emitted C stays
/// byte-identical to the Python emitter.
pub const RUNTIME_UL_C: &str = include_str!("runtime_ul_c.txt");

pub const THREAD_GLOBALS: &str = "static _Thread_local long long fuel_remaining = -1;\nstatic _Thread_local long long mem_used = 0;\nstatic _Thread_local long long mem_limit = -1;\nstatic _Thread_local int call_depth = 0;\nstatic _Thread_local const char *trap_code = \"\", *trap_msg = \"\", *trap_sym = \"\";\nstatic _Thread_local int trap_fallible = 0;\nstatic _Thread_local RiftChunk *rift_chunk = NULL;\nstatic _Thread_local int tp_is_worker = 0;\nstatic _Thread_local const char *tp_code = \"\", *tp_msg = \"\", *tp_sym = \"\";\nstatic _Thread_local void *tp_hdr = NULL;\nstatic void (*tp_on_worker_trap)(void) = NULL;";

pub const PLAIN_GLOBALS: &str = "static long long fuel_remaining = -1;\nstatic long long mem_used = 0;\nstatic long long mem_limit = -1;\nstatic int call_depth = 0;\nstatic const char *trap_code = \"\", *trap_msg = \"\", *trap_sym = \"\";\nstatic int trap_fallible = 0;\nstatic RiftChunk *rift_chunk = NULL;\nstatic int tp_is_worker = 0;\nstatic const char *tp_code = \"\", *tp_msg = \"\", *tp_sym = \"\";\nstatic void *tp_hdr = NULL;\nstatic void (*tp_on_worker_trap)(void) = NULL;";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globals_swap_shapes() {
        assert!(RUNTIME_C.contains(THREAD_GLOBALS));
        assert!(!RUNTIME_C.contains(PLAIN_GLOBALS));
        assert!(RUNTIME_THREAD_C.contains("__RUNTIME_BASE__"));
        let plain = RUNTIME_C.replace(THREAD_GLOBALS, PLAIN_GLOBALS);
        assert!(plain.contains(PLAIN_GLOBALS));
        assert!(!plain.contains(THREAD_GLOBALS));
    }
}
