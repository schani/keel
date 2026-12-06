#!/usr/bin/env python3
"""Head-to-head benchmark: Keel keel-meili vs Official Rust meilisearch 1.59.0
on Meilisearch's official 31,944-movie dataset (movies.json, 15 MB) with real --db-path persistence.
"""

import argparse
import hashlib
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))
BENCH_DIR = os.path.dirname(os.path.abspath(__file__))
MOVIES_JSON = os.path.join(BENCH_DIR, "movies.json")
CONFORMANCE_DIR = os.path.join(BENCH_DIR, "conformance")
MEILIBENCH_BIN = os.path.join(BENCH_DIR, "meilibench")


def file_sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def ensure_movies_json():
    if os.path.exists(MOVIES_JSON) and os.path.getsize(MOVIES_JSON) > 10_000_000:
        return
    url = "https://www.meilisearch.com/movies.json"
    print(f"Downloading {url} -> {MOVIES_JSON} ...")
    urllib.request.urlretrieve(url, MOVIES_JSON)


def build_meilibench():
    subprocess.run(
        ["go", "build", "-o", MEILIBENCH_BIN, "./cmd/meilibench"],
        cwd=CONFORMANCE_DIR,
        check=True,
    )


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_healthy(url, timeout=30.0):
    t0 = time.perf_counter()
    deadline = t0 + timeout
    while time.perf_counter() < deadline:
        try:
            with urllib.request.urlopen(url + "/health", timeout=1.0) as r:
                if r.status == 200:
                    return (time.perf_counter() - t0) * 1000.0
        except Exception:
            time.sleep(0.002)
    raise RuntimeError(f"Server at {url} never became healthy within {timeout}s")


def stop_and_rusage(proc):
    """Stop server gracefully and return (user_s, sys_s, maxrss_mb) via wait4."""
    try:
        proc.send_signal(signal.SIGINT)
    except ProcessLookupError:
        pass
    t0 = time.perf_counter()
    while time.perf_counter() - t0 < 3.0:
        pid, status, rusage = os.wait4(proc.pid, os.WNOHANG)
        if pid == proc.pid:
            return rusage.ru_utime, rusage.ru_stime, rusage.ru_maxrss / (1024 * 1024)
        time.sleep(0.01)
    try:
        proc.kill()
    except ProcessLookupError:
        pass
    _, _, rusage = os.wait4(proc.pid, 0)
    # macOS ru_maxrss is in bytes
    return rusage.ru_utime, rusage.ru_stime, rusage.ru_maxrss / (1024 * 1024)


def spawn_server(kind, bin_path, db_dir, port):
    addr = f"127.0.0.1:{port}"
    if kind == "keel":
        cmd = [bin_path, "--http-addr", addr, "--db-path", db_dir, "-q"]
    else:
        cmd = [
            bin_path,
            "--http-addr", addr,
            "--db-path", db_dir,
            "--no-analytics",
            "--log-level", "ERROR",
        ]
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return proc, f"http://{addr}"


