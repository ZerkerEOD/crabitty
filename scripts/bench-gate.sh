#!/usr/bin/env bash
# ADR 0117 regression gate for the in-process vt-core numbers (parser and
# terminal throughput, memory_bytes) from crates/vt-core/examples/throughput.rs.
#
#   scripts/bench-gate.sh [BASE_REV] [CANDIDATE_REV] [options]
#     BASE_REV       default: origin/main (or main if there is no remote)
#     CANDIDATE_REV  default: HEAD; the literal WORKTREE measures the working tree
#     --runs N       interleaved runs per side (default 30, ADR 0117: N >= 30)
#     --mib M        stream size per pass (default 256)
#     --out FILE     JSON report (default target/bench-gate/report-<stamp>.json)
#
# Method:
# - Both revisions are exported (git archive) and built into separate target
#   directories. The benchmark harness (examples/throughput.rs and
#   examples/common/) is taken from the candidate for both sides, so only the
#   engine differs.
# - Runs alternate base, candidate, base, candidate ... (one pass of every
#   metric per run), so drift and thermal changes hit both sides alike.
# - A throughput metric FAILS when the candidate median is more than 10% below
#   the base median AND the difference exceeds run-to-run noise: one-sided
#   Mann-Whitney U, p < 0.01 (normal approximation with tie correction). The
#   ADR's rule for throughput is "> 10% alone"; the noise test is added so a
#   noisy machine cannot fail a PR by chance. Memory metrics are deterministic
#   and fail on > 10% growth alone.
# - Machine conditions (power profile, governor, load average, CPU, kernel)
#   are recorded in the output and the report.
#
# REQUIREMENTS: a quiet machine. Close other workloads, keep the power
# profile fixed, plug in a laptop. This gate is NOT meant for shared CI
# runners: their noisy neighbours make throughput medians meaningless. It is
# for the dedicated benchmark machine of ADR 0117 or a developer's idle
# workstation. A warning is printed when the 1-minute load average exceeds 1.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

base=""; cand=""; runs=30; mib=256; out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --runs) runs="$2"; shift 2 ;;
    --mib) mib="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    -h|--help) sed -n '2,32p' "$0"; exit 0 ;;
    -*) echo "unknown option $1" >&2; exit 2 ;;
    *) if [ -z "$base" ]; then base="$1"; elif [ -z "$cand" ]; then cand="$1"; else echo "too many revisions" >&2; exit 2; fi; shift ;;
  esac
done
if [ -z "$base" ]; then
  if git rev-parse -q --verify origin/main >/dev/null; then base=origin/main; else base=main; fi
fi
cand="${cand:-HEAD}"

work="$ROOT/target/bench-gate"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
out="${out:-$work/report-$stamp.json}"
mkdir -p "$work"

# --- machine conditions --------------------------------------------------------
profile="$(powerprofilesctl get 2>/dev/null || echo unknown)"
governors="$(cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor 2>/dev/null | sort | uniq -c | awk '{printf "%s%s x%s", (NR>1?", ":""), $2, $1}')"
governors="${governors:-unknown}"
load_before="$(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || echo unknown)"
cpu="$(sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo 2>/dev/null | head -1)"
kernel="$(uname -sr)"
echo "machine: cpu='${cpu:-unknown}' kernel='$kernel' cores=$(nproc)"
echo "machine: power-profile=$profile governor=[$governors] loadavg=$load_before"
if awk -v l="${load_before%% *}" 'BEGIN{exit !(l+0 > 1.0)}' 2>/dev/null; then
  echo "WARNING: 1-minute load average $load_before > 1: results are likely noisy" >&2
fi

# --- build -----------------------------------------------------------------------
export_tree() { # rev dir
  rm -rf "$2"; mkdir -p "$2"
  if [ "$1" = WORKTREE ]; then
    git ls-files -co --exclude-standard -z | tar --null -T - -cf - | tar -xf - -C "$2"
  else
    git archive "$1" | tar -x -C "$2"
  fi
}
build_side() { # name rev
  local src="$work/src-$1"
  export_tree "$2" "$src"
  mkdir -p "$src/crates/vt-core/examples"
  rm -rf "$src/crates/vt-core/examples/common"
  cp -r "$work/harness/common" "$src/crates/vt-core/examples/common"
  cp "$work/harness/throughput.rs" "$src/crates/vt-core/examples/throughput.rs"
  (cd "$src" && cargo build --quiet --release -p crabitty-vt-core --example throughput \
     --target-dir "$work/target-$1")
  cp "$work/target-$1/release/examples/throughput" "$work/bin-$1"
}
rm -rf "$work/harness"; mkdir -p "$work/harness"
export_tree "$cand" "$work/harness-src"
cp -r "$work/harness-src/crates/vt-core/examples/common" "$work/harness/common"
cp "$work/harness-src/crates/vt-core/examples/throughput.rs" "$work/harness/throughput.rs"
base_sha="$(git rev-parse "$base")"
cand_sha="$( [ "$cand" = WORKTREE ] && echo "WORKTREE($(git rev-parse HEAD))" || git rev-parse "$cand")"
echo "base:      $base ($base_sha)"
echo "candidate: $cand ($cand_sha)"
build_side base "$base"
build_side cand "$cand"

