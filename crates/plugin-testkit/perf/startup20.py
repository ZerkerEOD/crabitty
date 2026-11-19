"""Start-up with 0 and with 20 installed plugins (docs/specs/plugins.md 13.2).

Runs the release build headless and isolated (xvfb-run and headless cage;
no session bus; HOME and every XDG directory inside the stores below; a
private runtime directory), interleaving the two stores run by run, and
reads each run's start-up trace:

  first_frame_presented - t0, first_content_presented - t0,
  plugin_index_loaded - t0 and - first_frame_presented,
  the last plugin_activated (the idle band, 20-plugin store) - t0,
  PSS of the GUI process at idle (4 s after spawn, or 1 s after the last
  activation, whichever is later),
  and that no plugin mark comes before first_frame_presented.

Pass criterion (spec 13.2): no measurable first-frame cost (the medians
within the 2 ms floor, or no significant difference: two-sided
Mann-Whitney U, p >= 0.01) and no plugin mark before the first frame.

Usage:
  python3 -I startup20.py --bin target/release/crabitty \\
      --empty ROOT0 --fixture ROOT20 [--runs 25] [--displays xvfb,cage] \\
      [--out results.json]
ROOT0 is an empty directory (created); ROOT20 is made by fixture20.sh.
Never opens anything on the user's session.
"""
import argparse
import json
import math
import os
import shutil
import signal
import statistics
import subprocess
import sys
import time

PREFIX = "CRABITTY"
NO_BUS = "unix:path=/nonexistent/session-bus"
SESSION_VARS = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY", "HYPRLAND_INSTANCE_SIGNATURE",
                "SWAYSOCK", "XAUTHORITY", "GDK_BACKEND", "GSK_RENDERER", "GDK_DISABLE",
                "GDK_DEBUG", "XDG_SESSION_TYPE", "DBUS_SESSION_BUS_ADDRESS"]
DISPLAYS = {
    "xvfb": (["xvfb-run", "-a", "-s", "-screen 0 1280x800x24"], {"GDK_BACKEND": "x11"}),
    "cage": (["cage", "--", "env", "-u", "DISPLAY"],
             {"WLR_BACKENDS": "headless", "WLR_LIBINPUT_NO_DEVICES": "1", "GDK_BACKEND": "wayland"}),
}


def marks(path):
    out = []
    try:
        with open(path) as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                try:
                    j = json.loads(line)
                except ValueError:
                    continue
                if j.get("kind") == "header":
                    out.append(("__t0", j.get("t0_ns", 0)))
                elif j.get("kind") == "mark":
                    out.append((j["name"], j["t_ns"]))
    except FileNotFoundError:
        pass
    return out


def pss_kib(pid):
    try:
        with open(f"/proc/{pid}/smaps_rollup") as f:
            for line in f:
                if line.startswith("Pss:"):
                    return int(line.split()[1])
    except OSError:
        return None
    return None


