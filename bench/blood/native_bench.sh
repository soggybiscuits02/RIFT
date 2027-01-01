#!/usr/bin/env bash
# Native lanes on ONE machine: Blood 0.0.28 (LLVM, --release) vs
# RIFT 0.5.1 (native --release). Same workloads, same checksums:
#   fib    30 x fib(22)              -> 531330
#   vec    1M push (i%1000) + sum    -> 499500000
#   map20k 20k insert + 20k lookup   -> 199990000
# Emits two compact JSON lines: {"blood_native": {...}} {"rift_native": {...}}
# Usage: native_bench.sh <blood-bin> <rift-bin>   (corpora: $LATCORPUS)
set -uo pipefail
BLOOD="${1:?blood binary path}"
RIFT="${2:?rift binary path}"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
LATCORPUS="${LATCORPUS:-/tmp/latcorpus}"
if [ ! -f "$LATCORPUS/big50k.blood" ]; then
  python3 bench/gen_latency_corpus.py "$LATCORPUS" >/dev/null 2>&1 || true
fi

now_ms() { date +%s%N; }
med() { printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END{if(NR) print a[int((NR+1)/2)]}'; }
trim() { tr -d ' \r\n' < "$1" 2>/dev/null; }
san() { printf '%s' "$1" | tr -d '"\\' | tr '\n' ' ' | head -c 160; }

# time_run <reps> <outfile> <cmd...> -> "<median_ms> <last_rc>"
time_run() {
  local reps=$1 outf=$2; shift 2
  local times="" rc=0 s e i
  : > "$outf"
  for i in $(seq 1 "$reps"); do
    s=$(now_ms); timeout 300 "$@" > "$outf" 2>/dev/null </dev/null; rc=$?
    e=$(now_ms); times="$times $(( (e - s) / 1000000 ))"
  done
  echo "$(med $times) $rc"
}

J=""
jf() { [ -n "$J" ] && J="$J,"; J="$J\"$1\":$2"; }
js() { [ -n "$J" ] && J="$J,"; J="$J\"$1\":\"$2\""; }
jbool() { if [ "$2" = 1 ]; then jf "$1" true; else jf "$1" false; fi; }
err1() { timeout 120 "$@" </dev/null 2>&1 >/dev/null | head -c 160; }

# ---------------- Blood native ----------------
J=""
js version "$(san "$("$BLOOD" --version </dev/null 2>/dev/null | head -1)")"
js clang "$(san "$(clang --version </dev/null 2>/dev/null | head -1)")"

res=$(time_run 1 /tmp/nb_out "$BLOOD" check bench/blood/fib.blood)
jf check_first_ms "${res%% *}"
res=$(time_run 3 /tmp/nb_out "$BLOOD" check bench/blood/fib.blood)
jf check_warm_median_ms "${res%% *}"
if [ "${res##* }" != 0 ]; then js check_error "$(san "$(err1 "$BLOOD" check bench/blood/fib.blood)")"; fi

for spec in big10k big50k; do
  f="$LATCORPUS/$spec.blood"
  if [ -f "$f" ]; then
    res=$(time_run 3 /tmp/nb_out "$BLOOD" check "$f")
    jf ${spec}_check_ms "${res%% *}"
    jf ${spec}_lines "$(wc -l < "$f")"
    if [ "${res##* }" != 0 ]; then js ${spec}_check_error "$(san "$(err1 "$BLOOD" check "$f")")"; fi
  else
    js ${spec}_check_error "corpus missing"
  fi
done

declare -A BWANT=( [fib]=531330 [vec]=499500000 [map20k]=199990000 )
for w in fib vec map20k; do
  src="bench/blood/$w.blood"; want=${BWANT[$w]}; out="/tmp/blood_native_$w"
  s=$(now_ms); timeout 300 "$BLOOD" build --release "$src" -o "$out" >/dev/null 2>&1 </dev/null; rc=$?
  form=file
  if [ $rc -ne 0 ] || [ ! -x "$out" ]; then
    pd=$(mktemp -d)
    (cd "$pd" && timeout 120 "$BLOOD" new app >/dev/null 2>&1 </dev/null) || true
    cp "$src" "$pd/app/src/main.blood" 2>/dev/null || true
    s=$(now_ms)
    (cd "$pd/app" && timeout 300 "$BLOOD" build --release -o "$out" >/dev/null 2>&1 </dev/null); rc=$?
    form=project
  fi
  e=$(now_ms); jf ${w}_build_ms $(( (e - s) / 1000000 )); js ${w}_build_form "$form"
  if [ $rc -eq 0 ] && [ -x "$out" ]; then
    jf ${w}_bin_bytes "$(stat -c%s "$out")"
    res=$(time_run 5 /tmp/nb_out "$out"); jf ${w}_run_ms "${res%% *}"
    if [ "$(trim /tmp/nb_out)" = "$want" ]; then jbool ${w}_run_out_ok 1; else jbool ${w}_run_out_ok 0; fi
  else
    jbool ${w}_run_out_ok 0
    js ${w}_build_error "$(san "$(err1 "$BLOOD" build --release "$src" -o "$out")")"
  fi
  res=$(time_run 3 /tmp/nb_out "$BLOOD" run --release "$src")
  if [ "${res##* }" != 0 ]; then res=$(time_run 3 /tmp/nb_out "$BLOOD" run "$src"); fi
  jf ${w}_run_invoice_ms "${res%% *}"
  if [ "$(trim /tmp/nb_out)" = "$want" ]; then jbool ${w}_invoice_out_ok 1; else jbool ${w}_invoice_out_ok 0; fi
done
echo "{\"blood_native\": {$J}}"

# ---------------- RIFT native ----------------
J=""
js version "$(san "$("$RIFT" --version </dev/null 2>/dev/null | head -1)")"
declare -A RWANT=( [fib]=531330 [vec_sum]=499500000 [map20k]=199990000 )
for w in fib vec_sum map20k; do
  src="bench/$w.rf"; want=${RWANT[$w]}; out="/tmp/rift_native_$w"
  s=$(now_ms); timeout 300 "$RIFT" build --release "$src" -o "$out" >/dev/null 2>&1 </dev/null; rc=$?
  e=$(now_ms); jf ${w}_build_ms $(( (e - s) / 1000000 ))
  if [ $rc -eq 0 ] && [ -x "$out" ]; then
    jf ${w}_bin_bytes "$(stat -c%s "$out")"
    res=$(time_run 5 /tmp/nb_out "$out"); jf ${w}_run_ms "${res%% *}"
    if [ "$(trim /tmp/nb_out)" = "$want" ]; then jbool ${w}_run_out_ok 1; else jbool ${w}_run_out_ok 0; fi
  else
    jbool ${w}_run_out_ok 0
    js ${w}_build_error "$(san "$(err1 "$RIFT" build --release "$src" -o "$out")")"
  fi
done
s=$(now_ms); timeout 300 "$RIFT" build --release examples/hello.rf -o /tmp/rift_hello >/dev/null 2>&1 </dev/null; rc=$?
e=$(now_ms); jf hello_build_ms $(( (e - s) / 1000000 ))
if [ $rc -eq 0 ] && [ -x /tmp/rift_hello ]; then jf hello_bytes "$(stat -c%s /tmp/rift_hello)"; fi
echo "{\"rift_native\": {$J}}"
