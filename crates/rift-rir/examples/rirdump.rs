//! Dump RIR JSON for a project dir — differential-test driver for
//! M4a parity against Python `rir.lower_program` output.
//! Usage: rirdump <dir>
use rift_core::json::Json;
use rift_core::loader::load_program;

fn main() {
    let dir = std::env::args().nth(1).expect("usage: rirdump <dir>");
    let loaded = load_program(&dir).expect("load_program");
    let checker = &loaded.checker;
    let fns = rift_rir::lower_program(&checker.prog, checker);
    let obj = Json::Object(
        fns.iter()
            .map(|(k, v)| (k.clone(), v.to_json()))
            .collect(),
    );
    println!("{}", obj.dumps(true));
}
