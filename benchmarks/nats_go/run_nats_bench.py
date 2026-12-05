#!/usr/bin/env python3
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


def run_nats_cli_bench(port: int) -> dict:
    url = f"nats://127.0.0.1:{port}"
    # RTT (5 probes)
    rtt_samples = []
    for _ in range(5):
        out = subprocess.check_output([str(NATS_CLI), "-s", url, "rtt"], text=True)
        m = re.search(r":\s*([\d.]+)(µs|us|ms)", out)
        if m:
            val = float(m.group(1))
            if m.group(2) == "ms":
                val *= 1000.0
            rtt_samples.append(val)

    # Official nats bench sub + nats bench pub (300,000 msgs, 128B)
    sub_p = subprocess.Popen(
        [str(NATS_CLI), "-s", url, "bench", "sub", "--no-progress", "--msgs=300000", "--size=128B", "cli.bench"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    time.sleep(0.25)
    pub_out = subprocess.check_output(
        [str(NATS_CLI), "-s", url, "bench", "pub", "--no-progress", "--msgs=300000", "--size=128B", "cli.bench"],
        stderr=subprocess.STDOUT,
        text=True,
    )
    sub_stdout, sub_stderr = sub_p.communicate(timeout=20)
    sub_out = (sub_stdout or "") + "\n" + (sub_stderr or "")

    def parse_rate(txt: str) -> float:
        m = re.search(r"([\d,]+)\s+msgs/sec", txt)
        if not m:
            return 0.0
        return float(m.group(1).replace(",", ""))

    return {
        "rtt_median_us": statistics.median(rtt_samples) if rtt_samples else 0.0,
        "cli_pub_msgs_sec": parse_rate(pub_out),
        "cli_sub_msgs_sec": parse_rate(sub_out),
    }


def bench_server(name: str, bin_path: Path, extra_args: list[str], rounds: int = 3) -> dict:
    port = free_port()
    cmd = [str(bin_path), "-a", "127.0.0.1", "-p", str(port)] + extra_args
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    mon = RssMonitor(proc.pid)
    try:
        wait_port(port)
        mon.start()
        url = f"nats://127.0.0.1:{port}"
        all_rounds = []
        for r in range(rounds):
            out = subprocess.check_output([str(BENCH_BIN), "-url", url], text=True)
            all_rounds.append(json.loads(out))
        cli_res = run_nats_cli_bench(port)
    finally:
        peak_mb = mon.stop()
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

    # Median across rounds per scenario
    scenarios = {}
    for entry in all_rounds[0]:
        sc = entry["scenario"]
        entries = [rnd[i] for rnd in all_rounds for i in range(len(rnd)) if rnd[i]["scenario"] == sc]
        scenarios[sc] = {
            "pub_msg_sec": statistics.median(e["pub_msg_sec"] for e in entries),
            "del_msg_sec": statistics.median(e["del_msg_sec"] for e in entries),
            "total_msg_sec": statistics.median(e["total_msg_sec"] for e in entries),
            "mb_sec": statistics.median(e["mb_sec"] for e in entries),
            "p50_us": statistics.median(e.get("p50_us", 0.0) for e in entries),
            "p99_us": statistics.median(e.get("p99_us", 0.0) for e in entries),
        }

    return {
        "name": name,
        "binary_bytes": bin_path.stat().st_size,
        "peak_rss_mb": peak_mb,
        "cli": cli_res,
        "scenarios": scenarios,
    }


def main():
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 3
    print(f"Building Go natsbench client -> {BENCH_BIN} ...")
    subprocess.check_call(
        ["go", "build", "-o", str(BENCH_BIN), "./cmd/natsbench"],
        cwd=str(CONF_DIR),
    )

    print(f"Benchmarking Go nats-server v2.15.3 ({rounds} rounds)...")
    go_res = bench_server("Go nats-server v2.15.3", GO_BIN, [], rounds=rounds)

    print(f"Benchmarking Keel keel-nats ({rounds} rounds)...")
    keel_res = bench_server("Keel keel-nats", KEEL_BIN, ["-q"], rounds=rounds)

    summary = {"go_nats_server": go_res, "keel_nats": keel_res}
    out_path = ROOT / "benchmarks" / "nats_go" / "results.json"
    out_path.write_text(json.dumps(summary, indent=2))

    print("\n=== HEAD-TO-HEAD NATS BENCHMARK RESULTS (median of", rounds, "rounds) ===")
    print(f"{'Scenario':<22} | {'Go nats-server':>16} | {'Keel keel-nats':>16} | {'Speedup':>9}")
    print("-" * 74)
    for sc in go_res["scenarios"]:
        g = go_res["scenarios"][sc]["del_msg_sec"]
        k = keel_res["scenarios"][sc]["del_msg_sec"]
        ratio = k / g if g > 0 else 0.0
        extra = ""
        if sc.startswith("reqreply"):
            extra = f"  (p50: Go {go_res['scenarios'][sc]['p50_us']:.0f}us vs Keel {keel_res['scenarios'][sc]['p50_us']:.0f}us)"
        print(f"{sc:<22} | {g:>12,.0f}/s | {k:>12,.0f}/s | {ratio:>8.2f}x{extra}")

    print("-" * 74)
    gc = go_res["cli"]
    kc = keel_res["cli"]
    print(f"{'nats bench sub (CLI)':<22} | {gc['cli_sub_msgs_sec']:>12,.0f}/s | {kc['cli_sub_msgs_sec']:>12,.0f}/s | {kc['cli_sub_msgs_sec']/max(gc['cli_sub_msgs_sec'],1):>8.2f}x")
    print(f"{'nats rtt (CLI)':<22} | {gc['rtt_median_us']:>13.1f} us | {kc['rtt_median_us']:>13.1f} us | {gc['rtt_median_us']/max(kc['rtt_median_us'],0.1):>8.2f}x")
    print(f"{'Peak RSS':<22} | {go_res['peak_rss_mb']:>13.2f} MB | {keel_res['peak_rss_mb']:>13.2f} MB | {go_res['peak_rss_mb']/max(keel_res['peak_rss_mb'],0.01):>7.2f}x less")
    print(f"{'Binary Size':<22} | {go_res['binary_bytes']/1e6:>13.2f} MB | {keel_res['binary_bytes']/1e6:>13.2f} MB | {go_res['binary_bytes']/max(keel_res['binary_bytes'],1):>6.1f}x smaller")


if __name__ == "__main__":
    main()