# --- interleaved runs ----------------------------------------------------------------
results="$work/runs-$stamp.jsonl"
: > "$results"
for i in $(seq 1 "$runs"); do
  for side in base cand; do
    line="$("$work/bin-$side" --runs 1 --mib "$mib" | grep '^{"bench":')"
    printf '{"side":"%s","run":%d,"result":%s}\n' "$side" "$i" "$line" >> "$results"
  done
  printf '\rrun %d/%d' "$i" "$runs" >&2
done
echo >&2
load_after="$(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || echo unknown)"

# --- verdict ---------------------------------------------------------------------------
python3 - "$results" "$out" <<PY
import json, math, sys
rows = [json.loads(l) for l in open(sys.argv[1])]
machine = {"cpu": """${cpu:-unknown}""", "kernel": "$kernel", "cores": $(nproc),
           "power_profile": "$profile", "governor": "$governors",
           "loadavg_before": "$load_before", "loadavg_after": "$load_after"}
meta = {"base": "$base", "base_sha": "$base_sha", "candidate": "$cand",
        "candidate_sha": "$cand_sha", "runs": $runs, "mib": $mib}
samples = {}
stub = False
for r in rows:
    stub |= r["result"]["stub"]
    for m in r["result"]["metrics"]:
        d = samples.setdefault(m["name"], {"unit": m["unit"], "better": m["better"], "base": [], "cand": []})
        d[r["side"]].extend(m["samples"])

def median(v):
    v = sorted(v); n = len(v)
    return 0.0 if n == 0 else (v[n//2] if n % 2 else (v[n//2-1] + v[n//2]) / 2)

def mann_whitney_p(worse, better):
    """One-sided p that 'worse' is stochastically smaller than 'better'
    (normal approximation, tie-corrected)."""
    n1, n2 = len(worse), len(better)
    if n1 == 0 or n2 == 0:
        return 1.0
    allv = sorted([(x, 0) for x in worse] + [(x, 1) for x in better])
    ranks = [0.0] * len(allv); i = 0; ties = 0.0
    while i < len(allv):
        j = i
        while j + 1 < len(allv) and allv[j+1][0] == allv[i][0]:
            j += 1
        r = (i + j) / 2 + 1
        for k in range(i, j + 1):
            ranks[k] = r
        t = j - i + 1; ties += t**3 - t; i = j + 1
    r1 = sum(r for r, (_, s) in zip(ranks, allv) if s == 0)
    u1 = r1 - n1 * (n1 + 1) / 2
    n = n1 + n2
    var = n1 * n2 / 12 * ((n + 1) - ties / (n * (n - 1)))
    if var <= 0:
        return 1.0
    z = (u1 - n1 * n2 / 2 + 0.5) / math.sqrt(var)
    return 0.5 * math.erfc(-z / math.sqrt(2))

verdicts = []; failed = False
print(f"{'metric':<28} {'base':>12} {'candidate':>12} {'change':>8} {'p':>8}  verdict")
for name, d in samples.items():
    b, c = median(d["base"]), median(d["cand"])
    if d["better"] == "higher":
        change = (c - b) / b if b else 0.0
        p = mann_whitney_p(d["cand"], d["base"])
        bad = change < -0.10 and p < 0.01
    else:
        change = (c - b) / b if b else 0.0
        p = None
        bad = change > 0.10
    failed |= bad
    verdicts.append({"name": name, "unit": d["unit"], "base_median": b, "candidate_median": c,
                     "change": change, "p": p, "fail": bad,
                     "base_samples": d["base"], "candidate_samples": d["cand"]})
    ps = "-" if p is None else f"{p:.4f}"
    print(f"{name:<28} {b:>12.1f} {c:>12.1f} {change*100:>7.1f}% {ps:>8}  {'FAIL' if bad else 'ok'}")
report = {"gate": "adr-0117-in-process", "machine": machine, "meta": meta,
          "stub": stub, "fail": failed, "metrics": verdicts}
json.dump(report, open(sys.argv[2], "w"), indent=1)
print(json.dumps({"gate": "adr-0117-in-process", "fail": failed, "stub": stub,
                  "machine": machine, "report": sys.argv[2]}))
if stub:
    print("NOTE: stub behaviour detected; these numbers do not measure an engine yet.")
sys.exit(1 if failed else 0)
PY
