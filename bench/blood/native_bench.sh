#!/usr/bin/env bash
# Native lanes on ONE machine: Blood 0.0.28 (LLVM, --release) vs
# RIFT 0.5.1 (native --release). Same workloads, same checksums:
#   fib    30 x fib(22)              -> 531330
#   vec    1M push (i%1000) + sum    -> 499500000
#   map20k 20k insert + 20k lookup   -> 199990000
# Emits two compact JSON lines: {"blood_native": {...}} {"rift_native": {...}}
# Usage: native_bench.sh <blood-bin> <rift-bin>   (corpora: $LATCORPUS)
#
# Blood 0.0.28 invocation notes (learned from run 53105447988):
# - `blood check <file>` outside a workspace errors ("no Blood
#   workspace or package found") -> check lanes run inside a
#   scaffolded project (`blood new app`), first run = cold store,
#   median of next 3 = warm-store/incremental.
# - `blood build --release <file>` rejects file paths there ->
#   project form with find-discovered main.blood/package.blood.
# - `blood run --release <file.blood>` works in file form.
# - First-ever build pays ~3.4s toolchain-store init; an untimed
#   warm-up build absorbs it so per-workload builds are comparable.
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
# time_run_in <dir> <reps> <outfile> <cmd...> -> "<median_ms> <last_rc>"
time_run_in() {
  local dir=$1 reps=$2 outf=$3; shift 3
  local times="" rc=0 s e i
  : > "$outf"
  for i in $(seq 1 "$reps"); do
    s=$(now_ms); (cd "$dir" && timeout 300 "$@" > "$outf" 2>/dev/null </dev/null); rc=$?
    e=$(now_ms); times="$times $(( (e - s) / 1000000 ))"
  done
  echo "$(med $times) $rc"
}

J=""
jf() { [ -n "$J" ] && J="$J,"; J="$J\"$1\":$2"; }
js() { [ -n "$J" ] && J="$J,"; J="$J\"$1\":\"$2\""; }
jbool() { if [ "$2" = 1 ]; then jf "$1" true; else jf "$1" false; fi; }
err1() { timeout 120 "$@" </dev/null 2>&1 >/dev/null | head -c 160; }
err1_in() { local d=$1; shift; (cd "$d" && timeout 120 "$@" </dev/null 2>&1 >/dev/null | head -c 160); }

scaffold() { # $1=parent -> echoes project root (dir holding package.blood)
  local pd=$1 pkg
  mkdir -p "$pd"
  (cd "$pd" && timeout 120 "$BLOOD" new app >/dev/null 2>&1 </dev/null) || true
  pkg=$(find "$pd" -name package.blood 2>/dev/null | head -1)
  [ -n "$pkg" ] && dirname "$pkg"
}
main_of() { find "$1" -name main.blood 2>/dev/null | head -1; }

# ---------------- Blood native ----------------
J=""
js version "$(san "$("$BLOOD" --version </dev/null 2>/dev/null | head -1)")"
js clang "$(san "$(clang --version </dev/null 2>/dev/null | head -1)")"

# Untimed warm-up build (absorbs first-build toolchain store init).
WPD=$(mktemp -d); WROOT=$(scaffold "$WPD"); WMAIN=$(main_of "$WROOT")
if [ -n "$WMAIN" ]; then
  cp bench/blood/fib.blood "$WMAIN" 2>/dev/null || true
  (cd "$WROOT" && timeout 600 "$BLOOD" build --release -o /tmp/blood_warm >/dev/null 2>&1 </dev/null) || true
fi

