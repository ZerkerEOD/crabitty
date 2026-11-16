#!/usr/bin/env bash
# Runs every vt-core fuzz target (crates/vt-core/fuzz) for a CPU-time budget,
# all targets at once, splitting the cores between them. Any crash, OOM or
# timeout is minimised and copied into crates/vt-core/fuzz/regressions/<target>/,
# and the script exits non-zero. Commit those files: the stable replay test
# (`cargo test` in crates/vt-core/fuzz/harness) then checks them in every CI run.
#
# Usage: scripts/fuzz.sh [options]
#   --cpu-seconds N   CPU seconds per target (default 14400 = 4 CPU-hours, the
#                     Phase 1 exit requirement; spec section 13 asks for 24 h
#                     on the exit candidate: --cpu-seconds 86400)
#   --jobs J          cores to use in total (default: nproc)
#   --targets "a b"   subset of targets (default: all)
#   --no-build        reuse the existing fuzz build
#   --max-len N       libFuzzer -max_len (default: libFuzzer's choice)
#   --sanitizer S     none (default) or address. vt-core and the harness
#                     forbid unsafe code, so AddressSanitizer can only find
#                     bugs in std or libFuzzer itself; it costs 2-4x the
#                     executions. Overflow and debug assertions stay on
#                     either way (cargo-fuzz builds with -Cdebug-assertions).
#
# Each target gets W = max(1, J / number_of_targets) workers (libFuzzer -fork=W)
# and runs for ceil(N / W) wall-clock seconds, so it receives about N CPU
# seconds. Example: 8 targets, 16 cores, 4 CPU-hours each = 2 h wall.
#
# Toolchain: cargo-fuzz needs nightly-only flags (-Zsanitizer). If the
# installed nightly is older than the workspace rust-version, the pinned
# toolchain from rust-toolchain.toml is used with RUSTC_BOOTSTRAP=1, which
# enables those flags on a release compiler. Override with FUZZ_TOOLCHAIN=<name>.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FUZZ="$ROOT/crates/vt-core/fuzz"
ALL_TARGETS="parser split terminal osc grid_ops reflow restore input graphics"
STREAM_TARGETS=" parser split terminal osc "

cpu_seconds=14400
jobs="$(nproc)"
targets="$ALL_TARGETS"
build=1
max_len=""
sanitizer="none"

while [ $# -gt 0 ]; do
  case "$1" in
    --cpu-seconds) cpu_seconds="$2"; shift 2 ;;
    --jobs) jobs="$2"; shift 2 ;;
    --targets) targets="$2"; shift 2 ;;
    --no-build) build=0; shift ;;
    --max-len) max_len="$2"; shift 2 ;;
    --sanitizer) sanitizer="$2"; shift 2 ;;
    -h|--help) sed -n '2,33p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

export PATH="$HOME/.cargo/bin:$PATH"

# --- toolchain -------------------------------------------------------------
minor() { sed -E 's/^[^0-9]*1\.([0-9]+).*/\1/'; }
required="$(grep -E '^rust-version' "$ROOT/Cargo.toml" | head -1 | minor)"
toolchain_args=()
if [ -n "${FUZZ_TOOLCHAIN:-}" ]; then
  toolchain_args=("+$FUZZ_TOOLCHAIN")
elif nightly="$(rustc +nightly --version 2>/dev/null)" && [ "$(echo "$nightly" | minor)" -ge "$required" ]; then
  toolchain_args=("+nightly")
else
  echo "note: nightly (${nightly:-absent}) is older than rust-version 1.$required;" \
       "using the pinned toolchain with RUSTC_BOOTSTRAP=1" >&2
  export RUSTC_BOOTSTRAP=1
fi

host="$(rustc ${toolchain_args[@]+"${toolchain_args[@]}"} -vV | sed -n 's/^host: //p')"
bin_dir="$FUZZ/target/$host/release"

if [ "$build" = 1 ]; then
  (cd "$ROOT/crates/vt-core" && cargo ${toolchain_args[@]+"${toolchain_args[@]}"} fuzz build --sanitizer "$sanitizer")
fi

# --- run -------------------------------------------------------------------
read -r -a target_list <<< "$targets"
n_targets="${#target_list[@]}"
workers=$(( jobs / n_targets )); [ "$workers" -ge 1 ] || workers=1
wall=$(( (cpu_seconds + workers - 1) / workers ))
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
logs="$FUZZ/logs/$stamp"
mkdir -p "$logs"