def bench_server(kind, bin_path, workers=16, duration=2.0):
    db_dir = tempfile.mkdtemp(prefix=f"meilibench_{kind}_")
    try:
        bin_mb = os.path.getsize(bin_path) / (1024 * 1024)
        bin_sha = file_sha256(bin_path)

        # 1. Cold start + Indexing 31,944 movies
        port = free_port()
        proc, url = spawn_server(kind, bin_path, db_dir, port)
        cold_empty_ms = wait_healthy(url)

        idx_out = subprocess.check_output(
            [MEILIBENCH_BIN, "-mode", "index", "-url", url, "-dataset", MOVIES_JSON],
            text=True,
        )
        idx_data = json.loads(idx_out)["index"]
        idx_user, idx_sys, idx_rss_mb = stop_and_rusage(proc)
        idx_data["server_user_s"] = round(idx_user, 4)
        idx_data["server_sys_s"] = round(idx_sys, 4)
        idx_data["server_rss_mb"] = round(idx_rss_mb, 2)
        idx_data["cold_empty_start_ms"] = round(cold_empty_ms, 2)

        # Compute db size on disk (canonical 31,944-movie index)
        db_bytes = 0
        for dirpath, _, filenames in os.walk(db_dir):
            for f in filenames:
                fp = os.path.join(dirpath, f)
                if os.path.isfile(fp):
                    db_bytes += os.path.getsize(fp)

        # 2. Cold restart / WAL recovery on persisted --db-path + first query
        port2 = free_port()
        t_restart = time.perf_counter()
        proc2, url2 = spawn_server(kind, bin_path, db_dir, port2)
        wait_healthy(url2)
        req = urllib.request.Request(
            url2 + "/indexes/movies/search",
            data=b'{"q":"matrix","limit":5}',
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10.0) as r:
            first_resp = json.loads(r.read().decode())
        restart_ms = (time.perf_counter() - t_restart) * 1000.0
        first_top = first_resp["hits"][0]["title"] if first_resp.get("hits") else ""

        # 3. Single-worker latency run (pure latency, 1.5s per scenario)
        single_out = subprocess.check_output(
            [MEILIBENCH_BIN, "-mode", "single", "-url", url2, "-duration", str(min(1.5, duration))],
            text=True,
        )
        single_scenarios = json.loads(single_out)["scenarios"]
        stop_and_rusage(proc2)

        # 4. Concurrent search benchmark (16 workers, clean server rusage)
        port3 = free_port()
        proc3, url3 = spawn_server(kind, bin_path, db_dir, port3)
        wait_healthy(url3)
        search_out = subprocess.check_output(
            [
                MEILIBENCH_BIN,
                "-mode", "search",
                "-url", url3,
                "-workers", str(workers),
                "-duration", str(duration),
            ],
            text=True,
        )
        search_json = json.loads(search_out)
        s_user, s_sys, s_rss_mb = stop_and_rusage(proc3)

        # 5. Incremental mutation benchmark (100-doc upsert + 20-doc delete on live 31,944-movie index)
        port4 = free_port()
        proc4, url4 = spawn_server(kind, bin_path, db_dir, port4)
        wait_healthy(url4)
        inc_out = subprocess.check_output(
            [MEILIBENCH_BIN, "-mode", "incremental", "-url", url4, "-dataset", MOVIES_JSON],
            text=True,
        )
        inc_data = json.loads(inc_out)["incremental"]
        inc_user, inc_sys, inc_rss_mb = stop_and_rusage(proc4)
        inc_data["server_user_s"] = round(inc_user, 4)
        inc_data["server_sys_s"] = round(inc_sys, 4)
        inc_data["server_rss_mb"] = round(inc_rss_mb, 2)

        return {
            "kind": kind,
            "binary_path": bin_path,
            "binary_sha256": bin_sha,
            "binary_mb": round(bin_mb, 3),
            "db_disk_mb": round(db_bytes / (1024 * 1024), 2),
            "restart_ready_ms": round(restart_ms, 2),
            "restart_first_hit": first_top,
            "index": idx_data,
            "incremental": inc_data,
            "single": single_scenarios,
            "concurrent": {
                "workers": workers,
                "server_user_s": round(s_user, 4),
                "server_sys_s": round(s_sys, 4),
                "server_rss_mb": round(s_rss_mb, 2),
                "scenarios": search_json["scenarios"],
            },
        }
    finally:
        shutil.rmtree(db_dir, ignore_errors=True)


