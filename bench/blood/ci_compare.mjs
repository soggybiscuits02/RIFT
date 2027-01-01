// Same-runner Blood comparison for CI (rust job): prints ONE line
//   {"blood_compare": {...}}
// with medians for: wasm load, repeated small check, alternating-edit
// check cycle, VM fib/vec workloads, stdlib Map workload, RSS.
// The CI step harvests that line into check annotations so the
// published receipts can compare RIFT-binary and Blood-wasm numbers
// measured on the SAME runner in the SAME run (fair same-host rows).
//   cd bench/blood && npm install && node ci_compare.mjs
import { load } from "@sigmasd/blood-wasm/direct";
import { existsSync, readFileSync } from "node:fs";

const here = new URL(".", import.meta.url);
const src = (name) => readFileSync(new URL(name, here), "utf8");
const median = (xs) => xs.sort((a, b) => a - b)[Math.floor(xs.length / 2)];
const rnd = (x) => +x.toFixed(2);
const mib = () => Math.round(process.memoryUsage().rss / 1048576);

const t0 = performance.now();
const blood = await load();
const out = { load_ms: Math.round(performance.now() - t0), rss_mib_load: mib() };
const ev = (s) => blood.evaluate(s);

// --- warm repeated small check (identical source, incremental store)
const fibSrc = src("fib.blood");
const chk = [];
for (let i = 0; i < 9; i++) {
  const t = performance.now();
  const r = await blood.check({ "src/main.blood": fibSrc });
  chk.push(performance.now() - t);
  if (!r.ok) out.check_error = String(r.text).split("\n")[0];
}
out.check_same_median_ms = rnd(median(chk));

// --- alternating-edit cycle (mirrors agentloop.mjs broken/fixed)
const fib = (op) => `namespace app

fn fib(n: u64) -> u64 {
  if n ${op} 2 { return n }
  fib(n - 1) + fib(n - 2)
}
`;
const cyc = [];
let sane = true;
for (let i = 0; i < 9; i++) {
  const tb = performance.now();
  const rb = await blood.check({ "src/main.blood": fib("<=") });
  const mb = performance.now() - tb;
  const tf = performance.now();
  const rf = await blood.check({ "src/main.blood": fib("<") });
  const mf = performance.now() - tf;
  sane &&= rb.ok && rf.ok;
  cyc.push(mb + mf);
}
out.cycle_median_ms = rnd(median(cyc));
out.rss_mib_after_checks = mib();

// --- VM workloads (definitions identical to blood_vs_rift.mjs)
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

async function bench(expr, want, reps) {
  await ev(expr); // warmup, discarded
  const times = [];
  let got = null;
  for (let i = 0; i < reps; i++) {
    const t = performance.now();
    const r = await ev(expr);
    times.push(performance.now() - t);
    got = r.text;
  }
  return { ms: rnd(median(times)), ok: got === want, got };
}

const f = await bench("fibbench()", "531330", 5);
out.fib_ms = f.ms; out.fib_out_ok = f.ok;
const v = await bench("vecsum(1000000)", "499500000", 3);
out.vec_ms = v.ms; out.vec_out_ok = v.ok;

// --- stdlib Map: 20k insert + 20k lookup (same shape as bench/map20k.rf;
//     value = key, checksum 199990000). Blood stdlib spelling verified
//     against wasm 0.0.28: `get` raises NotFound (needs handling), so the
//     probe uses `lookup` -> Option + match.
try {
  await ev(`fn mapbench() -> i64 {
  let m = Map.new()
  let i: i64 = 0
  while i < 20000i64 {
    m.insert(i, i)
    i = i + 1i64
  }
  let s: i64 = 0
  let j: i64 = 0
  while j < 20000i64 {
    match m.lookup(j) {
      std.Option.Some(v) => { s = s + v }
      std.Option.None => {}
    }
    j = j + 1i64
  }
  s
}`);
  const t = performance.now();
  const r = await ev("mapbench()");
  if (r.kind === "value") {
    out.map_ms = rnd(performance.now() - t);
    out.map_out = r.text;
    out.map_out_ok = r.text === "199990000";
  } else {
    out.map_error = JSON.stringify(r).slice(0, 160);
  }
} catch (e) {
  out.map_error = String(e).slice(0, 160);
}

// --- whole-file checks on generated big corpora (warm wasm; corpora
//     written by bench/gen_latency_corpus.py into $LATCORPUS or
//     /tmp/latcorpus — CI generates them before this step). Paired
//     same-runner with the RIFT binary's COLDCHECK notices.
for (const [key, file] of [["big10k", "big10k.blood"], ["big50k", "big50k.blood"]]) {
  try {
    const p = `${process.env.LATCORPUS || "/tmp/latcorpus"}/${file}`;
    if (!existsSync(p)) { out[`${key}_check_error`] = "corpus missing"; continue; }
    const bigSrc = readFileSync(p, "utf8");
    out[`${key}_lines`] = bigSrc.split("\n").length;
    const times = [];
    let bad = null;
    for (let i = 0; i < 3; i++) {
      const t = performance.now();
      const rep = await blood.check({ "src/main.blood": bigSrc });
      times.push(performance.now() - t);
      if (!rep.ok) { bad = String(rep.text).split("\n")[0].slice(0, 140); break; }
    }
    if (bad) out[`${key}_check_error`] = bad;
    else out[`${key}_check_ms`] = rnd(median(times));
  } catch (e) {
    out[`${key}_check_error`] = String(e).slice(0, 140);
  }
}

out.rss_mib_after = mib();
out.sanity_ok = sane && f.ok && v.ok;
console.log(JSON.stringify({ blood_compare: out }));
