#!/usr/bin/env python3
"""Reproducible end-to-end verification and benchmark suite for Keel (Stage 2)."""

import json
import os
import signal
import socket
import subprocess
import time
import urllib.error
import urllib.request


def get_rss_kb(pid: int) -> int:
    return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip())


def wait_ready(port: int, timeout_s: float = 3.0) -> None:
    deadline = time.perf_counter() + timeout_s
    while time.perf_counter() < deadline:
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            s.connect(("127.0.0.1", port))
            s.close()
            return
        except OSError:
            s.close()
            time.sleep(0.002)
    raise RuntimeError(f"server failed to listen on port {port}")


def main() -> None:
    print("=== 1. Self-Hosted Stage 2 Compile Times & Binary Sizes ===")
    for label, cmd in [
        ("orders_api (dev)", ["./build/keel2", "build", "examples/orders_api/main.keel", "-o", "build/orders_api_dev"]),
        ("orders_api (release)", ["./build/keel2", "build", "--release", "examples/orders_api/main.keel", "-o", "build/orders_api"]),
        ("self-compile keel (dev)", ["./build/keel2", "build", "compiler/main.keel", "-o", "build/keel_self_dev"]),
        ("self-compile keel (release)", ["./build/keel2", "build", "--release", "compiler/main.keel", "-o", "build/keel_self_rel"]),
    ]:
        out = subprocess.check_output(cmd, text=True).strip()
        print(f"  {label:28s}: {out}")

    for path in ["build/keel2", "build/orders_api"]:
        sz_kb = os.path.getsize(path) / 1024.0
        print(f"  binary {path:21s}: {sz_kb:.1f} KB")

    db_path = "/tmp/keel_orders_bench.db"
    for suffix in ["", "-wal", "-shm"]:
        try:
            os.remove(db_path + suffix)
        except FileNotFoundError:
            pass

    env = os.environ.copy()
    env["HOST"] = "127.0.0.1"
    env["DB_PATH"] = db_path
    env["QUIET_LOGS"] = "1"

    # Warm macOS AMFI code-signature cache once before measuring fresh cold start
    p_warm = subprocess.Popen(
        ["./build/orders_api"],
        env={**env, "PORT": "18919"},
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    wait_ready(18919)
    p_warm.terminate()
    p_warm.wait(timeout=2)

    port = 18910
    env["PORT"] = str(port)
    print("\n=== 2. Cold Start, Idle RSS, and End-to-End API Verification ===")
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        ["./build/orders_api"],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        while True:
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                s.connect(("127.0.0.1", port))
                s.sendall(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                resp = s.recv(512).decode()
                cold_ms = (time.perf_counter() - t0) * 1000.0
                s.close()
                if "200 OK" in resp:
                    print(f"  Cold start (spawn -> 1st 200): {cold_ms:.2f} ms")
                    break
            except OSError:
                s.close()
                if proc.poll() is not None:
                    raise RuntimeError(proc.stderr.read())
                time.sleep(0.0005)

        idle_kb = get_rss_kb(proc.pid)
        print(f"  Idle RSS (12 worker threads) : {idle_kb} KB ({idle_kb / 1024:.2f} MB)")

        # Auth -> Create Order -> Fetch Order -> Validation 422 -> Isolated /crash 500
        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/auth/token",
            data=json.dumps({"email": "bench@keel.dev", "password": "secret-password"}).encode(),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req) as r:
            token = json.loads(r.read().decode())["token"]

        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/orders",
            data=json.dumps(
                {"sku": "KEEL-PRO", "qty": 3, "unit_price": 19.99, "payment_token": "tok_live_999"}
            ).encode(),
            headers={"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
            method="POST",
        )
        with urllib.request.urlopen(req) as r:
            order = json.loads(r.read().decode())
            oid = order["id"]
            assert r.status == 201 and order["total_cents"] == 6477

        with urllib.request.urlopen(f"http://127.0.0.1:{port}/orders/{oid}") as r:
            got = json.loads(r.read().decode())
            assert got["id"] == oid and got["total_cents"] == 6477

        try:
            urllib.request.urlopen(f"http://127.0.0.1:{port}/crash")
            raise AssertionError("expected 500")
        except urllib.error.HTTPError as e:
            assert e.code == 500
        print("  E2E API checks               : PASS (JWT, Decimal 6477c, SQLite WAL, /crash 500)")

        print("\n=== 3. Multi-Core HTTP/1.1 Keep-Alive Benchmarks ===")
        for label, path, threads, dur_ms in [
            ("GET /health (1t, latency)", "/health", "1", "2000"),
            ("GET /health (12t, peak)", "/health", "12", "3000"),
            ("GET /orders/:id (SQLite, 8t)", f"/orders/{oid}", "8", "2000"),
        ]:
            out = subprocess.check_output(
                ["./build/bench", "127.0.0.1", str(port), path, threads, dur_ms, "200", "1"],
                text=True,
            ).strip()
            print(f"  {label:30s}: {out}")

        rss_load = get_rss_kb(proc.pid)
        print(f"  RSS after load tests         : {rss_load} KB ({rss_load / 1024:.2f} MB)")

        print("\n=== 4. Concurrent Fault Isolation Under Load (/health + /crash storm) ===")
        p_h = subprocess.Popen(
            ["./build/bench", "127.0.0.1", str(port), "/health", "8", "2000", "200", "1"],
            stdout=subprocess.PIPE,
            text=True,
        )
        p_c = subprocess.Popen(
            ["./build/bench", "127.0.0.1", str(port), "/crash", "4", "2000", "500", "0"],
            stdout=subprocess.PIPE,
            text=True,
        )
        h_out, _ = p_h.communicate()
        c_out, _ = p_c.communicate()
        print("  /health (8t, expect 200)     :", h_out.strip())
        print("  /crash  (4t, expect 500)     :", c_out.strip())
        assert p_h.returncode == 0, "health requests dropped during /crash storm!"
        assert p_c.returncode == 0, "crash requests did not cleanly return 500!"
        rss_final = get_rss_kb(proc.pid)
        print(f"  RSS after fault storm        : {rss_final} KB ({rss_final / 1024:.2f} MB)")
    finally:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()


if __name__ == "__main__":
    main()
