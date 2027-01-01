// Blood vs RIFT head-to-head on the bench/ workloads.
//
//   cd bench/blood && npm install && node blood_vs_rift.mjs
//
// Uses @sigmasd/blood-wasm: the real Blood v0.0.28 compiler/checker
// compiled to WebAssembly (unofficial community build; programs are
// interpreted). The native `blood` binary compiles to LLVM -O3 — see
// ../BLOOD.md for the install commands and why the native binary was
// not reachable from the sandbox this was run in.
//
// Checks fib.blood and vec_sum.blood with the Blood checker (the same
// diagnostics `blood check` prints), probes the typed-effects wiring
// rejection, then times the two workloads the same way bench.py times
// the RIFT interpreter: warmup runs discarded, median of the rest.
import { load } from "@sigmasd/blood-wasm/direct";
import { readFileSync } from "node:fs";

const here = new URL(".", import.meta.url);
const src = (name) => readFileSync(new URL(name, here), "utf8");
const median = (xs) => xs.sort((a, b) => a - b)[Math.floor(xs.length / 2)];

let failures = 0;
const expect = (cond, label) => {
  console.log(`${cond ? "PASS" : "FAIL"}  ${label}`);
  if (!cond) failures++;
};

const t_load = performance.now();
const blood = await load();
const load_ms = performance.now() - t_load;
console.log(`blood-wasm load: ${load_ms.toFixed(0)} ms, holds ${Math.round(blood.memory / 1048576)} MiB`);

// --- 1. Full-program checks with the Blood checker -------------------
for (const name of ["fib.blood", "vec_sum.blood"]) {
  const report = await blood.check({ "src/main.blood": src(name) });
  expect(report.ok, `blood check ${name}`);
  if (!report.ok) console.log(report.text);
}

// --- 2. Typed effects: calling a service without declaring it --------
const noNeeds = `namespace app

pub fn main() -> u8 {
  std.sys.Stdio.write_out("hi\\n")??
  0
}`;
const bad = await blood.check({ "src/main.blood": noNeeds });
expect(!bad.ok && bad.text.includes("service_wiring"), "undeclared Stdio service rejected");
console.log(bad.text.split("\n")[0]);

// --- 3. Timed workloads (identical work to bench/fib.rf, vec_sum.rf) -
const ev = (s) => blood.evaluate(s);
await ev(`fn fib(n: u64) -> u64 {
  if n < 2 { return n }
  fib(n - 1) + fib(n - 2)
}`);
await ev(`fn fibbench() -> u64 {
  let s: u64 = 0
  for i in 0..30 { s += fib(22) }
  s
}`);
await ev(`fn vecsum(n: u64) -> i64 {
  let xs: Vec<i64> = Vec.new()
  for i in 0..n { xs.push((i % 1000).to_i64()) }
  let s: i64 = 0
  for x in xs.view_of() { s += x }
  s
}`);

async function bench(label, expr, want, reps) {
  await ev(expr); // warmup (discarded)
  const times = [];
  let got = null;
  for (let i = 0; i < reps; i++) {
    const t0 = performance.now();
    const r = await ev(expr);
    times.push(performance.now() - t0);
    got = r.text;
    if (r.kind !== "value") console.log("  unexpected reply:", JSON.stringify(r));
  }
  expect(got === want, `${label} output (${got})`);
  console.log(`${label}: median ${median(times).toFixed(1)} ms  runs=${times.map((t) => Math.round(t)).join(",")}`);
  return median(times);
}

const fib_ms = await bench("blood fib 30xfib(22)", "fibbench()", "531330", 7);
const vec_ms = await bench("blood vec_sum 1M", "vecsum(1000000)", "499500000", 5);
console.log(`RESULT fib=${fib_ms.toFixed(1)}ms vec=${vec_ms.toFixed(1)}ms load=${load_ms.toFixed(0)}ms`);
process.exit(failures ? 1 : 0);
