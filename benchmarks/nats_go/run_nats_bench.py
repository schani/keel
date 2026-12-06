#!/usr/bin/env python3
import hashlib
import json
import os
import re
import socket
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CONF_DIR = ROOT / "benchmarks" / "nats_go" / "conformance"
BENCH_BIN = ROOT / "build" / "natsbench"
KEEL_BIN = ROOT / "build" / "keel-nats"
GO_BIN = Path("/opt/homebrew/bin/nats-server")
NATS_CLI = Path("/opt/homebrew/bin/nats")

CLI_SCENARIOS = [
    ("cli_1p_1s", 1, 1, 1_000_000),
    ("cli_1p_4s", 1, 4, 500_000),
    ("cli_1p_8s", 1, 8, 500_000),
    ("cli_1p_16s", 1, 16, 250_000),
    ("cli_4p_4s", 4, 4, 500_000),
]


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(port: int, timeout: float = 5.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                return
        except OSError:
            time.sleep(0.02)
    raise RuntimeError(f"port {port} did not open")


class RssMonitor:
    def __init__(self, pid: int):
        self.pid = pid
        self.peak_kb = 0
        self._stop = threading.Event()
        self._th = threading.Thread(target=self._run, daemon=True)

    def start(self):
        self._th.start()

    def _run(self):
        while not self._stop.is_set():
            try:
                out = subprocess.check_output(
                    ["ps", "-o", "rss=", "-p", str(self.pid)],
                    stderr=subprocess.DEVNULL,
                    text=True,
                ).strip()
                if out:
                    kb = int(out)
                    if kb > self.peak_kb:
                        self.peak_kb = kb
            except Exception:
                pass
            time.sleep(0.05)

    def stop(self) -> float:
        self._stop.set()
        self._th.join(timeout=1.0)
        return self.peak_kb / 1024.0


def parse_nats_cli_stats(txt: str) -> float:
    m = re.search(r"(?:aggregated\s+)?stats:\s*([\d,]+)\s+msgs/sec", txt)
    if m:
        return float(m.group(1).replace(",", ""))
    m = re.search(r"([\d,]+)\s+msgs/sec", txt)
    return float(m.group(1).replace(",", "")) if m else 0.0


def run_cli_rtt(port: int) -> float:
    url = f"nats://127.0.0.1:{port}"
    samples = []
    for _ in range(7):
        out = subprocess.check_output([str(NATS_CLI), "-s", url, "rtt"], text=True)
        m = re.search(r":\s*([\d.]+)(µs|us|ms)", out)
        if m:
            val = float(m.group(1))
            if m.group(2) == "ms":
                val *= 1000.0
            samples.append(val)
    return statistics.median(samples) if samples else 0.0


def run_cli_scenario_once(bin_path: Path, extra_args: list[str], pubs: int, subs: int, msgs: int) -> dict:
    port = free_port()
    cmd = [str(bin_path), "-a", "127.0.0.1", "-p", str(port)] + extra_args
    srv = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    mon = RssMonitor(srv.pid)
    try:
        wait_port(port)
        mon.start()
        url = f"nats://127.0.0.1:{port}"
        sub_p = subprocess.Popen(
            [
                str(NATS_CLI), "-s", url, "bench", "sub", "--no-progress",
                f"--clients={subs}", f"--msgs={msgs}", "--size=128B", "cli.bench",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        time.sleep(0.35)
        t0 = time.perf_counter()
        pub_out = subprocess.check_output(
            [
                str(NATS_CLI), "-s", url, "bench", "pub", "--no-progress",
                f"--clients={pubs}", f"--msgs={msgs}", "--size=128B", "cli.bench",
            ],
            stderr=subprocess.STDOUT,
            text=True,
        )
        sub_stdout, sub_stderr = sub_p.communicate(timeout=45)
        if sub_p.returncode != 0:
            raise RuntimeError(f"nats bench sub exited with {sub_p.returncode}: {sub_stderr}")
        wall = time.perf_counter() - t0
    finally:
        cli_peak_mb = mon.stop()
        srv.terminate()
        try:
            _, _, ru = os.wait4(srv.pid, 0)
        except ChildProcessError:
            ru = None

    sub_out = (sub_stdout or "") + "\n" + (sub_stderr or "")
    deliveries = msgs * subs
    user_ns = (ru.ru_utime * 1e9 / deliveries) if ru else 0.0
    sys_ns = (ru.ru_stime * 1e9 / deliveries) if ru else 0.0
    return {
        "pubs": pubs,
        "subs": subs,
        "msgs": msgs,
        "deliveries": deliveries,
        "cli_pub_msgs_sec": parse_nats_cli_stats(pub_out),
        "cli_sub_agg_msgs_sec": parse_nats_cli_stats(sub_out),
        "wall_sec": wall,
        "peak_rss_mb": cli_peak_mb,
        "user_ns_per_del": user_ns,
        "sys_ns_per_del": sys_ns,
        "total_ns_per_del": user_ns + sys_ns,
    }


def bench_server(name: str, bin_path: Path, extra_args: list[str], rounds: int = 3) -> dict:
    # 1. Run Go nats.go benchmark suite + RTT under a single monitored server
    port = free_port()
    cmd = [str(bin_path), "-a", "127.0.0.1", "-p", str(port)] + extra_args
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    mon = RssMonitor(proc.pid)
    try:
        wait_port(port)
        mon.start()
        url = f"nats://127.0.0.1:{port}"
        all_rounds = []
        for _ in range(rounds):
            out = subprocess.check_output([str(BENCH_BIN), "-url", url], text=True)
            all_rounds.append(json.loads(out))
        rtt_us = run_cli_rtt(port)
    finally:
        suite_peak_mb = mon.stop()
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

    scenarios = {}
    for entry in all_rounds[0]:
        sc = entry["scenario"]
        entries = [rnd[i] for rnd in all_rounds for i in range(len(rnd)) if rnd[i]["scenario"] == sc]
        rec = {
            "pub_msg_sec": statistics.median(e["pub_msg_sec"] for e in entries),
            "del_msg_sec": statistics.median(e["del_msg_sec"] for e in entries),
            "total_msg_sec": statistics.median(e["total_msg_sec"] for e in entries),
            "mb_sec": statistics.median(e["mb_sec"] for e in entries),
            "raw_del_msg_sec": [e["del_msg_sec"] for e in entries],
        }
        if any(e.get("p50_us", 0.0) > 0 for e in entries):
            rec["p50_us"] = statistics.median(e.get("p50_us", 0.0) for e in entries)
            rec["p99_us"] = statistics.median(e.get("p99_us", 0.0) for e in entries)
        scenarios[sc] = rec

    # 2. Run official `nats bench` CLI multi-subscriber suite with fresh-process wait4 CPU accounting
    cli_scenarios = {}
    cli_peak_mb = 0.0
    for sc_name, pubs, subs, msgs in CLI_SCENARIOS:
        runs = [run_cli_scenario_once(bin_path, extra_args, pubs, subs, msgs) for _ in range(rounds)]
        sc_peak = max(r["peak_rss_mb"] for r in runs)
        if sc_peak > cli_peak_mb:
            cli_peak_mb = sc_peak
        cli_scenarios[sc_name] = {
            "pubs": pubs,
            "subs": subs,
            "msgs": msgs,
            "deliveries": msgs * subs,
            "cli_pub_msgs_sec": statistics.median(r["cli_pub_msgs_sec"] for r in runs),
            "cli_sub_agg_msgs_sec": statistics.median(r["cli_sub_agg_msgs_sec"] for r in runs),
            "wall_sec": statistics.median(r["wall_sec"] for r in runs),
            "peak_rss_mb": sc_peak,
            "user_ns_per_del": statistics.median(r["user_ns_per_del"] for r in runs),
            "sys_ns_per_del": statistics.median(r["sys_ns_per_del"] for r in runs),
            "total_ns_per_del": statistics.median(r["total_ns_per_del"] for r in runs),
        }

    return {
        "name": name,
        "binary_path": str(bin_path),
        "binary_bytes": bin_path.stat().st_size,
        "binary_sha256": sha256_file(bin_path),
        "rounds": rounds,
        "suite_peak_rss_mb": suite_peak_mb,
        "cli_peak_rss_mb": cli_peak_mb,
        "peak_rss_mb": max(suite_peak_mb, cli_peak_mb),
        "cli": {
            "rtt_median_us": rtt_us,
            "scenarios": cli_scenarios,
        },
        "scenarios": scenarios,
    }


def main():
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 3
    go_ver = subprocess.check_output([str(GO_BIN), "-v"], text=True).strip()
    print(f"Building Go natsbench client -> {BENCH_BIN} ...")
    subprocess.check_call(
        ["go", "build", "-o", str(BENCH_BIN), "./cmd/natsbench"],
        cwd=str(CONF_DIR),
    )

    print(f"Benchmarking Go {go_ver} ({rounds} rounds)...")
    go_res = bench_server(f"Go {go_ver}", GO_BIN, [], rounds=rounds)

    print(f"Benchmarking Keel keel-nats ({rounds} rounds)...")
    keel_res = bench_server("Keel keel-nats", KEEL_BIN, ["-q"], rounds=rounds)

    summary = {"go_nats_server": go_res, "keel_nats": keel_res}
    out_path = ROOT / "benchmarks" / "nats_go" / "results.json"
    out_path.write_text(json.dumps(summary, indent=2))

    print(f"\n=== 1. Go nats.go Benchmark Suite (deliveries/sec, median of {rounds} rounds) ===")
    print(f"{'Scenario':<22} | {'Go nats-server':>16} | {'Keel keel-nats':>16} | {'Speedup':>9}")
    print("-" * 74)
    for sc in go_res["scenarios"]:
        g = go_res["scenarios"][sc]["del_msg_sec"]
        k = keel_res["scenarios"][sc]["del_msg_sec"]
        ratio = k / g if g > 0 else 0.0
        extra = ""
        if "p50_us" in go_res["scenarios"][sc]:
            extra = (
                f"  (p50/p99: Go {go_res['scenarios'][sc]['p50_us']:.0f}/{go_res['scenarios'][sc]['p99_us']:.0f}us"
                f" vs Keel {keel_res['scenarios'][sc]['p50_us']:.0f}/{keel_res['scenarios'][sc]['p99_us']:.0f}us)"
            )
        print(f"{sc:<22} | {g:>12,.0f}/s | {k:>12,.0f}/s | {ratio:>8.2f}x{extra}")

    print(f"\n=== 2. Official `nats bench` CLI Multi-Sub Suite + Server CPU (median of {rounds} rounds) ===")
    print(f"{'Scenario':<12} | {'Go Agg Sub/s':>14} | {'Keel Agg Sub/s':>14} | {'Speedup':>7} | {'Go CPU/del':>12} | {'Keel CPU/del':>12} | {'CPU Eff':>7}")
    print("-" * 96)
    for sc, g in go_res["cli"]["scenarios"].items():
        k = keel_res["cli"]["scenarios"][sc]
        gr = g["cli_sub_agg_msgs_sec"]
        kr = k["cli_sub_agg_msgs_sec"]
        sp = kr / gr if gr > 0 else 0.0
        gc = g["total_ns_per_del"]
        kc = k["total_ns_per_del"]
        ce = gc / kc if kc > 0 else 0.0
        print(
            f"{sc:<12} | {gr:>12,.0f}/s | {kr:>12,.0f}/s | {sp:>6.2f}x | "
            f"{gc:>9.1f} ns | {kc:>9.1f} ns | {ce:>6.2f}x"
        )
        print(
            f"{'  (user/sys)':<12} | {'':>14} | {'':>14} | {'':>7} | "
            f"{g['user_ns_per_del']:>4.0f}u/{g['sys_ns_per_del']:>4.0f}s | "
            f"{k['user_ns_per_del']:>4.0f}u/{k['sys_ns_per_del']:>4.0f}s |"
        )

    print("\n=== 3. Latency, Memory & Binary ===")
    g_rtt = go_res["cli"]["rtt_median_us"]
    k_rtt = keel_res["cli"]["rtt_median_us"]
    print(f"{'nats rtt (CLI)':<22} | {g_rtt:>13.1f} us | {k_rtt:>13.1f} us | {g_rtt/max(k_rtt,0.1):>8.2f}x")
    print(f"{'Suite Peak RSS':<22} | {go_res['suite_peak_rss_mb']:>13.2f} MB | {keel_res['suite_peak_rss_mb']:>13.2f} MB | {go_res['suite_peak_rss_mb']/max(keel_res['suite_peak_rss_mb'],0.01):>7.2f}x less")
    print(f"{'CLI Peak RSS':<22} | {go_res['cli_peak_rss_mb']:>13.2f} MB | {keel_res['cli_peak_rss_mb']:>13.2f} MB | {go_res['cli_peak_rss_mb']/max(keel_res['cli_peak_rss_mb'],0.01):>7.2f}x less")
    print(f"{'Binary Size':<22} | {go_res['binary_bytes']/1e6:>13.2f} MB | {keel_res['binary_bytes']/1e6:>13.2f} MB | {go_res['binary_bytes']/max(keel_res['binary_bytes'],1):>6.1f}x smaller")


if __name__ == "__main__":
    main()
