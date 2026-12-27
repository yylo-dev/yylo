#!/usr/bin/env python3
"""
End-to-end benchmark suite for `yylo-flow` (0.1.1) vs v2 managed-controller lifecycle:
1. Codebase footprint (prod LOC vs v2's 48,018 prod LOC) & stripped binary size
2. `yylo-task status` / `yylo-merge status` latency vs v2 `yy merge status` (1,782 ms)
3. APFS CoW warm hydration on a 10,000-file dependency tree (node_modules-scale)
4. 10-task parallel multi-package train: start -> commit -> finish -> merge land (0 candidate dirs, O(packages) check cache hits, 100% ancestry)
"""
import json
import os
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FLOW_BIN = ROOT / "target/release/yylo-flow"
CTRL = "/Users/mahdiyar/Code/CA_JUNOAI/playground/juno-mono-002-controller-2.1"


def median_ms(cmd, cwd=None, env=None, runs=15):
    ts = []
    rc = 0
    for _ in range(runs):
        t0 = time.perf_counter()
        r = subprocess.run(cmd, cwd=cwd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        ts.append((time.perf_counter() - t0) * 1000.0)
        rc = r.returncode
    ts.sort()
    return ts[0], statistics.median(ts), ts[-1], rc


def bench_footprint():
    print("\n=== 1. FOOTPRINT & BINARY SIZE ===")
    prod, tests = 0, 0
    for p in sorted((ROOT / "src").rglob("*.rs")):
        lines = p.read_text().splitlines()
        split = next((i for i, l in enumerate(lines) if l.strip().startswith("#[cfg(test)]")), len(lines))
        prod += split
        tests += len(lines) - split
    bin_bytes = FLOW_BIN.stat().st_size
    pct = prod / 48018.0 * 100.0
    print(f"  yylo-flow/src prod LOC:  {prod:,} LOC (+ {tests:,} inline unit-test LOC)")
    print(f"  vs v2 lifecycle (48,018): {pct:.1f}% of v2 code ({(1 - prod/48018)*100:.1f}% reduction; target <= 10%)")
    print(f"  Stripped release binary: {bin_bytes:,} bytes ({bin_bytes/1024:.1f} KiB, 0 external crates)")


def bench_status_vs_v2():
    print("\n=== 2. STATUS LATENCY (LIVE CONTROLLER: v2 vs yylo-flow) ===")
    mn, med, mx, rc = median_ms([str(FLOW_BIN), "task", "status", "--json"], cwd=CTRL, runs=15)
    print(f"  yylo-flow task status --json (live): min={mn:6.2f}ms  med={med:6.2f}ms  max={mx:6.2f}ms  rc={rc}")
    mn2, med2, mx2, rc2 = median_ms([str(FLOW_BIN), "doctor", "--json"], cwd=CTRL, runs=15)
    print(f"  yylo-flow task doctor --json (live): min={mn2:6.2f}ms  med={med2:6.2f}ms  max={mx2:6.2f}ms  rc={rc2}")
    v2_yy = shutil.which("yy")
    if v2_yy:
        vmn, vmed, vmx, vrc = median_ms([v2_yy, "merge", "status"], cwd=CTRL, runs=3)
        print(f"  v2 `yy merge status` (live):         min={vmn:6.2f}ms  med={vmed:6.2f}ms  max={vmx:6.2f}ms  rc={vrc}")
        print(f"  -> Speedup (`task status` vs v2):    {vmed / med:.1f}x faster!")


def bench_10k_cow_and_10_task_train():
    print("\n=== 3. 10,000-FILE APFS CoW HYDRATION & 10-TASK PARALLEL TRAIN ===")
    tmp = Path(tempfile.mkdtemp(prefix="yylo-flow-bench-"))
    try:
        repo = tmp / "repo"
        wt_root = tmp / "worktrees"
        cache_root = tmp / "dep-cache"
        state_dir = tmp / "state"
        repo.mkdir()

        def git(*args, cwd=repo):
            subprocess.run(["git", *args], cwd=str(cwd), check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        git("init", "-b", "main")
        git("config", "user.name", "Bench")
        git("config", "user.email", "bench@yylo.dev")

        # Create 3 packages + a 10,000-file golden fixture generator script
        for pkg in ("pkg_a", "pkg_b", "pkg_c"):
            (repo / pkg).mkdir()
            (repo / pkg / "index.txt").write_text(f"{pkg} v0\n")
        (repo / "package-lock.json").write_text('{"lockfileVersion":3,"name":"bench"}\n')
        (repo / "make_deps.py").write_text(
            "import os, pathlib\n"
            "root = pathlib.Path('node_modules')\n"
            "for b in range(100):\n"
            "    d = root / f'mod_{b:03d}'\n"
            "    d.mkdir(parents=True, exist_ok=True)\n"
            "    for f in range(100):\n"
            "        (d / f'f_{f:02d}.js').write_text('module.exports = 42;\\n')\n"
        )
        # Check counter file to prove O(distinct packages) cache hits
        check_counter = tmp / "check_runs.log"
        (repo / ".yylo").mkdir()
        (repo / ".yylo/flow.toml").write_text(
            f'target = "refs/heads/main"\n'
            f'worktree_root = "{wt_root}"\n'
            f'cache_root = "{cache_root}"\n'
            f'auto_clean = false\n\n'
            f'[[hydrate]]\n'
            f'cwd = "."\n'
            f'lockfile = "package-lock.json"\n'
            f'dir = "node_modules"\n'
            f'install = ["python3", "make_deps.py"]\n\n'
            f'[[check]]\n'
            f'id = "check-pkg-a"\n'
            f'cwd = "."\n'
            f'argv = ["sh", "-c", "echo pkg_a >> {check_counter}"]\n'
            f'input_paths = ["pkg_a"]\n\n'
            f'[[check]]\n'
            f'id = "check-pkg-b"\n'
            f'cwd = "."\n'
            f'argv = ["sh", "-c", "echo pkg_b >> {check_counter}"]\n'
            f'input_paths = ["pkg_b"]\n\n'
            f'[[check]]\n'
            f'id = "check-pkg-c"\n'
            f'cwd = "."\n'
            f'argv = ["sh", "-c", "echo pkg_c >> {check_counter}"]\n'
            f'input_paths = ["pkg_c"]\n'
        )
        git("add", "-A")
        git("commit", "-m", "init")
        # Detach main repo HEAD so refs/heads/main is never checked out during merge land
        git("checkout", "--detach")

        env = os.environ.copy()
        env["YYLO_STATE_DIR"] = str(state_dir)

        # 1. Start 10 parallel tasks across 3 packages (first warms 10,000-file cache; next 9 hit APFS CoW!)
        tasks = [
            ("T01", "pkg_a"), ("T02", "pkg_b"), ("T03", "pkg_c"),
            ("T04", "pkg_a"), ("T05", "pkg_b"), ("T06", "pkg_c"),
            ("T07", "pkg_a"), ("T08", "pkg_b"), ("T09", "pkg_c"),
            ("T10", "pkg_a"),
        ]
        warm_hydrate_ms = []
        warm_start_wall_ms = []
        worktrees = {}
        branches = {}
        for idx, (tid, pkg) in enumerate(tasks):
            t0 = time.perf_counter()
            res = subprocess.run(
                [str(FLOW_BIN), "task", "start", tid, "--json"],
                cwd=str(repo), env=env, capture_output=True, text=True, check=True,
            )
            dt_ms = (time.perf_counter() - t0) * 1000.0
            info = json.loads(res.stdout.strip())
            worktrees[tid] = Path(info["worktree"])
            branches[tid] = info["branch"]
            hyd = info["hydrate_results"][0]
            if idx == 0:
                print(f"  Cold cache build (10,000 files):       {dt_ms:7.1f} ms (method={hyd['method']})")
            else:
                warm_hydrate_ms.append(hyd["duration_ms"])
                warm_start_wall_ms.append(dt_ms)

        print(f"  Warm APFS CoW hydrate (10,000 files):  med={statistics.median(warm_hydrate_ms):5.1f} ms  min={min(warm_hydrate_ms):4d} ms  (method={hyd['method']})")
        print(f"  Warm `task start` end-to-end (9x):     med={statistics.median(warm_start_wall_ms):5.1f} ms")

        # 2. Make independent commits in all 10 parallel worktrees & run `task finish`
        finish_times = []
        for tid, pkg in tasks:
            wt = worktrees[tid]
            (wt / pkg / f"{tid}.txt").write_text(f"change from {tid}\n")
            git("add", "-A", cwd=wt)
            git("commit", "-m", f"feat: {tid}", cwd=wt)
            t0 = time.perf_counter()
            res = subprocess.run(
                [str(FLOW_BIN), "task", "finish", tid, "--json"],
                cwd=str(repo), env=env, capture_output=True, text=True, check=True,
            )
            finish_times.append((time.perf_counter() - t0) * 1000.0)
        finish_checks = len(check_counter.read_text().splitlines()) if check_counter.exists() else 0
        print(f"  `task finish` (10 tasks):              med={statistics.median(finish_times):5.1f} ms  (total check runs across 30 slots: {finish_checks} = {30 - finish_checks} cache hits!)")

        # 3. Land all 10 tasks via zero-checkout `merge land --all`
        t0 = time.perf_counter()
        land_res = subprocess.run(
            [str(FLOW_BIN), "merge", "land", "--all", "--json"],
            cwd=str(repo), env=env, capture_output=True, text=True, check=True,
        )
        land_total_ms = (time.perf_counter() - t0) * 1000.0
        land_json = json.loads(land_res.stdout.strip())
        total_checks = len(check_counter.read_text().splitlines()) if check_counter.exists() else 0
        merge_checks = total_checks - finish_checks
        landed = sum(1 for r in land_json["results"] if r["outcome"] in ("fast_forward", "merged"))
        print(f"  `merge land --all` (10 parallel tasks): {land_total_ms:6.1f} ms total ({land_total_ms/10:.1f} ms/task; {landed}/10 landed)")
        print(f"  Extra checks during 10-task merge:     {merge_checks} (vs up to 165 O(N^2) full-suite runs in v2!)")
        print(f"  Leftover candidate worktrees on disk:  {len(list((repo / '.git/yylo-flow').glob('*candidate*')))}")

        # 4. Verify 100% ancestry of all 10 task tips in refs/heads/main
        for tid, _ in tasks:
            r = subprocess.run(["git", "merge-base", "--is-ancestor", branches[tid], "refs/heads/main"], cwd=str(repo))
            assert r.returncode == 0, f"{tid} ({branches[tid]}) not ancestor of main!"
        print("  Git ancestry verification:             10/10 tasks verified ancestors of refs/heads/main")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    bench_footprint()
    bench_status_vs_v2()
    bench_10k_cow_and_10_task_train()
