#!/usr/bin/env python3
"""Head-to-head TechEmpower Round 23 benchmark harness: Keel vs Rust (Axum) vs Go (fasthttp & net/http)."""
import json
import os
import re
import signal
import subprocess
import sys
import time
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
TE_DIR = os.path.dirname(os.path.abspath(__file__))
DB_PATH = "/tmp/techempower.db"
PIPELINE_LUA = os.path.join(TE_DIR, "pipeline.lua")

DURATION = os.environ.get("TE_DURATION", "5s")
THREADS = os.environ.get("TE_THREADS", "4")
CONNS = os.environ.get("TE_CONNS", "64")

SERVERS = [
    {
        "id": "keel",
        "name": "Keel (native)",
        "cmd": [os.path.join(ROOT, "build", "te_keel")],
        "env": {"PORT": "18080", "TE_DB": DB_PATH},
        "port": 18080,
        "binary": os.path.join(ROOT, "build", "te_keel"),
        "source": os.path.join(TE_DIR, "keel", "main.keel"),
    },
    {
        "id": "rust_axum",
        "name": "Rust (Axum 0.8 + Tokio)",
        "cmd": [os.path.join(ROOT, "build", "te_rust_axum")],
        "env": {"PORT": "18081", "TE_DB": DB_PATH},
        "port": 18081,
        "binary": os.path.join(ROOT, "build", "te_rust_axum"),
        "source": os.path.join(TE_DIR, "rust", "src", "main.rs"),
    },
    {
        "id": "go_fasthttp",
        "name": "Go (fasthttp)",
        "cmd": [os.path.join(ROOT, "build", "te_go")],
        "env": {"PORT": "18082", "TE_DB": DB_PATH, "ENGINE": "fasthttp"},
        "port": 18082,
        "binary": os.path.join(ROOT, "build", "te_go"),
        "source": os.path.join(TE_DIR, "go", "main.go"),
    },
    {
        "id": "go_nethttp",
        "name": "Go (net/http)",
        "cmd": [os.path.join(ROOT, "build", "te_go")],
        "env": {"PORT": "18083", "TE_DB": DB_PATH, "ENGINE": "nethttp"},
        "port": 18083,
        "binary": os.path.join(ROOT, "build", "te_go"),
        "source": os.path.join(TE_DIR, "go", "main.go"),
    },
]

TESTS = [
    ("plaintext", "/plaintext", True),
    ("json", "/json", False),
    ("db", "/db", False),
    ("queries20", "/queries?queries=20", False),
    ("fortunes", "/fortunes", False),
    ("updates20", "/updates?queries=20", False),
]


def parse_latency_ms(val: str) -> float:
    m = re.match(r"([0-9.]+)(us|ms|s)", val.strip())
    if not m:
        return 0.0
    num = float(m.group(1))
    unit = m.group(2)
    if unit == "us":
        return num / 1000.0
    if unit == "ms":
        return num
    return num * 1000.0


def parse_wrk(out: str) -> dict:
    rps = 0.0
    avg_ms = 0.0
    p99_ms = 0.0
    errors = 0

    m_rps = re.search(r"Requests/sec:\s+([0-9.]+)", out)
    if m_rps:
        rps = float(m_rps.group(1))

    m_lat = re.search(r"Latency\s+([0-9.]+(?:us|ms|s))", out)
    if m_lat:
        avg_ms = parse_latency_ms(m_lat.group(1))

    m_p99 = re.search(r"99%\s+([0-9.]+(?:us|ms|s))", out)
    if m_p99:
        p99_ms = parse_latency_ms(m_p99.group(1))

    m_err = re.search(r"Non-2xx or 3xx responses:\s+(\d+)", out)
    if m_err:
        errors += int(m_err.group(1))
    m_serr = re.search(r"Socket errors:.*?read (\d+), write (\d+), timeout (\d+)", out)
    if m_serr:
        errors += sum(int(x) for x in m_serr.groups())

    return {"rps": round(rps, 1), "avg_ms": round(avg_ms, 3), "p99_ms": round(p99_ms, 3), "errors": errors}


def get_rss_mb(pid: int) -> float:
    try:
        out = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip()
        return round(int(out) / 1024.0, 2)
    except Exception:
        return 0.0