def print_comparison(keel, rust):
    print("\n" + "=" * 102)
    print("MEILISEARCH HEAD-TO-HEAD BENCHMARK (31,944 movies, 15 MB movies.json, --db-path + F_FULLFSYNC)")
    print("=" * 102)

    def ratio(a, b, higher_better=True):
        if a <= 0 or b <= 0:
            return "-"
        r = (a / b) if higher_better else (b / a)
        return f"{r:.2f}x"

    print(f"{'Metric':<36} {'Keel':>16} {'Rust 1.59':>16} {'Keel vs Rust':>16}")
    print("-" * 102)
    print(f"{'Binary Size (MB)':<36} {keel['binary_mb']:>15.3f}M {rust['binary_mb']:>15.1f}M {ratio(keel['binary_mb'], rust['binary_mb'], False):>16}")
    print(f"{'Disk DB Size (MB)':<36} {keel['db_disk_mb']:>15.2f}M {rust['db_disk_mb']:>15.2f}M {ratio(keel['db_disk_mb'], rust['db_disk_mb'], False):>16}")
    print(f"{'Index 31,944 Docs (ms)':<36} {keel['index']['total_ms']:>14.1f}ms {rust['index']['total_ms']:>14.1f}ms {ratio(keel['index']['total_ms'], rust['index']['total_ms'], False):>16}")
    print(f"{'Index Throughput (docs/s)':<36} {keel['index']['docs_per_sec']:>16,.0f} {rust['index']['docs_per_sec']:>16,.0f} {ratio(keel['index']['docs_per_sec'], rust['index']['docs_per_sec'], True):>16}")
    print(f"{'Index Server CPU (user+sys s)':<36} {keel['index']['server_user_s']+keel['index']['server_sys_s']:>15.3f}s {rust['index']['server_user_s']+rust['index']['server_sys_s']:>15.3f}s {ratio(keel['index']['server_user_s']+keel['index']['server_sys_s'], rust['index']['server_user_s']+rust['index']['server_sys_s'], False):>16}")
    print(f"{'Index Peak RSS (MB)':<36} {keel['index']['server_rss_mb']:>15.1f}M {rust['index']['server_rss_mb']:>15.1f}M {ratio(keel['index']['server_rss_mb'], rust['index']['server_rss_mb'], False):>16}")
    print(f"{'Incremental Upsert 100 Docs (ms)':<36} {keel['incremental']['upsert_100_ms']:>14.1f}ms {rust['incremental']['upsert_100_ms']:>14.1f}ms {ratio(keel['incremental']['upsert_100_ms'], rust['incremental']['upsert_100_ms'], False):>16}")
    print(f"{'Incremental Delete 20 Docs (ms)':<36} {keel['incremental']['delete_20_ms']:>14.1f}ms {rust['incremental']['delete_20_ms']:>14.1f}ms {ratio(keel['incremental']['delete_20_ms'], rust['incremental']['delete_20_ms'], False):>16}")
    print(f"{'Cold Restart + 1st Query (ms)':<36} {keel['restart_ready_ms']:>14.1f}ms {rust['restart_ready_ms']:>14.1f}ms {ratio(keel['restart_ready_ms'], rust['restart_ready_ms'], False):>16}")
    print(f"{'Search Peak RSS (MB)':<36} {keel['concurrent']['server_rss_mb']:>15.1f}M {rust['concurrent']['server_rss_mb']:>15.1f}M {ratio(keel['concurrent']['server_rss_mb'], rust['concurrent']['server_rss_mb'], False):>16}")

    print("\n--- 1-Worker Search Latency (p50 / p99 ms) & Parity ---")
    print(f"{'Scenario':<22} {'Keel p50':>10} {'Rust p50':>10} {'Speedup':>9} {'Keel p99':>10} {'Rust p99':>10} {'EstHits (K/R)':>14} {'Top Hit (Keel | Rust)'}")
    print("-" * 102)
    r_single = {s["name"]: s for s in rust["single"]}
    mismatches = []
    for ks in keel["single"]:
        rs = r_single[ks["name"]]
        est = f"{ks.get('sample_est_hits',0)}/{rs.get('sample_est_hits',0)}"
        print(
            f"{ks['name']:<22} {ks['p50_ms']:>8.3f}ms {rs['p50_ms']:>8.3f}ms "
            f"{ratio(ks['p50_ms'], rs['p50_ms'], False):>9} "
            f"{ks['p99_ms']:>8.3f}ms {rs['p99_ms']:>8.3f}ms "
            f"{est:>14}  {ks['sample_top']} | {rs['sample_top']}"
        )
        if ks.get("sample_top3") != rs.get("sample_top3") or ks.get("sample_est_hits") != rs.get("sample_est_hits"):
            mismatches.append((ks["name"], ks.get("sample_top3"), rs.get("sample_top3"), ks.get("sample_est_hits"), rs.get("sample_est_hits")))
        if ks.get("sample_facets") != rs.get("sample_facets"):
            mismatches.append((ks["name"] + " (facets)", ks.get("sample_facets"), rs.get("sample_facets"), None, None))

    if not mismatches:
        print("PARITY CHECK: 100% EXACT MATCH across all scenarios (top-3 hits, estimatedTotalHits, facets)!")
    else:
        print(f"PARITY DIFFS ({len(mismatches)}):")
        for m in mismatches:
            print(f"  - {m[0]}: Keel={m[1]} (est={m[3]}) vs Rust={m[2]} (est={m[4]})")

    print(f"\n--- {keel['concurrent']['workers']}-Worker Concurrent Search QPS & p99 ---")
    print(f"{'Scenario':<22} {'Keel QPS':>12} {'Rust QPS':>12} {'Speedup':>10} {'Keel p99':>10} {'Rust p99':>10} {'AvgHits (K/R)':>14} {'Errors'}")
    print("-" * 102)
    r_conc = {s["name"]: s for s in rust["concurrent"]["scenarios"]}
    for ks in keel["concurrent"]["scenarios"]:
        rs = r_conc[ks["name"]]
        ah = f"{ks['avg_hits']:.1f}/{rs['avg_hits']:.1f}"
        print(
            f"{ks['name']:<22} {ks['qps']:>12,.0f} {rs['qps']:>12,.0f} "
            f"{ratio(ks['qps'], rs['qps'], True):>10} "
            f"{ks['p99_ms']:>8.2f}ms {rs['p99_ms']:>8.2f}ms "
            f"{ah:>14}  {ks['errors']}/{rs['errors']}"
        )
    print("=" * 102)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--keel-bin", default=os.path.join(ROOT, "build", "keel-meili"))
    ap.add_argument("--rust-bin", default="/opt/homebrew/bin/meilisearch")
    ap.add_argument("--workers", type=int, default=16)
    ap.add_argument("--duration", type=float, default=2.0)
    ap.add_argument("--out", default=os.path.join(BENCH_DIR, "results.json"))
    args = ap.parse_args()

    ensure_movies_json()
    build_meilibench()
    corpus_sha = file_sha256(MOVIES_JSON)

    print("Benchmarking Keel keel-meili ...")
    keel_res = bench_server("keel", args.keel_bin, workers=args.workers, duration=args.duration)
    print("Benchmarking Official Rust meilisearch ...")
    rust_res = bench_server("rust", args.rust_bin, workers=args.workers, duration=args.duration)

    print_comparison(keel_res, rust_res)

    with open(args.out, "w") as f:
        json.dump(
            {
                "corpus_path": MOVIES_JSON,
                "corpus_sha256": corpus_sha,
                "keel": keel_res,
                "rust": rust_res,
            },
            f,
            indent=2,
        )
    print(f"Saved results to {args.out}")


if __name__ == "__main__":
    main()
