// Blood agent-loop lane: edit -> check cycle (blood-wasm check) plus an
// evaluate test-call lane. Mirrors bench/comparisons/agentloop_bench.py's protocol:
// alternate a broken variant (`n < 2` -> `n <= 2`, check-clean) and the
// fixed variant, timing each check. RSS recorded at each stage.
//   cd bench/blood && npm install && node agentloop.mjs [cycles]
import { load } from "@sigmasd/blood-wasm/direct";
import { existsSync, readFileSync, writeFileSync } from "node:fs";

const CYCLES = Number(process.argv[2] || 25);
const rss = () => Math.round(process.memoryUsage().rss / 1048576);
const med = (xs) => xs.sort((a, b) => a - b)[Math.floor(xs.length / 2)];

const t0 = performance.now();
const blood = await load();
const rss_after_load = rss();
const load_ms = Math.round(performance.now() - t0);

const fib = (op) => `namespace app

fn fib(n: u64) -> u64 {
  if n ${op} 2 { return n }
  fib(n - 1) + fib(n - 2)
}
`;
async function timedCheck(src) {
  const t = performance.now();
  const r = await blood.check({ "src/main.blood": src });
  return { ms: performance.now() - t, ok: r.ok };
}

const phases = { check_broken: [], check_fixed: [] };
let sane = true;
for (let i = 0; i < CYCLES; i++) {
  const b = await timedCheck(fib("<="));
  phases.check_broken.push(b.ms); sane &&= b.ok;
  const f = await timedCheck(fib("<"));
  phases.check_fixed.push(f.ms); sane &&= f.ok;
}
const rss_after_cycles = rss();

// evaluate-only test lane: define fib once, call a test fn per cycle
// (no edit involved — measures the evaluate call itself).
const ev = (s) => blood.evaluate(s);
await ev(`fn fib(n: u64) -> u64 {
  if n < 2 { return n }
  fib(n - 1) + fib(n - 2)
}`);
await ev(`fn t_fib10() -> u64 { if fib(10) == 55 { 1 } else { 0 } }`);
const eval_runs = [];
for (let i = 0; i < CYCLES; i++) {
  const t = performance.now();
  const r = await ev("t_fib10()");
  eval_runs.push(performance.now() - t);
  sane &&= r.text === "1";
}
const rss_after_eval = rss();

// RAM under a large check (if the generated corpus is present)
let big_check = null;
const big_path = "/tmp/latcorpus/big50k.blood";
if (existsSync(big_path)) {
  const src = readFileSync(big_path, "utf8");
  const t = performance.now();
  const r = await blood.check({ "src/main.blood": src });
  big_check = { ok: r.ok, ms: Math.round(performance.now() - t), rss_mib_after: rss() };
}

const cycle = phases.check_broken.map((v, i) => v + phases.check_fixed[i]);
const out = {
  cycles: CYCLES,
  blood_wasm_load: { ms: load_ms, rss_mib: rss_after_load, wasm_memory_mib: Math.round(blood.memory / 1048576) },
  check_cycle: {
    check_broken_median_ms: +med([...phases.check_broken]).toFixed(2),
    check_fixed_median_ms: +med([...phases.check_fixed]).toFixed(2),
    cycle_median_ms: +med(cycle).toFixed(2),
    cycle_total_ms: +cycle.reduce((a, b) => a + b, 0).toFixed(1),
    runs_ms: cycle.map((x) => +x.toFixed(1)),
  },
  evaluate_test_call: { median_ms: +med(eval_runs).toFixed(2), runs_ms: eval_runs.map((x) => +x.toFixed(1)) },
  rss_mib: { after_cycles: rss_after_cycles, after_eval: rss_after_eval },
  big50k_check: big_check,
  sanity_ok: sane,
};
console.log(JSON.stringify(out, null, 2));
writeFileSync("/tmp/blood_agentloop.json", JSON.stringify(out, null, 2));
