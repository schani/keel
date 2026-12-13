#!/usr/bin/env python3
"""Head-to-head benchmark: Keel TigerBeetle (keel-tb) vs Official TigerBeetle 0.18.1
using the official `tigerbeetle benchmark` client against both servers with identical
Direct I/O (F_NOCACHE) + F_FULLFSYNC durability, AEGIS-128L checksums, and VSR protocol.
"""

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BENCH_DIR = Path(__file__).resolve().parent
KEEL_TB = ROOT / "build" / "keel-tb"
OFFICIAL_TB = ROOT / "build" / "tigerbeetle-official" / "tigerbeetle"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(port: int, timeout: float = 15.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                return
        except OSError:
            time.sleep(0.02)
    raise RuntimeError(f"port {port} never opened")


def stop_and_rusage(proc: subprocess.Popen) -> tuple[float, float, float]:
    """Stop server cleanly and return (user_s, sys_s, max_rss_mb) via wait4."""
    try:
        if proc.stdin:
            proc.stdin.close()
    except Exception:
        pass
    t0 = time.perf_counter()
    while time.perf_counter() - t0 < 2.0:
        pid, _, ru = os.wait4(proc.pid, os.WNOHANG)
        if pid == proc.pid:
            return ru.ru_utime, ru.ru_stime, ru.ru_maxrss / (1024 * 1024)
        time.sleep(0.01)
    try:
        proc.terminate()
    except ProcessLookupError:
        pass
    t0 = time.perf_counter()
    while time.perf_counter() - t0 < 3.0:
        pid, _, ru = os.wait4(proc.pid, os.WNOHANG)
        if pid == proc.pid:
            return ru.ru_utime, ru.ru_stime, ru.ru_maxrss / (1024 * 1024)
        time.sleep(0.01)
    try:
        proc.kill()
    except ProcessLookupError:
        pass
    _, _, ru = os.wait4(proc.pid, 0)
    return ru.ru_utime, ru.ru_stime, ru.ru_maxrss / (1024 * 1024)


def parse_benchmark_output(txt: str, expect_queries: bool, expect_validate: bool) -> dict:
    def grab_req(pattern, cast=float):
        m = re.search(pattern, txt)
        if not m:
            raise RuntimeError(f"Failed to parse required metric {pattern!r} from output:\n{txt}")
        return cast(m.group(1))

    def grab_opt(pattern, cast=float, default=0.0):
        m = re.search(pattern, txt)
        return cast(m.group(1)) if m else default

    res = {
        "batches": grab_req(r"(\d+)\s+batches\s+in", int),
        "transfer_sec": grab_req(r"batches\s+in\s+([\d.]+)\s+s", float),
        "tx_per_sec": grab_req(r"load accepted\s*=\s*(\d+)\s+tx/s", int),
        "batch_p1_ms": grab_req(r"batch latency p1\s*=\s*(\d+)\s+ms", int),
        "batch_p50_ms": grab_req(r"batch latency p50\s*=\s*(\d+)\s+ms", int),
        "batch_p99_ms": grab_req(r"batch latency p99\s*=\s*(\d+)\s+ms", int),
        "batch_p100_ms": grab_req(r"batch latency p100\s*=\s*(\d+)\s+ms", int),
    }
    if expect_queries:
        res.update({
            "queries": grab_req(r"(\d+)\s+queries\s+in", int),
            "query_sec": grab_req(r"queries\s+in\s+([\d.]+)\s+s", float),
            "query_p1_ms": grab_req(r"query latency p1\s*=\s*(\d+)\s+ms", int),
            "query_p50_ms": grab_req(r"query latency p50\s*=\s*(\d+)\s+ms", int),
            "query_p99_ms": grab_req(r"query latency p99\s*=\s*(\d+)\s+ms", int),
            "query_p100_ms": grab_req(r"query latency p100\s*=\s*(\d+)\s+ms", int),
        })
    else:
        res.update({
            "queries": 0, "query_sec": 0.0,
            "query_p1_ms": 0, "query_p50_ms": 0, "query_p99_ms": 0, "query_p100_ms": 0,
        })
    if expect_validate:
        res["validated_accounts"] = grab_req(r"validated\s+(\d+)\s+accounts", int)
        res["validated_transfers"] = grab_req(r"validated\s+(\d+)\s+transfers", int)
    else:
        res["validated_accounts"] = grab_opt(r"validated\s+(\d+)\s+accounts", int, 0)
        res["validated_transfers"] = grab_opt(r"validated\s+(\d+)\s+transfers", int, 0)
    return res


def run_scenario(kind: str, binary: Path, name: str, replica_count: int, bench_args: list[str]) -> dict:
    # Keep datafile in build/tmp (same APFS filesystem as workspace, just like official driver)
    work_dir = Path(tempfile.mkdtemp(prefix=f"tbbench_{kind}_{name}_", dir=ROOT / "build" / "tmp"))
    procs = []
    datafiles = []
    try:
        ports = [free_port() for _ in range(replica_count)]
        addrs = ",".join(f"127.0.0.1:{p}" for p in ports)

        for i in range(replica_count):
            df = work_dir / f"0_{i}.tigerbeetle"
            datafiles.append(df)
            subprocess.check_call(
                [str(binary), "format", "--cluster=0", f"--replica={i}", f"--replica-count={replica_count}", str(df)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

        for i in range(replica_count):
            p = subprocess.Popen(
                [str(binary), "start", f"--addresses={addrs}", str(datafiles[i])],
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
            )
            procs.append(p)

        for port in ports:
            wait_port(port)
        if replica_count > 1:
            time.sleep(0.5)

        t0 = time.perf_counter()
        bench = subprocess.Popen(
            [str(OFFICIAL_TB), "benchmark", f"--addresses={addrs}"] + bench_args,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        out = None
        while True:
            try:
                out, _ = bench.communicate(timeout=0.5)
                break
            except subprocess.TimeoutExpired:
                for idx_p, sp in enumerate(procs):
                    rc_s = sp.poll()
                    if rc_s is not None:
                        serr = sp.stderr.read() if sp.stderr else ""
                        bench.kill()
                        bench.wait()
                        raise RuntimeError(f"{kind} server replica {idx_p} exited unexpectedly with rc={rc_s} during {name}:\n{serr}")
                if time.perf_counter() - t0 > 600:
                    bench.kill()
                    bench.wait()
                    raise RuntimeError(f"benchmark timed out after 600s on {kind}/{name}")
        if bench.returncode != 0:
            raise RuntimeError(f"benchmark failed (rc={bench.returncode}) on {kind}/{name}:\n{out}")
        wall_s = time.perf_counter() - t0
        expect_q = any(a.startswith("--query-count=") and a != "--query-count=0" for a in bench_args)
        expect_v = "--validate" in bench_args
        parsed = parse_benchmark_output(out, expect_q, expect_v)

        total_user = 0.0
        total_sys = 0.0
        peak_rss_mb = 0.0
        for p in procs:
            u, s, rss = stop_and_rusage(p)
            total_user += u
            total_sys += s
            if rss > peak_rss_mb:
                peak_rss_mb = rss
        procs.clear()

        datafile_mb = sum(df.stat().st_size for df in datafiles if df.exists()) / (1024 * 1024)
        parsed["wall_s"] = round(wall_s, 3)
        parsed["server_user_s"] = round(total_user, 3)
        parsed["server_sys_s"] = round(total_sys, 3)
        parsed["peak_rss_mb"] = round(peak_rss_mb, 1)
        parsed["datafile_mb"] = round(datafile_mb, 1)
        parsed["binary_sha256"] = sha256_file(binary)
        parsed["bench_args"] = list(bench_args)
        parsed["replica_count"] = replica_count
        parsed["disk_free_gb_at_end"] = round(shutil.disk_usage(ROOT / "build" / "tmp").free / (1024 ** 3), 2)
        return parsed
    finally:
        for p in procs:
            if p.poll() is None:
                p.kill()
                p.wait()
        shutil.rmtree(work_dir, ignore_errors=True)
        os.sync()
        time.sleep(3.0)  # allow APFS SSD TRIM after deleting multi-GB datafile


SCENARIOS = [
    (
        "canonical_5m",
        1,
        ["--account-count=10000", "--transfer-count=5000000", "--query-count=100"],
    ),
    (
        "hot_zipfian_1m",
        1,
        [
            "--account-count=10000",
            "--account-count-hot=100",
            "--transfer-hot-percent=80",
            "--account-distribution=zipfian",
            "--transfer-count=1000000",
            "--query-count=100",
        ],
    ),
    (
        "multiclient_8c_2m",
        1,
        ["--clients=8", "--account-count=10000", "--transfer-count=2000000", "--query-count=100"],
    ),
    (
        "pending_expiring_1m",
        1,
        ["--account-count=10000", "--transfer-count=1000000", "--transfer-pending", "--query-count=50"],
    ),
    (
        "validated_readback_1m",
        1,
        ["--account-count=10000", "--transfer-count=1000000", "--id-order=sequential", "--query-count=50", "--validate"],
    ),
    (
        "cluster_3node_1m",
        3,
        ["--account-count=10000", "--transfer-count=1000000", "--query-count=50"],
    ),
    (
        "sustained_ckpt_2k",
        1,
        ["--account-count=10000", "--transfer-count=1000000", "--transfer-batch-count=500", "--query-count=100"],
    ),
]


def print_summary(results: dict):
    print("\n" + "=" * 116)
    print("TIGERBEETLE HEAD-TO-HEAD BENCHMARK: Keel TigerBeetle vs Official TigerBeetle 0.18.1 (Direct I/O + F_FULLFSYNC)")
    print("=" * 116)
    kbin = results["meta"]["keel_binary_mb"]
    obin = results["meta"]["official_binary_mb"]
    print(f"Binary size: Keel = {kbin:.3f} MB | Official = {obin:.1f} MB ({obin / kbin:.1f}x smaller)\n")

    hdr = (
        f"{'Scenario':<22} {'Keel tx/s':>11} {'Off tx/s':>11} {'Speedup':>8} "
        f"{'K/O p50':>11} {'K/O p99':>11} {'K/O Qp50':>11} {'K/O RSS':>13} {'K/O Disk':>13}"
    )
    print(hdr)
    print("-" * 116)
    for name, _, _ in SCENARIOS:
        if name not in results["keel"] or name not in results["official"]:
            continue
        k = results["keel"][name]
        o = results["official"][name]
        sp = (k["tx_per_sec"] / o["tx_per_sec"]) if o["tx_per_sec"] > 0 else 0.0
        p50 = f"{k['batch_p50_ms']}/{o['batch_p50_ms']}ms"
        p99 = f"{k['batch_p99_ms']}/{o['batch_p99_ms']}ms"
        qp50 = f"{k['query_p50_ms']}/{o['query_p50_ms']}ms"
        rss = f"{k['peak_rss_mb']:.0f}/{o['peak_rss_mb']:.0f}M"
        dsk = f"{k['datafile_mb']:.0f}/{o['datafile_mb']:.0f}M"
        print(
            f"{name:<22} {k['tx_per_sec']:>11,} {o['tx_per_sec']:>11,} {sp:>7.2f}x "
            f"{p50:>11} {p99:>11} {qp50:>11} {rss:>13} {dsk:>13}"
        )


def aggregate_trials(trials: list[dict]) -> dict:
    """Aggregate both-order trials (O->K and K->O) using median, preserving individual trial records."""
    if len(trials) == 1:
        out = dict(trials[0])
        out["trials"] = trials
        return out
    out = dict(trials[0])
    for key in [
        "tx_per_sec", "batch_p1_ms", "batch_p50_ms", "batch_p99_ms", "batch_p100_ms",
        "query_p1_ms", "query_p50_ms", "query_p99_ms", "query_p100_ms",
    ]:
        out[key] = int(round(statistics.median(t[key] for t in trials)))
    for key in ["transfer_sec", "query_sec", "wall_s", "server_user_s", "server_sys_s", "peak_rss_mb", "datafile_mb"]:
        out[key] = round(statistics.median(t[key] for t in trials), 3 if key.endswith("_s") else 1)
    out["tx_per_sec_min"] = min(t["tx_per_sec"] for t in trials)
    out["tx_per_sec_max"] = max(t["tx_per_sec"] for t in trials)
    out["trials"] = trials
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", help="comma-separated scenario names to run")
    ap.add_argument("--merge", action="store_true", help="merge into existing results.json")
    ap.add_argument("--single-order", action="store_true", help="run only 1 order instead of both O->K and K->O")
    args = ap.parse_args()
    os.makedirs(ROOT / "build" / "tmp", exist_ok=True)

    selected = set(args.only.split(",")) if args.only else None
    out_path = BENCH_DIR / "results.json"
    git_head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    git_dirty = bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT, text=True).strip())
    meta_now = {
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "git_head": git_head,
        "git_dirty": git_dirty,
        "platform": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "disk_free_gb": round(shutil.disk_usage(ROOT / "build" / "tmp").free / (1024 ** 3), 2),
        "both_orders": not args.single_order,
        "keel_binary_mb": round(KEEL_TB.stat().st_size / (1024 * 1024), 3),
        "keel_sha256": sha256_file(KEEL_TB),
        "official_binary_mb": round(OFFICIAL_TB.stat().st_size / (1024 * 1024), 2),
        "official_sha256": sha256_file(OFFICIAL_TB),
    }
    if args.merge and out_path.exists():
        results = json.loads(out_path.read_text())
        results["meta"] = meta_now
    else:
        results = {"meta": meta_now, "keel": {}, "official": {}}

    for idx, (name, rcnt, bargs) in enumerate(SCENARIOS):
        if selected and name not in selected:
            continue
        orders = (
            [[("official", OFFICIAL_TB), ("keel", KEEL_TB)], [("keel", KEEL_TB), ("official", OFFICIAL_TB)]]
            if not args.single_order else
            [[("official", OFFICIAL_TB), ("keel", KEEL_TB)] if (idx % 2 == 0) else [("keel", KEEL_TB), ("official", OFFICIAL_TB)]]
        )
        trials_by_kind = {"keel": [], "official": []}
        for t_i, order in enumerate(orders):
            ord_label = f"{order[0][0]}->{order[1][0]}"
            print(f"\n>>> Scenario: {name} [trial {t_i+1}/{len(orders)}, order={ord_label}] (replicas={rcnt}) ...")
            for kind, bin_path in order:
                label = "Keel TigerBeetle" if kind == "keel" else "Official TigerBeetle 0.18.1"
                print(f"  Running {label} ...", flush=True)
                res = run_scenario(kind, bin_path, name, rcnt, bargs)
                res["order"] = ord_label
                print(f"    {kind.capitalize():<8}: {res['tx_per_sec']:,} tx/s | batch p50={res['batch_p50_ms']}ms p99={res['batch_p99_ms']}ms p100={res['batch_p100_ms']}ms | query p50={res['query_p50_ms']}ms | RSS={res['peak_rss_mb']}MB | disk={res['datafile_mb']}MB", flush=True)
                trials_by_kind[kind].append(res)
        results["keel"][name] = aggregate_trials(trials_by_kind["keel"])
        results["official"][name] = aggregate_trials(trials_by_kind["official"])

    print_summary(results)
    out_path.write_text(json.dumps(results, indent=2))
    print(f"\nSaved raw results -> {out_path}")


if __name__ == "__main__":
    main()