# Check lanes inside a scaffolded project (0.0.28 needs a workspace).
CPD=$(mktemp -d); CPROOT=$(scaffold "$CPD"); CMAIN=$(main_of "$CPROOT")
check_lane() { # $1=prefix $2=srcfile
  local pre=$1 src=$2 res first_ms first_rc
  if [ -z "$CMAIN" ] || ! cp "$src" "$CMAIN" 2>/dev/null; then
    js ${pre}_check_error "project scaffold/cp failed"; return
  fi
  res=$(time_run_in "$CPROOT" 1 /tmp/nb_out "$BLOOD" check); first_ms=${res%% *}; first_rc=${res##* }
  if [ "$first_rc" != 0 ]; then
    local rel
    rel=$(python3 -c "import os,sys;print(os.path.relpath(sys.argv[1],sys.argv[2]))" "$CMAIN" "$CPROOT" 2>/dev/null)
    res=$(time_run_in "$CPROOT" 1 /tmp/nb_out "$BLOOD" check "$rel"); first_ms=${res%% *}; first_rc=${res##* }
    if [ "$first_rc" = 0 ]; then CHECKFORM="project-path"; fi
  fi
  if [ "$first_rc" != 0 ]; then
    js ${pre}_check_error "$(san "$(err1_in "$CPROOT" "$BLOOD" check)")"; return
  fi
  jf ${pre}_check_first_ms "$first_ms"
  res=$(time_run_in "$CPROOT" 3 /tmp/nb_out "$BLOOD" check)
  jf ${pre}_check_warm_ms "${res%% *}"
  if [ "${res##* }" != 0 ]; then js ${pre}_check_error "$(san "$(err1_in "$CPROOT" "$BLOOD" check)")"; fi
}
CHECKFORM="project"
check_lane fib bench/blood/fib.blood
for spec in big10k big50k; do
  f="$LATCORPUS/$spec.blood"
  if [ -f "$f" ]; then
    jf ${spec}_lines "$(wc -l < "$f")"
    check_lane "$spec" "$f"
  else
    js ${spec}_check_error "corpus missing"
  fi
done

declare -A BWANT=( [fib]=531330 [vec]=499500000 [map20k]=199990000 )
declare -A BSRC=( [fib]=fib [vec]=vec_sum [map20k]=map20k )
for w in fib vec map20k; do
  src="bench/blood/${BSRC[$w]}.blood"; want=${BWANT[$w]}; out="/tmp/blood_native_$w"
  # blood run invoice (compile+run; warm cache after warm-up build)
  res=$(time_run 3 /tmp/nb_out "$BLOOD" run --release "$src")
  if [ "${res##* }" != 0 ]; then res=$(time_run 3 /tmp/nb_out "$BLOOD" run "$src"); fi
  jf ${w}_run_invoice_ms "${res%% *}"
  if [ "$(trim /tmp/nb_out)" = "$want" ]; then
    jbool ${w}_invoice_out_ok 1
  else
    jbool ${w}_invoice_out_ok 0
    js ${w}_invoice_out "$(san "$(trim /tmp/nb_out | head -c 60)")"
    if [ "${res##* }" != 0 ]; then js ${w}_invoice_error "$(san "$(err1 "$BLOOD" run --release "$src")")"; fi
  fi
  # build: file form first, project form (find-discovered) fallback
  s=$(now_ms); timeout 300 "$BLOOD" build --release "$src" -o "$out" >/dev/null 2>&1 </dev/null; rc=$?
  bform=file
  if [ $rc -ne 0 ] || [ ! -x "$out" ]; then
    pd=$(mktemp -d); proot=$(scaffold "$pd"); pmain=$(main_of "$proot")
    if [ -n "$pmain" ] && cp "$src" "$pmain" 2>/dev/null; then
      s=$(now_ms)
      (cd "$proot" && timeout 300 "$BLOOD" build --release -o "$out" >/dev/null 2>&1 </dev/null); rc=$?
      bform=project
    else
      rc=1; bform=scaffold-failed
    fi
  fi
  e=$(now_ms); jf ${w}_build_ms $(( (e - s) / 1000000 )); js ${w}_build_form "$bform"
  if [ $rc -eq 0 ] && [ -x "$out" ]; then
    jf ${w}_bin_bytes "$(stat -c%s "$out")"
    res=$(time_run 5 /tmp/nb_out "$out"); jf ${w}_run_ms "${res%% *}"
    if [ "$(trim /tmp/nb_out)" = "$want" ]; then
      jbool ${w}_run_out_ok 1
    else
      jbool ${w}_run_out_ok 0
      js ${w}_run_out "$(san "$(trim /tmp/nb_out | head -c 60)")"
    fi
  else
    jbool ${w}_run_out_ok 0
    js ${w}_build_error "$(san "$(err1 "$BLOOD" build --release "$src" -o "$out")")"
  fi
done
js check_form "$CHECKFORM"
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
