//! riftd — RIFT daemon + dev-mcp stdio server. Thin binary over
//! the riftd library (see src/server.rs).

fn main() {
    std::process::exit(riftd::server::real_main());
}