def one_run(binary, store, display, scratch, expect_activations):
    wrapper, extra = DISPLAYS[display]
    shutil.rmtree(scratch, ignore_errors=True)
    os.makedirs(scratch, mode=0o700)
    run_dir = os.path.join(scratch, "run")
    os.makedirs(run_dir, mode=0o700)
    trace = os.path.join(scratch, "trace.jsonl")
    pidfile = os.path.join(scratch, "pid")
    env = {k: v for k, v in os.environ.items() if k not in SESSION_VARS}
    env.update({
        "DBUS_SESSION_BUS_ADDRESS": NO_BUS, "GTK_A11Y": "test",
        "HOME": os.path.join(store, "home"), "XDG_CONFIG_HOME": os.path.join(store, "config"),
        "XDG_DATA_HOME": os.path.join(store, "data"), "XDG_STATE_HOME": os.path.join(store, "state"),
        "XDG_CACHE_HOME": os.path.join(store, "cache"), "XDG_RUNTIME_DIR": run_dir,
    })
    env.update(extra)
    # Inside the display wrapper a small Python program records its pid,
    # sets t0 (CLOCK_MONOTONIC, the trace clock) and execs the launcher,
    # which execs the GUI in the same process: t0 excludes the display
    # server's own start, and the pid is the GUI's.
    inner = ("import os, sys, time\n"
             "open(sys.argv[1], 'w').write(str(os.getpid()))\n"
             f"os.environ['{PREFIX}_TRACE_T0_NS'] = str(time.monotonic_ns())\n"
             "os.execv(sys.argv[2], sys.argv[2:])\n")
    cmd = wrapper + [sys.executable, "-I", "-c", inner, pidfile, binary,
                     f"--startup-trace={trace}", "-e", "sh", "-c", "echo ok; exec sleep 60"]
    spawned = time.monotonic()
    p = subprocess.Popen(cmd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL, start_new_session=True)
    result = {"display": display}
    try:
        deadline = spawned + 30
        pid = None
        while time.monotonic() < deadline:
            m = marks(trace)
            names = [n for n, _ in m]
            if pid is None and os.path.exists(pidfile):
                try:
                    pid = int(open(pidfile).read().strip())
                except ValueError:
                    pass
            acts = names.count("plugin_activated")
            if "plugin_index_loaded" in names and acts >= expect_activations:
                break
            time.sleep(0.02)
        settle = max(spawned + 4.0, time.monotonic() + 1.0)
        while time.monotonic() < settle:
            time.sleep(0.05)
        m = marks(trace)
        result["pss_kib"] = pss_kib(pid) if pid else None
    finally:
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        p.wait()
    t0 = next((t for n, t in m if n == "__t0"), 0)
    seq = [(n, t) for n, t in m if n != "__t0"]

    def at(name, last=False):
        ts = [t for n, t in seq if n == name]
        if not ts:
            return None
        return (ts[-1] if last else ts[0]) - t0

    ff = at("first_frame_presented")
    result.update({
        "first_frame_ms": ff / 1e6 if ff is not None else None,
        "first_content_ms": (at("first_content_presented") or 0) / 1e6 or None,
        "index_ms": (at("plugin_index_loaded") or 0) / 1e6 or None,
        "activations": sum(1 for n, _ in seq if n == "plugin_activated"),
        "idle_band_done_ms": (at("plugin_activated", last=True) or 0) / 1e6 or None,
    })
    if ff is not None and result["index_ms"] is not None:
        result["index_after_frame_ms"] = result["index_ms"] - ff / 1e6
    ff_i = next((i for i, (n, _) in enumerate(seq) if n == "first_frame_presented"), None)
    ok = ff_i is not None
    for i, (n, t) in enumerate(seq):
        if n.startswith("plugin_") and (ff_i is None or i < ff_i or t - t0 < (ff or 0)):
            ok = False
    result["plugin_marks_after_first_frame"] = ok
    return result


def mann_whitney_two_sided(a, b):
    n1, n2 = len(a), len(b)
    if n1 == 0 or n2 == 0:
        return 1.0
    allv = sorted([(x, 0) for x in a] + [(x, 1) for x in b])
    ranks = [0.0] * len(allv)
    ties = 0.0
    i = 0
    while i < len(allv):
        j = i
        while j + 1 < len(allv) and allv[j + 1][0] == allv[i][0]:
            j += 1
        for k in range(i, j + 1):
            ranks[k] = (i + j) / 2 + 1
        t = j - i + 1
        ties += t ** 3 - t
        i = j + 1
    r1 = sum(r for r, (_, s) in zip(ranks, allv) if s == 0)
    u1 = r1 - n1 * (n1 + 1) / 2
    n = n1 + n2
    var = n1 * n2 / 12 * ((n + 1) - ties / (n * (n - 1)))
    if var <= 0:
        return 1.0
    z = (abs(u1 - n1 * n2 / 2) - 0.5) / math.sqrt(var)
    return math.erfc(z / math.sqrt(2))


