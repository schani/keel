#!/usr/bin/env python3
"""Head-to-head benchmark: Real upstream Rust svenstaro/miniserve v0.35.0 (Actix-web) vs Keel keelserve."""
import json
import os
import re
import shutil
import signal
import subprocess
import time
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
BENCH_DIR = os.path.dirname(os.path.abspath(__file__))
SERVE_ROOT = "/tmp/keel_miniserve_fixture"

DURATION = os.environ.get("MS_DURATION", "5s")
THREADS = os.environ.get("MS_THREADS", "4")
CONNS = os.environ.get("MS_CONNS", "64")


def create_fixture(root: str) -> None:
    if os.path.exists(root):
        shutil.rmtree(root)
    os.makedirs(os.path.join(root, "assets"), exist_ok=True)
    os.makedirs(os.path.join(root, "docs"), exist_ok=True)

    # 1 KB text file
    with open(os.path.join(root, "small.txt"), "w") as f:
        f.write(("Keel static file benchmark payload 0123456789abcdef\n" * 21)[:1024])

    # 32 KB JSON/JS asset
    with open(os.path.join(root, "assets", "bundle.js"), "w") as f:
        chunk = "export function compute(x){return (x*31+7)%65535;}\n"
        f.write((chunk * 700)[:32768])

    # Additional files so directory listing has 20 realistic entries
    for i in range(1, 19):
        with open(os.path.join(root, f"doc_{i:02d}.md"), "w") as f:
            f.write(f"# Document {i}\nSample markdown document #{i} for directory index rendering.\n")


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
    rps = float(re.search(r"Requests/sec:\s+([0-9.]+)", out).group(1))
    avg_ms = parse_latency_ms(re.search(r"Latency\s+([0-9.]+(?:us|ms|s))", out).group(1))
    p99_ms = parse_latency_ms(re.search(r"99%\s+([0-9.]+(?:us|ms|s))", out).group(1))
    errors = 0
    m_err = re.search(r"Non-2xx or 3xx responses:\s+(\d+)", out)
    if m_err:
        errors += int(m_err.group(1))
    return {"rps": round(rps, 1), "avg_ms": round(avg_ms, 3), "p99_ms": round(p99_ms, 3), "errors": errors}


def get_rss_mb(pid: int) -> float:
    try:
        out = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip()
        return round(int(out) / 1024.0, 2)
    except Exception:
        return 0.0


def run_benchmark():
    create_fixture(SERVE_ROOT)
    miniserve_bin = shutil.which("miniserve")
    assert miniserve_bin, "miniserve binary not found in PATH"
    keelserve_bin = os.path.join(ROOT, "build", "keelserve")
    assert os.path.exists(keelserve_bin), "build/keelserve not built"

    servers = [
        {
            "id": "keel",
            "name": "Keel (keelserve)",
            "cmd": [keelserve_bin, SERVE_ROOT],
            "env": {"PORT": "18090"},
            "port": 18090,
            "binary": keelserve_bin,
        },
        {
            "id": "rust_miniserve",
            "name": "Rust (miniserve 0.35.0 / Actix-web)",
            "cmd": [miniserve_bin, "-i", "127.0.0.1", "-p", "18091", "-q", SERVE_ROOT],
            "env": {},
            "port": 18091,
            "binary": miniserve_bin,
        },
    ]

    tests = [
        ("file_1kb", "/small.txt"),
        ("file_32kb", "/assets/bundle.js"),
        ("dir_listing", "/"),
    ]

    results = {"meta": {"duration": DURATION, "threads": int(THREADS), "connections": int(CONNS)}, "servers": {}}

    for srv in servers:
        env = os.environ.copy()
        env.update(srv["env"])
        log_file = open(f"/tmp/ms_{srv['id']}.log", "w")
        proc = subprocess.Popen(srv["cmd"], env=env, stdout=log_file, stderr=subprocess.STDOUT)
        try:
            for _ in range(50):
                try:
                    urllib.request.urlopen(f"http://127.0.0.1:{srv['port']}/small.txt", timeout=0.5).read()
                    break
                except Exception:
                    time.sleep(0.1)

            # Verify identical served payloads & directory listing
            with urllib.request.urlopen(f"http://127.0.0.1:{srv['port']}/small.txt", timeout=3) as r:
                assert r.status == 200 and len(r.read()) == 1024
            with urllib.request.urlopen(f"http://127.0.0.1:{srv['port']}/assets/bundle.js", timeout=3) as r:
                assert r.status == 200 and len(r.read()) == 32768
            with urllib.request.urlopen(f"http://127.0.0.1:{srv['port']}/", timeout=3) as r:
                body = r.read().decode("utf-8", errors="ignore")
                assert r.status == 200 and "small.txt" in body and "doc_18.md" in body

            print(f"\n=== Benchmarking {srv['name']} ===", flush=True)
            srv_res = {
                "name": srv["name"],
                "binary_kb": round(os.path.getsize(os.path.realpath(srv["binary"])) / 1024.0, 1),
                "tests": {},
                "peak_rss_mb": 0.0,
            }

            for tid, path in tests:
                url = f"http://127.0.0.1:{srv['port']}{path}"
                subprocess.run(["wrk", "-t2", "-c16", "-d1s", url], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                out = subprocess.check_output(
                    ["wrk", f"-t{THREADS}", f"-c{CONNS}", f"-d{DURATION}", "--latency", url],
                    text=True,
                    stderr=subprocess.STDOUT,
                )
                stats = parse_wrk(out)
                rss = get_rss_mb(proc.pid)
                if rss > srv_res["peak_rss_mb"]:
                    srv_res["peak_rss_mb"] = rss
                srv_res["tests"][tid] = stats
                print(
                    f"  {tid:12s}: {stats['rps']:10,.1f} req/s | avg {stats['avg_ms']:6.3f} ms | p99 {stats['p99_ms']:7.3f} ms | err {stats['errors']} | RSS {rss:.2f} MB",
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

    out_path = os.path.join(BENCH_DIR, "results.json")
    with open(out_path, "w") as f:
        json.dump(results, f, indent=2)
    print(f"\nSaved miniserve results to {out_path}")


if __name__ == "__main__":
    run_benchmark()
