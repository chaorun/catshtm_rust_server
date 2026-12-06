#!/usr/bin/env python3
"""Engine-level regression for the catshtm core.

Drives the static `catshtm_query` CLI directly over the five served catalogs
and the GAIADR4 galactic-latitude matrix.  No HTTP, no server process — the
engine reads the same files the service does, so the numbers anchor the core
read/filter/serialise path that the ASU endpoints are built on.

Anchors: `nrows` is data-deterministic (HARD); `elapsed_s` is informational
(throughput line, printed and compared against a budget, never a failure).

Usage:
  BUILD_BASELINE=1 python3 engine_regression.py    # record anchors
  python3 engine_regression.py                     # assert against anchors
"""
import json
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
CLI = os.path.join(HERE, "catshtm_query")
ROOT = "/data/pgdisk5/catsHTM"
BASE = os.path.join(HERE, "baseline_engine.json")

RA, DEC = "0.1208017", "0.0005629"
CATS = [
    ("gaia_gspc", "GAIADR3GSPC", "GAIAREF105"),
    ("gaia_ref106", "GAIAREF106", "GAIAREF106"),
    ("gaiadr3", "GAIADR3", "GAIADR3"),
    ("gaiadr4", "GAIADR4", "GAIADR4"),
    # ps1strm is served by the catalogue/ASU endpoints (CSV/ASU handle its
    # text columns); the recarray JSON channel of catshtm_query has no
    # numpy mapping for string fields, so it is out of scope here.
]

# GAIADR4 galactic-latitude x radius matrix (28 independent sky regions).
# (glat, radius_arcmin, ra_deg, dec_deg)
LATS = [
    (0, 10, 266.4049883, -28.9361778), (0, 15, 290.8291369, 15.1423676),
    (0, 30, 330.0035390, 55.0498653), (0, 60, 61.1170674, 52.4201861),
    (0, 120, 96.8822921, 11.4886197), (0, 180, 121.8661880, -32.4424569),
    (0, 300, 186.4508311, -62.7257268),
    (30, 10, 261.1812795, 27.0143501), (30, 15, 269.3115845, 69.6903403),
    (30, 30, 116.1866110, 66.1094813), (30, 60, 125.7637742, 23.6082540),
    (30, 120, 147.5259975, -13.6853320), (30, 180, 189.8385700, -32.8029483),
    (30, 300, 240.6339892, -11.0124072),
    (60, 10, 212.0170685, 53.5831291), (60, 15, 171.0205676, 52.2927218),
    (60, 30, 158.7581133, 29.6354809), (60, 60, 169.1437211, 7.2770570),
    (60, 120, 191.3921948, -2.8383318), (60, 180, 217.9884193, 8.7994314),
    (60, 300, 227.0401310, 31.7020941),
    (85, 10, 190.1918546, 31.5552139), (85, 15, 187.3315661, 28.1387100),
    (85, 30, 188.4920183, 24.0474936), (85, 60, 192.5837323, 22.1345327),
    (85, 120, 197.4644130, 24.3355424), (85, 180, 198.2991474, 28.4906498),
    (85, 300, 195.1473349, 31.7144321),
]


def run_cli(cat_dir, base, ra, dec, radius_arcmin, units="arcmin"):
    """Return (nrows, elapsed_s).  The CLI prints one JSON object."""
    p = subprocess.run(
        [CLI, ROOT, cat_dir, base, ra, dec, str(int(radius_arcmin)), units, "1"],
        capture_output=True, text=True, timeout=1800)
    if p.returncode != 0:
        raise RuntimeError(f"catshtm_query failed: {p.stderr.strip()[:200]}")
    j = json.loads(p.stdout)
    return int(j["nrows"]), float(j["elapsed_s"]), int(j.get("itemsize", 0))


def main():
    build = os.environ.get("BUILD_BASELINE") == "1"
    base = json.load(open(BASE)) if os.path.exists(BASE) else {}
    fails, passes = [], []

    for (name, d, b) in CATS:
        n, el, _ = run_cli(d, b, RA, DEC, 120, "arcsec")
        if build:
            base.setdefault("probe", {})[name] = {"nrows": n, "elapsed_s": el}
            print(f"[base] probe {name}: nrows={n}, {el:.3f}s")
            continue
        exp = base.get("probe", {}).get(name)
        ok = exp is not None and n == exp["nrows"]
        (passes if ok else fails).append(name)
        tag = "PASS" if ok else "FAIL"
        print(f"[{tag}] probe {name}: nrows={n} (expect {exp['nrows'] if exp else '?'}), {el:.3f}s")

    # GAIADR4 galactic-latitude matrix (engine-level; chunks/deflate/mixed dtype).
    for (b, r, ra, dec) in LATS:
        key = f"b{b:g}_r{r:g}"
        n, el, _ = run_cli("GAIADR4", "GAIADR4", f"{ra:.7f}", f"{dec:.7f}", r)
        if build:
            base.setdefault("lat", {})[key] = {"nrows": n, "elapsed_s": el}
            print(f"[base] {key}: nrows={n}, {el:.3f}s")
            continue
        exp = base.get("lat", {}).get(key)
        ok = exp is not None and n == exp["nrows"]
        if not ok:
            fails.append(key)
            exp_n = exp["nrows"] if exp else "?"
            el_s = exp["elapsed_s"] if exp else 0.0
            print(f"[FAIL] {key}: nrows={n} (expect {exp_n}), {el:.3f}s "
                  f"(baseline {el_s:.3f}s)")
        else:
            passes.append(key)
            print(f"[PASS] {key}: nrows={n}, {el:.3f}s (baseline {exp['elapsed_s']:.3f}s)")

    if build:
        json.dump(base, open(BASE, "w"), indent=1)
        print(f"baseline written: {BASE}")
        return

    if not base.get("probe") and not base.get("lat"):
        print("no baseline: run with BUILD_BASELINE=1 first")
        sys.exit(2)
    print(f"\n==== {len(passes)} passed, {len(fails)} failed ====")
    if fails:
        sys.exit(1)


if __name__ == "__main__":
    main()