def summary(values):
    v = sorted(x for x in values if x is not None)
    if not v:
        return None
    q = statistics.quantiles(v, n=4) if len(v) >= 4 else [v[0], statistics.median(v), v[-1]]
    return {"median": statistics.median(v), "q1": q[0], "q3": q[2], "min": v[0], "max": v[-1], "n": len(v)}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    # The fixture side's launcher, when it differs (a copy of the release
    # binaries with the bundled plugins beside them: 20 + 2 plugins).
    ap.add_argument("--fixture-bin")
    # plugin_activated marks to wait for on the fixture side (4 idle-band
    # fixture plugins, plus 2 with the bundled ones).
    ap.add_argument("--fixture-activations", type=int, default=4)
    ap.add_argument("--empty", required=True)
    ap.add_argument("--fixture", required=True)
    ap.add_argument("--runs", type=int, default=25)
    ap.add_argument("--displays", default="xvfb,cage")
    ap.add_argument("--out", default="startup20.json")
    a = ap.parse_args()
    binary = os.path.abspath(a.bin)
    binaries = {"0": binary, "20": os.path.abspath(a.fixture_bin or a.bin)}
    stores = {"0": os.path.abspath(a.empty), "20": os.path.abspath(a.fixture)}
    for sub in ["home", "config", "data", "state", "cache"]:
        os.makedirs(os.path.join(stores["0"], sub), exist_ok=True)
    try:
        profile = open("/sys/firmware/acpi/platform_profile").read().strip()
    except OSError:
        profile = "unknown"
    machine = {"cpu": next((l.split(":", 1)[1].strip() for l in open("/proc/cpuinfo") if l.startswith("model name")), "?"),
               "cores": os.cpu_count(), "kernel": os.uname().release, "platform_profile": profile,
               "loadavg_before": open("/proc/loadavg").read().split()[:3]}
    print("machine:", machine, flush=True)
    scratch_root = f"/tmp/startup20-{os.getpid()}"
    os.makedirs(scratch_root, mode=0o700, exist_ok=True)
    results = {d: {"0": [], "20": []} for d in a.displays.split(",")}
    for i in range(a.runs):
        for d in results:
            order = ["0", "20"] if i % 2 == 0 else ["20", "0"]
            for side in order:
                r = one_run(binaries[side], stores[side], d,
                            os.path.join(scratch_root, f"{d}-{side}"),
                            a.fixture_activations if side == "20" else 0)
                results[d][side].append(r)
        print(f"\rrun {i + 1}/{a.runs}", end="", file=sys.stderr, flush=True)
    print(file=sys.stderr)
    machine["loadavg_after"] = open("/proc/loadavg").read().split()[:3]
    shutil.rmtree(scratch_root, ignore_errors=True)
    report = {"machine": machine, "runs": a.runs, "displays": {}}
    passed = True
    for d, sides in results.items():
        rep = {}
        for metric in ["first_frame_ms", "first_content_ms", "index_ms", "index_after_frame_ms",
                       "idle_band_done_ms", "pss_kib", "activations"]:
            rep[metric] = {s: summary([r.get(metric) for r in sides[s]]) for s in sides}
        order_ok = all(r["plugin_marks_after_first_frame"] for s in sides for r in sides[s])
        rep["plugin_marks_after_first_frame"] = order_ok
        for metric in ["first_frame_ms", "first_content_ms"]:
            a0 = [r[metric] for r in sides["0"] if r.get(metric) is not None]
            a20 = [r[metric] for r in sides["20"] if r.get(metric) is not None]
            p = mann_whitney_two_sided(a0, a20)
            diff = statistics.median(a20) - statistics.median(a0)
            within = abs(diff) <= 2.0 or p >= 0.01
            rep[metric]["diff_median_ms"] = diff
            rep[metric]["p_two_sided"] = p
            rep[metric]["within_noise"] = within
            if metric == "first_frame_ms" and not within:
                passed = False
        if not order_ok:
            passed = False
        report["displays"][d] = rep
        print(f"== {d}")
        for metric, v in rep.items():
            print(f"  {metric}: {json.dumps(v)}")
    report["pass"] = passed
    report["raw"] = results
    with open(a.out, "w") as f:
        json.dump(report, f, indent=1)
    print("PASS" if passed else "FAIL", "report:", a.out)
    sys.exit(0 if passed else 1)


if __name__ == "__main__":
    main()