def verify_endpoints(port: int) -> None:
    base = f"http://127.0.0.1:{port}"
    with urllib.request.urlopen(base + "/plaintext", timeout=3) as r:
        assert r.status == 200 and r.read() == b"Hello, World!"
    with urllib.request.urlopen(base + "/json", timeout=3) as r:
        assert r.status == 200 and json.loads(r.read())["message"] == "Hello, World!"
    with urllib.request.urlopen(base + "/db", timeout=3) as r:
        d = json.loads(r.read())
        assert r.status == 200 and 1 <= d["id"] <= 10000 and 1 <= d["randomNumber"] <= 10000
    with urllib.request.urlopen(base + "/queries?queries=20", timeout=3) as r:
        arr = json.loads(r.read())
        assert r.status == 200 and len(arr) == 20
    with urllib.request.urlopen(base + "/fortunes", timeout=3) as r:
        html = r.read().decode("utf-8")
        assert r.status == 200
        assert "Additional fortune added at request time." in html
        assert "&lt;script&gt;alert(" in html
        assert "フレームワークのベンチマーク" in html
    with urllib.request.urlopen(base + "/updates?queries=20", timeout=3) as r:
        arr = json.loads(r.read())
        assert r.status == 200 and len(arr) == 20


def run_benchmark():
    results = {
        "meta": {
            "duration": DURATION,
            "threads": int(THREADS),
            "connections": int(CONNS),
            "pipeline_depth": 16,
        },
        "servers": {},
    }

    for srv in SERVERS:
        subprocess.run([sys.executable, os.path.join(TE_DIR, "init_db.py"), DB_PATH], check=True, stdout=subprocess.DEVNULL)
        env = os.environ.copy()
        env.update(srv["env"])
        log_path = f"/tmp/te_{srv['id']}.log"
        log_file = open(log_path, "w")
        proc = subprocess.Popen(srv["cmd"], env=env, stdout=log_file, stderr=subprocess.STDOUT)

        try:
            # Wait for server ready
            for _ in range(50):
                try:
                    urllib.request.urlopen(f"http://127.0.0.1:{srv['port']}/plaintext", timeout=0.5).read()
                    break
                except Exception:
                    time.sleep(0.1)

            verify_endpoints(srv["port"])
            print(f"\n=== Benchmarking {srv['name']} (port {srv['port']}) ===", flush=True)

            srv_res = {
                "name": srv["name"],
                "binary_kb": round(os.path.getsize(srv["binary"]) / 1024.0, 1),
                "source_loc": sum(1 for _ in open(srv["source"])),
                "tests": {},
                "peak_rss_mb": 0.0,
            }

            for test_id, path, pipelined in TESTS:
                url = f"http://127.0.0.1:{srv['port']}{path}"
                # Short 1s warmup
                warm_cmd = ["wrk", "-t2", "-c16", "-d1s"]
                if pipelined:
                    warm_cmd += ["-s", PIPELINE_LUA, url, "--", "16"]
                else:
                    warm_cmd += [url]
                subprocess.run(warm_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

                cmd = ["wrk", f"-t{THREADS}", f"-c{CONNS}", f"-d{DURATION}", "--latency"]
                if pipelined:
                    cmd += ["-s", PIPELINE_LUA, url, "--", "16"]
                else:
                    cmd += [url]
                out = subprocess.check_output(cmd, text=True, stderr=subprocess.STDOUT)
                stats = parse_wrk(out)
                rss = get_rss_mb(proc.pid)
                if rss > srv_res["peak_rss_mb"]:
                    srv_res["peak_rss_mb"] = rss
                srv_res["tests"][test_id] = stats
                print(
                    f"  {test_id:10s}: {stats['rps']:11,.1f} req/s | avg {stats['avg_ms']:6.3f} ms | p99 {stats['p99_ms']:7.3f} ms | err {stats['errors']} | RSS {rss:.2f} MB",
                    flush=True,
                )

            results["servers"][srv["id"]] = srv_res
        finally:
            proc.send_signal(signal.SIGTERM)
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
            log_file.close()

    out_path = os.path.join(TE_DIR, "results.json")
    with open(out_path, "w") as f:
        json.dump(results, f, indent=2)
    print(f"\nSaved TechEmpower results to {out_path}")


if __name__ == "__main__":
    run_benchmark()
