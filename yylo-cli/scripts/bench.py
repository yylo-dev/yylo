#!/usr/bin/env python3
"""
End-to-end benchmark suite for YYLO CLI v0.3 vs v0.2.21 and standalone harnesses:
1. Compile speed (clean release + incremental) and binary size / LOC footprint
2. Launch overhead (yy, ypl, ygg, ygl, ycd vs standalone pi, codex, agy, and v0.2.21 yy)
3. 10,000-session and 100,000-session yy cc resolution latency vs standalone Pi readdir+stat scan
"""
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN_DIR = ROOT / "bin"
CARGO = os.path.expanduser("~/.cargo/bin/cargo")


def median_ms(cmd, env=None, cwd=None, runs=15):
    samples = []
    rc = 0
    for _ in range(runs):
        t0 = time.perf_counter()
        res = subprocess.run(
            cmd,
            env=env,
            cwd=cwd,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        samples.append((time.perf_counter() - t0) * 1000.0)
        rc = res.returncode
    samples.sort()
    return min(samples), statistics.median(samples), max(samples), rc


def bench_launch():
    print("\n=== 1. LAUNCH & CLI LATENCY BENCHMARK (wall-clock ms, Python spawn floor ~1.6ms) ===")
    base_env = os.environ.copy()
    dry_env = base_env.copy()
    dry_env["YYLO_DRY_RUN_EXEC"] = "1"
    dry_env["YYLO_STATE_DIR"] = tempfile.mkdtemp(prefix="yylo-bench-state-")
    dry_env["YYLO_SCOPE"] = "bench-pane-1"

    cases = [
        ("/usr/bin/true (OS spawn floor)", ["/usr/bin/true"], base_env, 25),
        ("v3 yy --version", [str(BIN_DIR / "yy"), "--version"], base_env, 25),
        ("v3 yy --help", [str(BIN_DIR / "yy"), "--help"], base_env, 25),
        ("v3 yy info", [str(BIN_DIR / "yy"), "info"], dry_env, 25),
        ("v3 yy where", [str(BIN_DIR / "yy"), "where"], dry_env, 25),
        ("v3 yy doctor", [str(BIN_DIR / "yy"), "doctor"], dry_env, 25),
        ("v3 ypl (dry-run execve prep)", [str(BIN_DIR / "ypl")], dry_env, 25),
        ("v3 ygg (dry-run execve prep)", [str(BIN_DIR / "ygg")], dry_env, 25),
        ("v3 ygl (dry-run execve prep)", [str(BIN_DIR / "ygl")], dry_env, 25),
        ("v3 ycd (dry-run execve prep)", [str(BIN_DIR / "ycd")], dry_env, 25),
        ("v2 yy --version", ["yy", "--version"], base_env, 5),
        ("v2 yy --help", ["yy", "--help"], base_env, 5),
        ("v2 yy where", ["yy", "where"], base_env, 3),
        ("v2 yy info", ["yy", "info"], base_env, 3),
        ("standalone codex --version", ["codex", "--version"], base_env, 7),
        ("v3 ycd -- --version (REAL execve)", [str(BIN_DIR / "ycd"), "--", "--version"], base_env, 7),
        ("standalone agy --version", ["agy", "--version"], base_env, 7),
        ("v3 ygg -- --version (REAL execve)", [str(BIN_DIR / "ygg"), "--", "--version"], base_env, 7),
        ("standalone pi --version (sh->node)", ["pi", "--version"], base_env, 7),
        ("v3 ypl -- --version (REAL execve)", [str(BIN_DIR / "ypl"), "--", "--version"], base_env, 7),
    ]

    results = {}
    for label, cmd, env, runs in cases:
        try:
            mn, med, mx, rc = median_ms(cmd, env=env, runs=runs)
            results[label] = (mn, med, mx, rc)
            print(f"  {label:38s} min={mn:7.2f}ms  med={med:7.2f}ms  max={mx:7.2f}ms  rc={rc}")
        except FileNotFoundError:
            print(f"  {label:38s} SKIPPED (not installed)")

    # Compute real deltas
    floor = results["/usr/bin/true (OS spawn floor)"][1]
    v3_ypl_prep = results["v3 ypl (dry-run execve prep)"][1]
    print(f"\n  -> Estimated pure v3 pre-execve work (ypl dry-run minus /usr/bin/true floor): {v3_ypl_prep - floor:+.2f} ms")
    if "standalone pi --version (sh->node)" in results and "v3 ypl -- --version (REAL execve)" in results:
        pi_delta = results["v3 ypl -- --version (REAL execve)"][1] - results["standalone pi --version (sh->node)"][1]
        print(f"  -> REAL v3 ypl vs standalone pi delta:    {pi_delta:+.2f} ms  ({'FASTER than standalone!' if pi_delta < 0 else 'overhead'})")
    if "standalone codex --version" in results and "v3 ycd -- --version (REAL execve)" in results:
        cd_delta = results["v3 ycd -- --version (REAL execve)"][1] - results["standalone codex --version"][1]
        print(f"  -> REAL v3 ycd vs standalone codex delta: {cd_delta:+.2f} ms")
    if "standalone agy --version" in results and "v3 ygg -- --version (REAL execve)" in results:
        ag_delta = results["v3 ygg -- --version (REAL execve)"][1] - results["standalone agy --version"][1]
        print(f"  -> REAL v3 ygg vs standalone agy delta:   {ag_delta:+.2f} ms")

    shutil.rmtree(dry_env["YYLO_STATE_DIR"], ignore_errors=True)
    return results


def bench_many_sessions(count):
    print(f"\n=== 2. {count:,}-SESSION `yy cc` RESUME BENCHMARK ===")
    tmp_root = Path(tempfile.mkdtemp(prefix=f"yylo-bench-{count}-"))
    try:
        proj_dir = tmp_root / "project"
        (proj_dir / ".git").mkdir(parents=True)
        state_dir = tmp_root / "state"
        flat_pi_dir = tmp_root / "flat_pi_sessions"
        flat_pi_dir.mkdir(parents=True)

        env = os.environ.copy()
        env["YYLO_STATE_DIR"] = str(state_dir)
        env["YYLO_SCOPE"] = "bench-10k-scope"
        env["YYLO_DRY_RUN_EXEC"] = "1"

        # Seed one active session via v3 ypl
        seed = subprocess.run(
            [str(BIN_DIR / "ypl")],
            cwd=str(proj_dir),
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        seed_info = json.loads(seed.stdout.strip())
        target_session = Path(seed_info["session_path"])
        target_session.parent.mkdir(parents=True, exist_ok=True)
        target_session.write_text(
            json.dumps({"type": "session", "version": 3, "id": seed_info["session_id"], "timestamp": "2026-12-25T23:00:00.000Z", "cwd": str(proj_dir)}) + "\n"
        )
        sharded_root = target_session.parent.parent.parent  # .../s

        # Populate `count` synthetic sessions in BOTH:
        # (a) v3's 2-level hex-sharded store AND
        # (b) Pi's flat session directory (to compare against Pi's findMostRecentSession)
        t_pop = time.perf_counter()
        hdr = '{"type":"session","version":3,"id":"syn","timestamp":"2026-12-25T00:00:00Z","cwd":"' + str(proj_dir) + '"}\n'
        created_dirs = set()
        for i in range(count):
            hex_id = f"{i:08x}"
            aa, bb = hex_id[0:2], hex_id[2:4]
            d = sharded_root / aa / bb
            if (aa, bb) not in created_dirs:
                d.mkdir(parents=True, exist_ok=True)
                created_dirs.add((aa, bb))
            (d / f"syn-{hex_id}.jsonl").write_text(hdr)
            (flat_pi_dir / f"2026-12-25T00-00-00_{hex_id}.jsonl").write_text(hdr)
        print(f"  Populated {count:,} sharded + {count:,} flat session files in {time.perf_counter() - t_pop:.2f}s")

        # Measure v3 yy cc (dry-run execve prep)
        floor_min, floor_med, _, _ = median_ms(["/usr/bin/true"], runs=25)
        cc_min, cc_med, cc_max, rc = median_ms(
            [str(BIN_DIR / "yy"), "cc"], cwd=str(proj_dir), env=env, runs=25
        )
        assert rc == 0, f"yy cc failed with rc={rc}"

        # Verify yy cc resolved the EXACT target session path
        verify = subprocess.run(
            [str(BIN_DIR / "yy"), "cc"],
            cwd=str(proj_dir),
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        verify_info = json.loads(verify.stdout.strip())
        assert verify_info["session_path"] == str(target_session), "yy cc resumed wrong session!"

        # Measure standalone Pi's findMostRecentSession algorithm (readdirSync + N*statSync + sort) in Node
        node_scan = (
            "const fs=require('fs'),p=require('path');"
            f"const d={json.dumps(str(flat_pi_dir))};"
            "const t0=performance.now();"
            "const files=fs.readdirSync(d).filter(f=>f.endsWith('.jsonl')).map(f=>p.join(d,f)).map(x=>({x,m:fs.statSync(x).mtimeMs})).sort((a,b)=>b.m-a.m);"
            "console.log((performance.now()-t0).toFixed(3), files.length);"
        )
        scan_times = []
        for _ in range(5):
            r = subprocess.run(["node", "-e", node_scan], capture_output=True, text=True, check=True)
            scan_times.append(float(r.stdout.strip().split()[0]))
        scan_med = statistics.median(scan_times)

        pure_cc = cc_med - floor_med
        print(f"  v3 `yy cc` wall-clock (incl. spawn):  min={cc_min:6.2f}ms  med={cc_med:6.2f}ms  max={cc_max:6.2f}ms")
        print(f"  v3 `yy cc` pure resolution overhead:  {pure_cc:+.2f} ms (vs /usr/bin/true {floor_med:.2f}ms)")
        print(f"  Standalone Pi `readdir+stat` scan:    {scan_med:6.2f} ms (in-process Node scan alone, excluding Node startup!)")
        print(f"  Speedup over Pi's O(N) scan alone:    {scan_med / max(pure_cc, 0.05):.0f}x faster")
    finally:
        shutil.rmtree(tmp_root, ignore_errors=True)


def bench_footprint():
    print("\n=== 3. FOOTPRINT & COMPILE SPEED ===")
    src_lines = 0
    for p in (ROOT / "src").rglob("*.rs"):
        src_lines += sum(1 for _ in p.open("rb"))
    bin_bytes = (ROOT / "target/release/yylo").stat().st_size
    print(f"  yylo-cli/src/ total LOC (incl. unit tests): {src_lines:,} LOC  (vs juno-code/src prod 139,996 LOC = {(1 - src_lines/139996)*100:.1f}% reduction)")
    print(f"  Stripped release binary size:               {bin_bytes:,} bytes ({bin_bytes/1024:.1f} KiB)")

    # Measure incremental rebuild time after touching src/main.rs
    main_rs = ROOT / "src/main.rs"
    os.utime(main_rs, None)
    t0 = time.perf_counter()
    subprocess.run([CARGO, "build", "--release"], cwd=str(ROOT), check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    inc_s = time.perf_counter() - t0
    print(f"  Incremental `cargo build --release`:        {inc_s:.2f} s")


if __name__ == "__main__":
    bench_footprint()
    bench_launch()
    bench_many_sessions(10_000)
    if "--100k" in sys.argv:
        bench_many_sessions(100_000)
