#!/usr/bin/env python3
"""Head-to-head benchmark: Real upstream Go gothinkster/golang-gin-realworld-example-app vs Keel."""
import json
import os
import re
import signal
import subprocess
import time
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
BENCH_DIR = os.path.dirname(os.path.abspath(__file__))

DURATION = os.environ.get("RW_DURATION", "5s")
THREADS = os.environ.get("RW_THREADS", "4")
CONNS = os.environ.get("RW_CONNS", "64")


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


def http_json(url: str, method: str = "GET", body: dict | None = None, token: str | None = None):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Token {token}"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=5) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8"))


def seed_server(port: int) -> tuple[str, str]:
    base = f"http://127.0.0.1:{port}"
    status, reg = http_json(
        base + "/api/users",
        method="POST",
        body={"user": {"username": "alice", "email": "alice@keel.dev", "password": "secretpassword123"}},
    )
    assert status in (200, 201), f"register failed: {status} {reg}"
    token = reg["user"]["token"]

    tag_sets = [
        ["keel", "backend", "performance"],
        ["golang", "gin", "sqlite"],
        ["rust", "systems", "web"],
        ["database", "sql", "architecture"],
        ["compilers", "arenas", "fibers"],
    ]

    first_slug = ""
    for i in range(1, 26):
        status, art = http_json(
            base + "/api/articles",
            method="POST",
            token=token,
            body={
                "article": {
                    "title": f"Designing High-Throughput Backends Part {i}",
                    "description": f"Deep dive #{i} into zero-GC arena allocation and structured concurrency.",
                    "body": f"Article #{i} body: modern backend services deserve compile-time checked SQL, declarative schemas, and predictable sub-millisecond tail latency without garbage collection pauses.",
                    "tagList": tag_sets[i % len(tag_sets)],
                }
            },
        )
        assert status in (200, 201), f"create article {i} failed: {status} {art}"
        if i == 1:
            first_slug = art["article"]["slug"]

    # Verify all 5 benchmarked endpoints before timing
    st, ping = http_json(base + "/api/ping/")
    assert st == 200 and ping["message"] == "pong"
    st, tags = http_json(base + "/api/tags")
    assert st == 200 and len(tags["tags"]) >= 10
    st, arts = http_json(base + "/api/articles?limit=20")
    assert st == 200 and len(arts["articles"]) == 20 and arts["articlesCount"] == 25
    st, one = http_json(base + f"/api/articles/{first_slug}")
    assert st == 200 and one["article"]["slug"] == first_slug and "body" in one["article"]
    st, me = http_json(base + "/api/user", token=token)
    assert st == 200 and me["user"]["email"] == "alice@keel.dev"

    return token, first_slug


def run_benchmark():
    keel_bin = os.path.join(ROOT, "build", "keel_realworld")
    go_bin = "/tmp/gin-realworld"
    assert os.path.exists(keel_bin), "build/keel_realworld not found"
    assert os.path.exists(go_bin), "/tmp/gin-realworld not found"

    servers = [
        {
            "id": "keel",
            "name": "Keel (keel_realworld)",
            "cmd": [keel_bin],
            "env": {
                "PORT": "18095",
                "DB_PATH": "/tmp/rw_keel.db",
                "MIGRATIONS_DIR": os.path.join(BENCH_DIR, "keel", "migrations"),
            },
            "port": 18095,
            "db": "/tmp/rw_keel.db",
            "binary": keel_bin,
        },
        {
            "id": "go_gin",
            "name": "Go (golang-gin-realworld / Gin + GORM)",
            "cmd": [go_bin],
            "env": {
                "PORT": "18096",
                "DB_PATH": "/tmp/rw_go.db",
                "GIN_MODE": "release",
            },
            "port": 18096,
            "db": "/tmp/rw_go.db",
            "binary": go_bin,
        },
    ]

    results = {"meta": {"duration": DURATION, "threads": int(THREADS), "connections": int(CONNS)}, "servers": {}}

    for srv in servers:
        for suf in ("", "-wal", "-shm"):
            p = srv["db"] + suf
            if os.path.exists(p):
                os.remove(p)

        env = os.environ.copy()
        env.update(srv["env"])
        log_file = open(f"/tmp/rw_{srv['id']}.log", "w")
        proc = subprocess.Popen(srv["cmd"], env=env, stdout=log_file, stderr=subprocess.STDOUT)

        try:
            for _ in range(60):
                try:
                    urllib.request.urlopen(f"http://127.0.0.1:{srv['port']}/api/ping/", timeout=0.5).read()
                    break
                except Exception:
                    time.sleep(0.1)

            token, slug = seed_server(srv["port"])
            print(f"\n=== Benchmarking {srv['name']} ===", flush=True)

            tests = [
                ("ping", "/api/ping/", None),
                ("tags", "/api/tags", None),
                ("articles_list", "/api/articles?limit=20", None),
                ("article_get", f"/api/articles/{slug}", None),
                ("auth_user_jwt", "/api/user", f"Authorization: Token {token}"),
            ]

            srv_res = {
                "name": srv["name"],
                "binary_kb": round(os.path.getsize(srv["binary"]) / 1024.0, 1),
                "tests": {},
                "peak_rss_mb": 0.0,
            }

            for tid, path, hdr in tests:
                url = f"http://127.0.0.1:{srv['port']}{path}"
                warm = ["wrk", "-t2", "-c16", "-d1s"]
                cmd = ["wrk", f"-t{THREADS}", f"-c{CONNS}", f"-d{DURATION}", "--latency"]
                if hdr:
                    warm += ["-H", hdr]
                    cmd += ["-H", hdr]
                warm.append(url)
                cmd.append(url)

                subprocess.run(warm, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                out = subprocess.check_output(cmd, text=True, stderr=subprocess.STDOUT)
                stats = parse_wrk(out)
                rss = get_rss_mb(proc.pid)
                if rss > srv_res["peak_rss_mb"]:
                    srv_res["peak_rss_mb"] = rss
                srv_res["tests"][tid] = stats
                print(
                    f"  {tid:14s}: {stats['rps']:10,.1f} req/s | avg {stats['avg_ms']:6.3f} ms | p99 {stats['p99_ms']:7.3f} ms | err {stats['errors']} | RSS {rss:.2f} MB",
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
    print(f"\nSaved RealWorld results to {out_path}")


if __name__ == "__main__":
    run_benchmark()