echo "fuzz: ${n_targets} targets, ${workers} worker(s) each, ${wall}s wall, ~${cpu_seconds} CPU-s per target"
echo "logs: $logs"

pids=()
for t in "${target_list[@]}"; do
  [ -x "$bin_dir/$t" ] || { echo "no fuzz binary for target '$t'" >&2; exit 2; }
  mkdir -p "$FUZZ/corpus/$t" "$FUZZ/artifacts/$stamp/$t" "$FUZZ/regressions/$t"
  args=("$FUZZ/corpus/$t" "$FUZZ/seeds/$t"
        "-max_total_time=$wall" "-timeout=20" "-rss_limit_mb=4096"
        "-artifact_prefix=$FUZZ/artifacts/$stamp/$t/" "-print_final_stats=1")
  case "$STREAM_TARGETS" in *" $t "*) args+=("-dict=$FUZZ/vt.dict") ;; esac
  [ -n "$max_len" ] && args+=("-max_len=$max_len")
  if [ "$workers" -gt 1 ]; then
    args+=("-fork=$workers" "-ignore_crashes=1" "-ignore_ooms=1" "-ignore_timeouts=1")
  fi
  (cd "$logs" && "$bin_dir/$t" "${args[@]}" > "$logs/$t.log" 2>&1) &
  pids+=($!)
done
for p in "${pids[@]}"; do wait "$p" || true; done

# --- collect -----------------------------------------------------------------
failed=0
printf '\n%-10s %12s %10s %s\n' target execs execs/s result
for t in "${target_list[@]}"; do
  log="$logs/$t.log"
  execs="$(sed -n 's/^stat::number_of_executed_units: *//p' "$log" | tail -1)"
  rate="$(sed -n 's/^stat::average_exec_per_sec: *//p' "$log" | tail -1)"
  if [ -z "$rate" ]; then
    # Fork mode: take the last progress line.
    line="$(grep -E '^#[0-9]+:.*exec/s' "$log" | tail -1 || true)"
    execs="$(echo "$line" | sed -E 's/^#([0-9]+):.*/\1/')"
    # Its exec/s field is per job and drops at shutdown; use the total rate.
    [ -n "$execs" ] && rate="$(( execs / wall ))"
  fi
  # Minimise at most MAX_MINIMIZE inputs per target (fork mode can record
  # many variants of one bug); identical minimised inputs are stored once.
  found=0; kept=0
  for a in "$FUZZ/artifacts/$stamp/$t"/crash-* "$FUZZ/artifacts/$stamp/$t"/oom-* \
           "$FUZZ/artifacts/$stamp/$t"/timeout-* "$FUZZ/artifacts/$stamp/$t"/leak-*; do
    [ -f "$a" ] || continue
    found=$((found + 1))
    [ "$found" -le "${MAX_MINIMIZE:-5}" ] || continue
    name="$(basename "$a")"; kind="${name%%-*}"
    tmp="$logs/$t.$name.min"
    if ! "$bin_dir/$t" -minimize_crash=1 -max_total_time="${MINIMIZE_SECONDS:-30}" -timeout=20 \
         -exact_artifact_path="$tmp" "$a" > "$logs/$t.$name.minimize.log" 2>&1 \
       || [ ! -s "$tmp" ]; then
      cp "$a" "$tmp"
    fi
    out="$FUZZ/regressions/$t/$kind-$(sha1sum "$tmp" | cut -c1-16)"
    if [ ! -e "$out" ]; then
      mv "$tmp" "$out"; kept=$((kept + 1))
      echo "  $t: $name -> ${out#"$ROOT"/}" >&2
    else
      rm -f "$tmp"
    fi
  done
  result="clean"
  if [ "$found" -gt 0 ]; then result="$found failing input(s)"; failed=1; fi
  printf '%-10s %12s %10s %s\n' "$t" "${execs:-?}" "${rate:-?}" "$result"
done

if [ "$failed" = 1 ]; then
  echo
  echo "FAILED: inputs were copied to crates/vt-core/fuzz/regressions/; reproduce with"
  echo "  cargo test --manifest-path crates/vt-core/fuzz/harness/Cargo.toml"
  exit 1
fi
echo "all targets clean"
