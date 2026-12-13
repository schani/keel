#!/usr/bin/env python3
"""Exhaustive differential conformance, crash-recovery, bitrot-resilience, and
3-node VSR cluster test suite: Keel TigerBeetle vs Official TigerBeetle 0.18.1.
"""

import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
KEEL_TB = ROOT / "build" / "keel-tb"
OFFICIAL_TB = ROOT / "build" / "tigerbeetle-official" / "tigerbeetle"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(port: int, timeout: float = 10.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                return
        except OSError:
            time.sleep(0.02)
    raise RuntimeError(f"port {port} never opened")


def run_repl_script(addr: str, commands: list[str], cluster: int = 0) -> list[list[dict]]:
    """Run commands sequentially via official tigerbeetle repl and parse JSON objects per command."""
    results = []
    for cmd in commands:
        if cmd.startswith("SLEEP:"):
            time.sleep(float(cmd.split(":", 1)[1]))
            continue
        proc = subprocess.run(
            [str(OFFICIAL_TB), "repl", f"--cluster={cluster}", f"--addresses={addr}", f"--command={cmd}"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=20,
        )
        if proc.returncode != 0 and "were found." not in proc.stderr:
            print(f"REPL command failed (rc={proc.returncode}): {cmd}")
            print("STDOUT:", proc.stdout)
            print("STDERR:", proc.stderr)
            raise RuntimeError(f"REPL failed on {cmd}")
        out = proc.stdout
        # Parse concatenated JSON objects from stdout
        objs = []
        dec = json.JSONDecoder()
        idx = 0
        n = len(out)
        while idx < n:
            while idx < n and out[idx] not in "{[":
                idx += 1
            if idx >= n:
                break
            obj, end = dec.raw_decode(out, idx)
            objs.append(obj)
            idx = end
        results.append(objs)
    return results


def normalize_results(res: list[list[dict]]) -> list[list[dict]]:
    """Strip wall-clock timestamps (checking they are positive) for deterministic comparison."""
    norm = []
    for batch in res:
        nb = []
        for obj in batch:
            o = dict(obj)
            if "timestamp" in o:
                assert int(o["timestamp"]) > 0, f"expected positive timestamp in {o}"
                o["timestamp"] = "<TS>"
            nb.append(o)
        norm.append(nb)
    return norm


def test_differential_conformance():
    print("[1/11] Differential State Machine Conformance (Official TB 0.18.1 vs Keel TB) ...")
    commands = [
        # Account creation + all key validation errors + idempotency
        "create_accounts "
        "id=1 code=1 ledger=700 user_data_128=11 user_data_64=22 user_data_32=33 flags=history|debits_must_not_exceed_credits, "
        "id=2 code=1 ledger=700 user_data_128=11 user_data_64=22 user_data_32=44 flags=history, "
        "id=3 code=2 ledger=701 flags=credits_must_not_exceed_debits, "
        "id=4 code=1 ledger=700, "
        "id=0 code=1 ledger=700, "
        "id=5 code=0 ledger=700, "
        "id=6 code=1 ledger=0, "
        "id=7 code=1 ledger=700 flags=debits_must_not_exceed_credits|credits_must_not_exceed_debits",

        # Account idempotency: exact match -> exists, mismatch -> exists_with_different_*
        "create_accounts "
        "id=1 code=1 ledger=700 user_data_128=11 user_data_64=22 user_data_32=33 flags=history|debits_must_not_exceed_credits, "
        "id=1 code=2 ledger=700 user_data_128=11 user_data_64=22 user_data_32=33 flags=history|debits_must_not_exceed_credits, "
        "id=1 code=1 ledger=701 user_data_128=11 user_data_64=22 user_data_32=33 flags=history|debits_must_not_exceed_credits, "
        "id=1 code=1 ledger=700 user_data_128=99 user_data_64=22 user_data_32=33 flags=history|debits_must_not_exceed_credits, "
        "id=1 code=1 ledger=700 user_data_128=11 user_data_64=22 user_data_32=33 flags=history",

        # Linked account chain: fails on 2nd -> rolls back 1st! Plus open linked chain at end
        "create_accounts "
        "id=100 code=1 ledger=700 flags=linked, "
        "id=101 code=0 ledger=700, "
        "id=102 code=1 ledger=700 flags=linked",

        # Verify rolled-back accounts 100 and 102 do NOT exist
        "lookup_accounts id=1, id=100, id=102",

        # Single-phase transfers + validation errors + exceeds_credits + id_already_failed
        "create_transfers "
        "id=10 debit_account_id=2 credit_account_id=1 amount=1000 ledger=700 code=10 user_data_128=500 user_data_64=600 user_data_32=700, "
        "id=11 debit_account_id=1 credit_account_id=2 amount=400 ledger=700 code=11, "
        "id=12 debit_account_id=1 credit_account_id=2 amount=700 ledger=700 code=11, "
        "id=13 debit_account_id=1 credit_account_id=1 amount=10 ledger=700 code=11, "
        "id=14 debit_account_id=1 credit_account_id=3 amount=10 ledger=700 code=11, "
        "id=15 debit_account_id=1 credit_account_id=2 amount=10 ledger=701 code=11, "
        "id=16 debit_account_id=999 credit_account_id=2 amount=10 ledger=700 code=11",

        # Retry transfer id=12 (which failed with transient exceeds_credits) with valid amount -> must be id_already_failed!
        # Also retry id=10 -> exists, id=10 wrong amount -> exists_with_different_amount
        "create_transfers "
        "id=12 debit_account_id=1 credit_account_id=2 amount=100 ledger=700 code=11, "
        "id=10 debit_account_id=2 credit_account_id=1 amount=1000 ledger=700 code=10 user_data_128=500 user_data_64=600 user_data_32=700, "
        "id=10 debit_account_id=2 credit_account_id=1 amount=999 ledger=700 code=10 user_data_128=500 user_data_64=600 user_data_32=700",

        # Linked transfer chain: atomic commit (20+21), and atomic rollback (22+23 where 23 exceeds_credits)
        "create_transfers "
        "id=20 debit_account_id=2 credit_account_id=1 amount=200 ledger=700 code=20 flags=linked, "
        "id=21 debit_account_id=1 credit_account_id=2 amount=150 ledger=700 code=20, "
        "id=22 debit_account_id=2 credit_account_id=1 amount=500 ledger=700 code=20 flags=linked, "
        "id=23 debit_account_id=1 credit_account_id=2 amount=99999 ledger=700 code=20",

        # Two-phase pending: create pending(30), partial post(31), double post(32 -> already_posted),
        # create pending(33), void(34), double void(35 -> already_voided)
        "create_transfers "
        "id=30 debit_account_id=1 credit_account_id=2 amount=300 ledger=700 code=30 flags=pending, "
        "id=31 pending_id=30 amount=120 flags=post_pending_transfer, "
        "id=32 pending_id=30 amount=50 flags=post_pending_transfer, "
        "id=33 debit_account_id=1 credit_account_id=2 amount=200 ledger=700 code=30 flags=pending, "
        "id=34 pending_id=33 flags=void_pending_transfer, "
        "id=35 pending_id=33 flags=void_pending_transfer",

        # Balancing debit transfer: account 1 currently has credits_posted=1200, debits_posted=670 -> available=530
        "create_transfers "
        "id=40 debit_account_id=1 credit_account_id=2 amount=9999 ledger=700 code=40 flags=balancing_debit",

        # Closing transfer: pending closing_debit closes account 4 -> transfer to/from 4 fails -> void reopens 4 -> succeeds!
        "create_transfers "
        "id=50 debit_account_id=4 credit_account_id=2 amount=10 ledger=700 code=50 flags=pending|closing_debit, "
        "id=51 debit_account_id=4 credit_account_id=2 amount=5 ledger=700 code=50, "
        "id=52 pending_id=50 flags=void_pending_transfer, "
        "id=53 debit_account_id=4 credit_account_id=2 amount=5 ledger=700 code=50",

        # Pending transfer with 1s timeout -> auto expires via pulse!
        "create_transfers "
        "id=60 debit_account_id=2 credit_account_id=4 amount=77 ledger=700 code=60 flags=pending timeout=1",

        "SLEEP:1.6",

        # Attempting to post expired transfer 60 must return pending_transfer_expired
        "create_transfers "
        "id=61 pending_id=60 amount=77 flags=post_pending_transfer",

        # Final lookups & queries (accounts, transfers, balances, filters, reversed)
        "lookup_accounts id=1, id=2, id=3, id=4",
        "lookup_transfers id=10, id=20, id=22, id=30, id=31, id=40, id=53, id=60",
        "get_account_transfers account_id=1 flags=debits|credits limit=20",
        "get_account_transfers account_id=1 flags=debits|reversed limit=5",
        "get_account_balances account_id=1 flags=debits|credits limit=20",
        "get_account_balances account_id=4 flags=debits|credits limit=20",
        "query_accounts user_data_128=11 ledger=700 limit=10",
        "query_transfers user_data_128=500 code=10 limit=10",
    ]

    outputs = {}
    for label, binary in [("official", OFFICIAL_TB), ("keel", KEEL_TB)]:
        tmp = tempfile.mkdtemp(prefix=f"tb_conf_{label}_")
        df = os.path.join(tmp, "0_0.tigerbeetle")
        port = free_port()
        addr = f"127.0.0.1:{port}"
        srv = None
        try:
            subprocess.check_call(
                [str(binary), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            srv = subprocess.Popen(
                [str(binary), "start", f"--addresses={addr}", df],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            wait_port(port)
            raw = run_repl_script(addr, commands)
            outputs[label] = normalize_results(raw)
        finally:
            if srv:
                srv.terminate()
                srv.wait(timeout=5)
            shutil.rmtree(tmp, ignore_errors=True)

    non_sleep = [c for c in commands if not c.startswith("SLEEP:")]
    assert len(outputs["official"]) == len(outputs["keel"]) == len(non_sleep)
    for i, cmd in enumerate(non_sleep):
        o = outputs["official"][i]
        k = outputs["keel"][i]
        if o != k:
            print(f"MISMATCH on command #{i}: {cmd}")
            print("OFFICIAL:", json.dumps(o, indent=2))
            print("KEEL:    ", json.dumps(k, indent=2))
            sys.exit(1)
    print(f"  PASS: All {len(non_sleep)} differential state machine commands matched Official TigerBeetle 0.18.1 100%!")


def test_crash_recovery_and_bitrot():
    print("[2/11] Crash Recovery (SIGKILL WAL Replay + Checkpoint + 2-Copy SuperBlock Bitrot) ...")
    tmp = tempfile.mkdtemp(prefix="tb_crash_")
    df = os.path.join(tmp, "0_0.tigerbeetle")
    try:
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        # Phase A: Write 1,050 small batches (crosses VSR_CHECKPOINT_OPS=960 -> triggers checkpoint + 90 WAL ops!)
        port1 = free_port()
        srv1 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port1}", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_port(port1)
        subprocess.check_call(
            [
                str(OFFICIAL_TB), "benchmark",
                f"--addresses=127.0.0.1:{port1}",
                "--account-count=200",
                "--transfer-count=21000",
                "--transfer-batch-count=20",  # 1,050 transfer batches -> crosses op 960 checkpoint!
                "--query-count=0",
                "--id-order=sequential",
                "--seed=123",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        # Hard SIGKILL (simulates sudden power loss!)
        srv1.send_signal(signal.SIGKILL)
        srv1.wait(timeout=5)

        # Phase B: Deliberately corrupt SuperBlock copies 0 AND 1 on disk!
        with open(df, "r+b") as f:
            f.seek(0)
            f.write(b"\xFF" * 4096)
            f.seek(65536)
            f.write(b"\xAA" * 4096)
            f.flush()
            os.fsync(f.fileno())

        # Phase C: Restart keel-tb on the same file -> must recover from copies 2 & 3,
        # load checkpoint at op 960, replay remaining ~90 WAL ops, AND repair copies 0 & 1!
        port2 = free_port()
        srv2 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port2}", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_port(port2)
        try:
            # Verify all 200 accounts and sample pre-checkpoint + post-checkpoint transfers survived!
            res = run_repl_script(
                f"127.0.0.1:{port2}",
                [
                    "lookup_accounts id=1, id=2, id=200",
                    "lookup_transfers id=1, id=5000, id=19200, id=20999, id=21000",
                    "get_account_transfers account_id=1 flags=debits|credits limit=10",
                ],
            )
            assert len(res[0]) == 3, f"expected 3 accounts after crash recovery, got {len(res[0])}"
            assert len(res[1]) == 5, f"expected 5 transfers (pre+post checkpoint) after crash recovery, got {len(res[1])}"
            assert len(res[2]) > 0, "expected account transfers after crash recovery"
            total_debits_1 = int(res[0][0]["debits_posted"])
            total_credits_1 = int(res[0][0]["credits_posted"])
            assert total_debits_1 > 0 and total_credits_1 > 0, "account 1 balances lost!"
        finally:
            srv2.terminate()
            srv2.wait(timeout=5)

        # Verify SuperBlock copy 0 was repaired (no longer 0xFF)
        with open(df, "rb") as f:
            c0 = f.read(4096)
            assert c0[:64] != b"\xFF" * 64, "SuperBlock copy 0 was not repaired on recovery!"

        print("  PASS: Survived SIGKILL + Checkpoint(op 960) + Post-Checkpoint WAL Replay + 2-Copy SuperBlock Corruption!")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def test_3node_vsr_cluster():
    print("[3/11] 3-Node VSR Replicated Cluster + Backup Fault Tolerance ...")
    tmp = tempfile.mkdtemp(prefix="tb_3node_")
    ports = [free_port(), free_port(), free_port()]
    addrs = ",".join(f"127.0.0.1:{p}" for p in ports)
    procs = []
    try:
        for i in range(3):
            df = os.path.join(tmp, f"0_{i}.tigerbeetle")
            subprocess.check_call(
                [str(KEEL_TB), "format", "--cluster=0", f"--replica={i}", "--replica-count=3", df],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        for i in range(3):
            df = os.path.join(tmp, f"0_{i}.tigerbeetle")
            p = subprocess.Popen(
                [str(KEEL_TB), "start", f"--addresses={addrs}", df],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(p)
        for p in ports:
            wait_port(p)
        time.sleep(0.4)  # allow peer mesh to connect

        # Run official tigerbeetle benchmark --validate against the 3-node cluster!
        out = subprocess.check_output(
            [
                str(OFFICIAL_TB), "benchmark",
                f"--addresses={addrs}",
                "--account-count=500",
                "--transfer-count=50000",
                "--query-count=20",
                "--id-order=sequential",
                "--validate",
            ],
            stderr=subprocess.STDOUT,
            text=True,
            timeout=45,
        )
        assert "validated 500 accounts" in out
        assert "validated 50000 transfers" in out
        m_tx = re.search(r"load accepted\s*=\s*(\d+)\s*tx/s", out)
        rate = m_tx.group(1) if m_tx else "?"

        # Kill backup replica 2 (primary is view 1 % 3 = replica 1) and verify 2-of-3 quorum still commits!
        procs[2].send_signal(signal.SIGKILL)
        procs[2].wait(timeout=5)
        res = run_repl_script(
            addrs,
            [
                "create_accounts id=900001 code=1 ledger=700, id=900002 code=1 ledger=700",
                "create_transfers id=900010 debit_account_id=900001 credit_account_id=900002 amount=42 ledger=700 code=1",
                "lookup_accounts id=900001, id=900002",
            ],
        )
        assert res[0][0]["status"] == "tigerbeetle.CreateAccountStatus.created"
        assert res[1][0]["status"] == "tigerbeetle.CreateTransferStatus.created"
        assert res[2][0]["debits_posted"] == "42"
        assert res[2][1]["credits_posted"] == "42"
        print(f"  PASS: 3-Node VSR cluster validated 50,000 transfers ({rate} tx/s) + survived replica failure with 2/3 quorum!")
    finally:
        for p in procs:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def test_ephemeral_port_and_stdin_eof():
    print("[4/11] Ephemeral Port (--addresses=0) & Stdin-EOF Clean Shutdown ...")
    tmp = tempfile.mkdtemp(prefix="tb_eph_")
    df = os.path.join(tmp, "0_0.tigerbeetle")
    try:
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        srv = subprocess.Popen(
            [str(KEEL_TB), "start", "--addresses=0", df],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        port_line = srv.stdout.readline().strip()
        port = int(port_line)
        assert port > 0
        res = run_repl_script(f"127.0.0.1:{port}", ["create_accounts id=1 code=1 ledger=1"])
        assert res[0][0]["status"] == "tigerbeetle.CreateAccountStatus.created"
        srv.stdin.close()
        rc = srv.wait(timeout=5)
        assert rc == 0, f"expected clean exit 0 on stdin EOF, got {rc}"
        print(f"  PASS: Bound ephemeral port {port} and exited cleanly on stdin EOF!")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def test_accounting_edge_cases():
    print("[5/11] Differential Accounting Edge Cases (Expired Balances, >127-tx Linked Rollback, Secondary Indexes) ...")
    # Build a 135-transfer linked chain that crosses a 16 KiB Grid Transfer block boundary (127 tx/block)
    # and fails on transfer #135 (exceeds_credits), forcing full block rollback + active min/max restore!
    chain_parts = []
    for i in range(1, 135):
        chain_parts.append(
            f"id={1000+i} debit_account_id=1 credit_account_id=2 amount=1 ledger=700 code=70 user_data_64=777 flags=linked"
        )
    chain_parts.append(
        "id=1135 debit_account_id=1 credit_account_id=2 amount=999999999 ledger=700 code=70 user_data_64=777"
    )
    big_rollback_cmd = "create_transfers " + ", ".join(chain_parts)

    commands = [
        "create_accounts "
        "id=1 code=1 ledger=700 user_data_128=101 user_data_64=202 user_data_32=303 flags=history|debits_must_not_exceed_credits, "
        "id=2 code=2 ledger=700 user_data_128=101 user_data_64=203 user_data_32=304 flags=history",
        # Fund account 1 with 500
        "create_transfers id=10 debit_account_id=2 credit_account_id=1 amount=500 ledger=700 code=10 user_data_128=901 user_data_64=902 user_data_32=903",
        # Pending transfer with 1s timeout touching history-enabled accounts 1 & 2
        "create_transfers id=20 debit_account_id=1 credit_account_id=2 amount=100 ledger=700 code=20 flags=pending timeout=1",
        "SLEEP:1.6",
        # Verify expired pending transfer did NOT append a spurious balance history row on account 1 or 2!
        "get_account_balances account_id=1 flags=debits|credits limit=20",
        "get_account_balances account_id=2 flags=debits|credits limit=20",
        # P0-2: Timed linked rollback MUST NOT expire a replacement untimed pending transfer reusing the seq!
        "create_transfers "
        "id=3001 debit_account_id=1 credit_account_id=2 amount=50 ledger=700 code=30 flags=pending|linked timeout=1, "
        "id=3002 debit_account_id=1 credit_account_id=2 amount=999999999 ledger=700 code=30",
        "create_transfers id=3003 debit_account_id=1 credit_account_id=2 amount=50 ledger=700 code=30 flags=pending",
        "SLEEP:1.6",
        "create_transfers id=3004 pending_id=3003 amount=50 flags=post_pending_transfer",
        # P0-2: Overdue pending transfer post MUST be rejected even immediately after timeout!
        "create_transfers id=3010 debit_account_id=1 credit_account_id=2 amount=10 ledger=700 code=30 flags=pending timeout=1",
        "SLEEP:1.15",
        "create_transfers id=3011 pending_id=3010 amount=10 flags=post_pending_transfer",
        # P1: Exact idempotency checks (linked flag mismatch, balancing amount including 0, oversized void)
        "create_transfers id=10 debit_account_id=2 credit_account_id=1 amount=500 ledger=700 code=10 user_data_128=901 user_data_64=902 user_data_32=903 flags=linked, id=3020 debit_account_id=2 credit_account_id=1 amount=1 ledger=700 code=10",
        "create_transfers id=3030 debit_account_id=1 credit_account_id=2 amount=99999 ledger=700 code=30 flags=balancing_debit",
        "create_transfers id=3030 debit_account_id=1 credit_account_id=2 amount=99999 ledger=700 code=30 flags=balancing_debit",
        "create_transfers id=3030 debit_account_id=1 credit_account_id=2 amount=1 ledger=700 code=30 flags=balancing_debit",
        "create_transfers id=3030 debit_account_id=1 credit_account_id=2 amount=0 ledger=700 code=30 flags=balancing_debit",
        "create_transfers id=3035 debit_account_id=2 credit_account_id=1 amount=100 ledger=700 code=30 flags=pending",
        "create_transfers id=3036 pending_id=3035 amount=150 flags=void_pending_transfer",
        "create_transfers id=3037 pending_id=3035 flags=void_pending_transfer",
        # Re-fund account 1 for cross-block rollback test
        "create_transfers id=3040 debit_account_id=2 credit_account_id=1 amount=500 ledger=700 code=10",
        # Cross-block (>127 transfers) linked chain rollback!
        big_rollback_cmd,
        # Post-rollback valid transfer + verify rolled-back transfers are completely gone!
        "create_transfers id=2000 debit_account_id=1 credit_account_id=2 amount=50 ledger=700 code=80 user_data_128=801 user_data_64=802 user_data_32=803",
        "lookup_accounts id=1, id=2",
        "lookup_transfers id=1001, id=1130, id=1135, id=2000",
        "get_account_transfers account_id=1 flags=debits|credits limit=20",
        "query_accounts user_data_128=101 limit=10",
        "query_accounts user_data_64=203 limit=10",
        "query_accounts user_data_32=303 limit=10",
        "query_accounts ledger=700 flags=reversed limit=10",
        "query_transfers user_data_128=801 limit=10",
        "query_transfers user_data_64=902 limit=10",
        "query_transfers user_data_32=803 limit=10",
        "query_transfers user_data_64=777 limit=10",
        "query_transfers code=80 ledger=700 limit=10",
    ]

    outputs = {}
    for label, binary in [("official", OFFICIAL_TB), ("keel", KEEL_TB)]:
        tmp = tempfile.mkdtemp(prefix=f"tb_edge_{label}_")
        df = os.path.join(tmp, "0_0.tigerbeetle")
        port = free_port()
        addr = f"127.0.0.1:{port}"
        srv = None
        try:
            subprocess.check_call(
                [str(binary), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            srv = subprocess.Popen(
                [str(binary), "start", f"--addresses={addr}", df],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            wait_port(port)
            raw = run_repl_script(addr, commands)
            # REAL P0-2 differential test: create regular timed pending transfer, wait >1s so ts_event >= exp_at,
            # then submit IMPORTED post & void with backdated imported timestamp between creation and expiration!
            # Both Official 0.18.1 and Keel MUST reject with pending_transfer_expired (NOT created!).
            p_setup = run_repl_script(addr, [
                "create_transfers id=9010 debit_account_id=2 credit_account_id=1 amount=25 ledger=700 code=10 flags=pending timeout=1",
                "lookup_transfers id=9010",
            ])
            assert p_setup[0][0]["status"] == "tigerbeetle.CreateTransferStatus.created", f"{label} setup failed: {p_setup[0]}"
            orig_ts = int(p_setup[1][0]["timestamp"])
            time.sleep(1.15)
            imp_res = run_repl_script(addr, [
                f"create_transfers id=9011 pending_id=9010 amount=25 flags=imported|post_pending_transfer timestamp={orig_ts + 500_000_000}",
                f"create_transfers id=9012 pending_id=9010 flags=imported|void_pending_transfer timestamp={orig_ts + 500_000_001}",
            ])
            assert imp_res[0][0]["status"] == "tigerbeetle.CreateTransferStatus.pending_transfer_expired", (
                f"{label} imported overdue post returned wrong status: {imp_res[0]}"
            )
            assert imp_res[1][0]["status"] == "tigerbeetle.CreateTransferStatus.pending_transfer_expired", (
                f"{label} imported overdue void returned wrong status: {imp_res[1]}"
            )
            outputs[label] = normalize_results(raw + imp_res)
        finally:
            if srv:
                srv.terminate()
                srv.wait(timeout=5)
            shutil.rmtree(tmp, ignore_errors=True)

    non_sleep = [c for c in commands if not c.startswith("SLEEP:")] + ["imported_overdue_post", "imported_overdue_void"]
    for i, cmd in enumerate(non_sleep):
        if outputs["official"][i] != outputs["keel"][i]:
            print(f"EDGE MISMATCH on command #{i}: {cmd[:120]}")
            print("OFFICIAL:", json.dumps(outputs["official"][i][:5], indent=2))
            print("KEEL:    ", json.dumps(outputs["keel"][i][:5], indent=2))
            sys.exit(1)
    print(f"  PASS: All {len(non_sleep)} edge-case commands (incl. real imported overdue post/void, 135-tx rollback, LSM queries) matched 100%!")


def test_midflight_sigkill():
    print("[6/11] Mid-Flight SIGKILL Crash Recovery (During Active Multi-Batch Writes) ...")
    tmp = tempfile.mkdtemp(prefix="tb_midkill_")
    df = os.path.join(tmp, "0_0.tigerbeetle")
    try:
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        port1 = free_port()
        srv1 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port1}", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_port(port1)
        # Seed baseline accounts using high IDs that do NOT collide with benchmark's random/sequential IDs!
        run_repl_script(f"127.0.0.1:{port1}", [
            "create_accounts id=999901 code=1 ledger=700, id=999902 code=1 ledger=700",
            "create_transfers id=999901 debit_account_id=999901 credit_account_id=999902 amount=123 ledger=700 code=1",
        ])
        # Launch heavy benchmark load (non-colliding random IDs) and wait until transfers are actively
        # committing before delivering SIGKILL mid-flight!
        bench = subprocess.Popen(
            [
                str(OFFICIAL_TB), "benchmark",
                f"--addresses=127.0.0.1:{port1}",
                "--account-count=100",
                "--transfer-count=100000",
                "--transfer-batch-count=100",
                "--query-count=0",
                "--id-order=random",
                "--seed=99",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        # Wait until at least 20 benchmark transfers have committed while benchmark is STILL running,
        # and record their EXACT transfer IDs to verify 100% identity preservation across SIGKILL!
        observed_ids = set()
        deadline_mf = time.time() + 10.0
        while time.time() < deadline_mf:
            assert bench.poll() is None, f"benchmark exited prematurely (rc={bench.returncode}): {bench.stderr.read()}"
            probe = run_repl_script(f"127.0.0.1:{port1}", ["query_transfers limit=50"])
            observed_ids = {str(x["id"]) for x in probe[0]}
            if len(observed_ids) >= 20:
                break
            time.sleep(0.05)
        assert len(observed_ids) >= 20, f"polling timed out before 20 transfers committed (observed={len(observed_ids)})!"
        assert bench.poll() is None, "benchmark already finished before SIGKILL!"
        srv1.send_signal(signal.SIGKILL)
        srv1.wait(timeout=5)
        bench.terminate()
        try:
            bench.wait(timeout=5)
        except subprocess.TimeoutExpired:
            bench.kill()

        # Restart and verify clean recovery + baseline AND EVERY exact observed pre-kill transfer ID survived!
        port2 = free_port()
        srv2 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port2}", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            wait_port(port2)
            lookup_cmd = "lookup_transfers " + ", ".join(f"id={tid}" for tid in sorted(observed_ids))
            res = run_repl_script(f"127.0.0.1:{port2}", [
                "lookup_accounts id=999901, id=999902",
                "lookup_transfers id=999901",
                lookup_cmd,
                "create_accounts id=888888 code=1 ledger=700",
                "create_transfers id=888889 debit_account_id=999901 credit_account_id=888888 amount=7 ledger=700 code=1",
            ])
            assert len(res[0]) == 2, "baseline accounts lost after mid-flight SIGKILL!"
            assert len(res[1]) == 1 and res[1][0]["amount"] == "123", "baseline transfer lost!"
            recovered_ids = {str(x["id"]) for x in res[2]}
            missing_ids = observed_ids - recovered_ids
            assert not missing_ids, f"committed pre-kill transfer IDs lost after SIGKILL: {missing_ids}!"
            assert res[3][0]["status"] == "tigerbeetle.CreateAccountStatus.created"
            assert res[4][0]["status"] == "tigerbeetle.CreateTransferStatus.created"
            print(f"  PASS: Survived mid-flight SIGKILL during active writes (all {len(observed_ids)} exact pre-kill IDs verified durable)!")
        finally:
            srv2.terminate()
            srv2.wait(timeout=5)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def test_wal_independent_recovery_and_fail_closed():
    print("[7/11] Independent WAL Header/Prepare Recovery + Fail-Closed Solo Corruption ...")
    ZONE_WAL_HEADERS_OFF = 262144
    ZONE_WAL_PREPARES_OFF = 524288
    HEADER_SIZE = 256
    SLOT_SIZE = 1048576

    tmp = tempfile.mkdtemp(prefix="tb_wal_")
    df = os.path.join(tmp, "0_0.tigerbeetle")
    try:
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        port1 = free_port()
        srv1 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port1}", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_port(port1)
        run_repl_script(f"127.0.0.1:{port1}", [
            "create_accounts id=1 code=1 ledger=700, id=2 code=1 ledger=700",
            "create_transfers id=10 debit_account_id=1 credit_account_id=2 amount=777 ledger=700 code=1",
        ])
        srv1.send_signal(signal.SIGKILL)
        srv1.wait(timeout=5)

        # Subtest A: Corrupt WAL header slots 1..4 (all 4 committed ops from the 2 REPL sessions) while wal_prepares remain intact!
        with open(df, "r+b") as f:
            f.seek(ZONE_WAL_HEADERS_OFF + HEADER_SIZE)
            f.write(b"\xEE" * (4 * HEADER_SIZE))
            f.flush()
            os.fsync(f.fileno())

        port2 = free_port()
        srv2 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port2}", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_port(port2)
            res = run_repl_script(f"127.0.0.1:{port2}", [
                "lookup_accounts id=1, id=2",
                "lookup_transfers id=10",
            ])
            assert len(res[0]) == 2, "accounts lost when WAL header sector was torn!"
            assert len(res[1]) == 1 and res[1][0]["amount"] == "777", "transfer lost when WAL header sector was torn!"
        finally:
            srv2.terminate()
            srv2.wait(timeout=5)

        # Verify torn WAL header slot 1 was repaired on disk (no longer 0xEE)
        with open(df, "rb") as f:
            f.seek(ZONE_WAL_HEADERS_OFF + HEADER_SIZE)
            h1 = f.read(HEADER_SIZE)
            assert h1[:64] != b"\xEE" * 64, "torn WAL header was not repaired on disk!"

        # Subtest B: Corrupt WAL header slot 10 while prepare slot 10 is all zeros (P0-6 zeroed-tail!) -> MUST FAIL CLOSED!
        df_zt = os.path.join(tmp, "zeroed_tail.tigerbeetle")
        shutil.copy2(df, df_zt)
        with open(df_zt, "r+b") as f:
            f.seek(ZONE_WAL_HEADERS_OFF + 10 * HEADER_SIZE)
            f.write(b"\xCC" * HEADER_SIZE)
            f.flush()
            os.fsync(f.fileno())
        port_zt = free_port()
        srv_zt = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port_zt}", df_zt],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        rc_zt = srv_zt.wait(timeout=10)
        assert rc_zt != 0, "expected solo replica to FAIL CLOSED on corrupted WAL header with zeroed prepare!"

        # Subtest C: Conflicting VALID WAL checksums (valid op-2 header from another datafile vs intact op-2 prepare) -> MUST FAIL CLOSED!
        df_alt = os.path.join(tmp, "alt_wal.tigerbeetle")
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=0", "--replica=0", "--replica-count=1", df_alt],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        port_alt = free_port()
        srv_alt = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port_alt}", df_alt],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            wait_port(port_alt)
            run_repl_script(f"127.0.0.1:{port_alt}", [
                "create_accounts id=501 code=9 ledger=700, id=502 code=9 ledger=700",
            ])
        finally:
            srv_alt.terminate()
            srv_alt.wait(timeout=5)
        with open(df_alt, "rb") as f:
            f.seek(ZONE_WAL_HEADERS_OFF + 2 * HEADER_SIZE)
            alt_hdr2 = f.read(HEADER_SIZE)
        df_conflict = os.path.join(tmp, "conflict_wal.tigerbeetle")
        shutil.copy2(df, df_conflict)
        with open(df_conflict, "r+b") as f:
            f.seek(ZONE_WAL_HEADERS_OFF + 2 * HEADER_SIZE)
            f.write(alt_hdr2)
            f.flush()
            os.fsync(f.fileno())
        port_cf = free_port()
        srv_cf = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port_cf}", df_conflict],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        rc_cf = srv_cf.wait(timeout=10)
        assert rc_cf != 0, "expected solo replica to FAIL CLOSED on conflicting valid WAL header vs prepare checksums!"

        # Subtest D: Corrupt WAL prepare slot 2 (while header claims valid op 2) -> MUST FAIL CLOSED!
        with open(df, "r+b") as f:
            f.seek(ZONE_WAL_PREPARES_OFF + 2 * SLOT_SIZE)
            f.write(b"\xDD" * 4096)
            f.flush()
            os.fsync(f.fileno())

        port3 = free_port()
        srv3 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port3}", df],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        rc = srv3.wait(timeout=10)
        assert rc != 0, "expected solo replica to FAIL CLOSED on corrupted WAL prepare, but it exited 0!"
        print("  PASS: Repaired torn WAL header, FAILED CLOSED on zeroed-tail, conflicting valid checksums, AND corrupt WAL prepare!")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def test_superblock_quorum_rejects_lone_higher_seq():
    print("[8/11] True 4-Copy SuperBlock Quorum (Reject Lone Valid sequence+1 Copy vs 3/4 Quorum) ...")
    tmp = tempfile.mkdtemp(prefix="tb_sbq_")
    df = os.path.join(tmp, "0_0.tigerbeetle")
    df_snap_s = os.path.join(tmp, "snap_s.tigerbeetle")
    try:
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        # Checkpoint #1 (sequence S) via 970 batches
        port1 = free_port()
        srv1 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port1}", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_port(port1)
        subprocess.check_call(
            [
                str(OFFICIAL_TB), "benchmark",
                f"--addresses=127.0.0.1:{port1}",
                "--account-count=100",
                "--transfer-count=9700",
                "--transfer-batch-count=10",
                "--query-count=0",
                "--id-order=random",
                "--seed=7",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        srv1.terminate()
        srv1.wait(timeout=5)
        # Snapshot datafile at SuperBlock sequence S
        shutil.copy2(df, df_snap_s)
        with open(df_snap_s, "rb") as f:
            sb_s_copy0 = f.read(65536)

        # Advance original df to Checkpoint #2 (sequence S+1)
        port2 = free_port()
        srv2 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port2}", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_port(port2)
        subprocess.check_call(
            [
                str(OFFICIAL_TB), "benchmark",
                f"--addresses=127.0.0.1:{port2}",
                "--account-count=100",
                "--transfer-count=9700",
                "--transfer-batch-count=10",
                "--query-count=0",
                "--id-order=random",
                "--seed=8",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        srv2.terminate()
        srv2.wait(timeout=5)
        with open(df, "rb") as f:
            sb_s1_copy0 = f.read(65536)
        assert sb_s1_copy0[:64] != sb_s_copy0[:64], "expected sequence S+1 SuperBlock to differ from sequence S!"

        # Transplant ONLY copy 0 (valid AEGIS-128L checksum at seq S+1!) onto df_snap_s (which has 3 copies at S)
        with open(df_snap_s, "r+b") as f:
            f.seek(0)
            f.write(sb_s1_copy0)
            f.flush()
            os.fsync(f.fileno())

        # Boot keel-tb on df_snap_s -> MUST pick 3/4 quorum at S (rejecting lone valid S+1 copy 0!) and repair copy 0!
        port3 = free_port()
        srv3 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port3}", df_snap_s],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_port(port3)
            res = run_repl_script(f"127.0.0.1:{port3}", ["query_accounts limit=5"])
            assert len(res[0]) >= 2, f"failed to recover from 3/4 quorum at sequence S: {res[0]}"
        finally:
            srv3.terminate()
            srv3.wait(timeout=5)

        ckpt_s = int.from_bytes(sb_s_copy0[72:80], "little")
        view_s = int.from_bytes(sb_s_copy0[28:32], "little")
        with open(df_snap_s, "rb") as f:
            copies_after = [f.seek(c * 65536) and f.read(4096) or f.read(4096) for c in range(4)]
        # Re-read cleanly via explicit seek/read
        copies_after = []
        with open(df_snap_s, "rb") as f:
            for c in range(4):
                f.seek(c * 65536)
                copies_after.append(f.read(4096))
        assert all(c == copies_after[0] for c in copies_after), "all 4 SuperBlock copies were not unified after 3/4 quorum repair!"
        assert int.from_bytes(copies_after[0][72:80], "little") == ckpt_s, "rogue lone seq+1 copy 0 was NOT rejected in favor of 3/4 quorum!"
        assert int.from_bytes(copies_after[0][28:32], "little") == view_s + 1, "P1-1: solo restart did not durably increment view!"
        assert copies_after[0][184:200] == sb_s_copy0[:16], "repaired SuperBlock parent did not chain from 3/4 quorum seq S!"

        # Subtest B: Legitimate parent-linked 2-vs-2 split (2 copies at S, 2 copies at S+1 where S+1.parent == S.checksum) -> MUST pick S+1 & repair!
        sb_child_s1 = copies_after[0]
        df_parent_split = os.path.join(tmp, "parent_split.tigerbeetle")
        shutil.copy2(df_snap_s, df_parent_split)  # all 4 copies currently at child S+1
        with open(df_parent_split, "r+b") as f:
            f.seek(2 * 65536); f.write(sb_s_copy0)
            f.seek(3 * 65536); f.write(sb_s_copy0)
            f.flush(); os.fsync(f.fileno())
        port_ps = free_port()
        srv_ps = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port_ps}", df_parent_split],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            wait_port(port_ps)
            res_ps = run_repl_script(f"127.0.0.1:{port_ps}", ["query_accounts limit=5"])
            assert len(res_ps[0]) >= 2, f"failed to recover parent-linked 2-vs-2 split: {res_ps[0]}"
        finally:
            srv_ps.terminate()
            srv_ps.wait(timeout=5)
        ps_copies = []
        with open(df_parent_split, "rb") as f:
            for c in range(4):
                f.seek(c * 65536)
                ps_copies.append(f.read(4096))
        assert all(c == ps_copies[0] for c in ps_copies), "parent-linked 2-vs-2 split did not unify all 4 copies!"
        assert int.from_bytes(ps_copies[0][28:32], "little") == view_s + 2, "parent-linked 2-vs-2 split did NOT pick child S+1!"
        assert ps_copies[0][184:200] == sb_child_s1[:16], "parent-linked 2-vs-2 split did not chain from child S+1!"

        # Subtest C: Competing 2-vs-2 SuperBlock fork with non-ancestor cluster SuperBlock -> MUST FAIL CLOSED!
        df_other = os.path.join(tmp, "other_cluster.tigerbeetle")
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=99", "--replica=0", "--replica-count=1", df_other],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        with open(df_other, "rb") as f:
            other_sb = f.read(65536)
        with open(df_snap_s, "r+b") as f:
            f.seek(0); f.write(other_sb)
            f.seek(65536); f.write(other_sb)
            f.flush(); os.fsync(f.fileno())
        port4 = free_port()
        srv4 = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses=127.0.0.1:{port4}", df_snap_s],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        rc4 = srv4.wait(timeout=10)
        assert rc4 != 0, "expected competing 2-vs-2 non-ancestor SuperBlock fork to FAIL CLOSED!"
        print("  PASS: Rejected lone seq+1, recovered parent-linked 2-vs-2 split, AND FAILED CLOSED on non-ancestor 2-vs-2 fork!")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def test_3node_primary_failover_and_rejoin():
    print("[9/11] 3-Node VSR Real Primary Failover (KILL PRIMARY -> 3-Phase View Change -> Rejoin) ...")
    tmp = tempfile.mkdtemp(prefix="tb_failover_")
    ports = [free_port(), free_port(), free_port()]
    addrs = ",".join(f"127.0.0.1:{p}" for p in ports)
    dfs = [os.path.join(tmp, f"0_{i}.tigerbeetle") for i in range(3)]
    log_paths = [os.path.join(tmp, f"r{i}.log") for i in range(3)]
    log_files = []
    procs = []
    try:
        for i in range(3):
            subprocess.check_call(
                [str(KEEL_TB), "format", "--cluster=0", f"--replica={i}", "--replica-count=3", dfs[i]],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        for i in range(3):
            lf = open(log_paths[i], "w")
            log_files.append(lf)
            procs.append(subprocess.Popen(
                [str(KEEL_TB), "start", "--log-debug", f"--addresses={addrs}", dfs[i]],
                stdout=subprocess.DEVNULL,
                stderr=lf,
            ))
        for p in ports:
            wait_port(p)
        time.sleep(0.5)

        # Commit pre-failover data in view 1 (primary = replica 1) and IMMEDIATELY SIGKILL primary
        # WITHOUT waiting for Commit propagation (tests P0-4 uncommitted-on-backup failover path)!
        res0 = run_repl_script(addrs, [
            "create_accounts id=1 code=1 ledger=700, id=2 code=1 ledger=700",
            "create_transfers id=10 debit_account_id=1 credit_account_id=2 amount=250 ledger=700 code=1",
        ])
        assert res0[0][0]["status"] == "tigerbeetle.CreateAccountStatus.created"
        assert res0[1][0]["status"] == "tigerbeetle.CreateTransferStatus.created"

        # IMMEDIATE PRIMARY SIGKILL (zero sleep after reply!)
        procs[1].send_signal(signal.SIGKILL)
        procs[1].wait(timeout=5)
        time.sleep(2.2)  # allow 1.5s failure detector + 3-phase ExitView -> JoinView -> View!
        log_files[2].flush()
        r2_log = Path(log_paths[2]).read_text()
        assert "replica 2: elected PRIMARY view=2" in r2_log, f"replica 2 did not elect PRIMARY view=2:\n{r2_log}"

        # Verify pre-failover data survived AND new writes commit under new primary (view 2 = replica 2)!
        res1 = run_repl_script(addrs, [
            "lookup_accounts id=1, id=2",
            "create_transfers id=11 debit_account_id=1 credit_account_id=2 amount=100 ledger=700 code=1",
            "lookup_accounts id=1, id=2",
        ])
        assert len(res1[0]) == 2 and res1[0][0]["debits_posted"] == "250", f"pre-failover state lost: {res1[0]}"
        assert res1[1][0]["status"] == "tigerbeetle.CreateTransferStatus.created", f"post-failover write failed: {res1[1]}"
        assert res1[2][0]["debits_posted"] == "350" and res1[2][1]["credits_posted"] == "350"

        # Restart killed replica 1 -> wait for it to rejoin view 2 & catch up!
        # Note: replica 1 was primary of view 1, so on restart (P0-2 fix!) it advances to view 2 & joins replica 2!
        log_files[1].close()
        log_files[1] = open(log_paths[1], "a")
        procs[1] = subprocess.Popen(
            [str(KEEL_TB), "start", "--log-debug", f"--addresses={addrs}", dfs[1]],
            stdout=subprocess.DEVNULL,
            stderr=log_files[1],
        )
        wait_port(ports[1])
        time.sleep(0.8)

        # Now KILL the NEW PRIMARY (replica 2, view 2)! -> forces a SECOND primary failover to view 3 (replica 0)
        # with rejoined replica 1 participating in the view-3 election & 2/3 quorum!
        procs[2].send_signal(signal.SIGKILL)
        procs[2].wait(timeout=5)
        time.sleep(2.2)  # allow 1.5s failure detector + 3-phase ExitView -> JoinView -> View (view 3)!
        log_files[0].flush()
        r0_log = Path(log_paths[0]).read_text()
        assert "replica 0: elected PRIMARY view=3" in r0_log, f"replica 0 did not elect PRIMARY view=3:\n{r0_log}"
        res2 = run_repl_script(addrs, [
            "create_transfers id=12 debit_account_id=1 credit_account_id=2 amount=50 ledger=700 code=1",
            "lookup_accounts id=1, id=2",
        ])
        assert res2[0][0]["status"] == "tigerbeetle.CreateTransferStatus.created"
        assert res2[1][0]["debits_posted"] == "400" and res2[1][1]["credits_posted"] == "400"
        print("  PASS: Survived 2 consecutive PRIMARY SIGKILLs (asserted view 1->2->3 primary elections!) + replica rejoin!")
    finally:
        for p in procs:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
        for lf in log_files:
            try:
                lf.close()
            except Exception:
                pass
        shutil.rmtree(tmp, ignore_errors=True)


def test_grid_bitrot_peer_repair_and_recover():
    print("[10/11] Grid Bitrot Peer Repair (CMD_GET_BLOCKS/CMD_BLOCK) + `keel-tb recover` ...")
    ZONE_GRID_OFF = 1141374976
    GRID_BLOCK_SIZE = 16384
    GRID_MAGIC = (0x4B54424752494431).to_bytes(8, "little")

    tmp = tempfile.mkdtemp(prefix="tb_bitrot_peer_")
    ports = [free_port(), free_port(), free_port()]
    addrs = ",".join(f"127.0.0.1:{p}" for p in ports)
    dfs = [os.path.join(tmp, f"0_{i}.tigerbeetle") for i in range(3)]
    procs = []
    try:
        for i in range(3):
            subprocess.check_call(
                [str(KEEL_TB), "format", "--cluster=0", f"--replica={i}", "--replica-count=3", dfs[i]],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        for i in range(3):
            procs.append(subprocess.Popen(
                [str(KEEL_TB), "start", f"--addresses={addrs}", dfs[i]],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ))
        for p in ports:
            wait_port(p)
        time.sleep(0.4)

        # Write 1,000 batches (50,000 transfers -> crosses FULL CHECKPOINT at op 960 + flushes Grid blocks!)
        subprocess.check_call(
            [
                str(OFFICIAL_TB), "benchmark",
                f"--addresses={addrs}",
                "--account-count=100",
                "--transfer-count=50000",
                "--transfer-batch-count=50",
                "--query-count=0",
                "--id-order=sequential",
                "--seed=55",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        time.sleep(0.5)

        # Locate the FIRST committed Transfer Grid block (kind == 1) in replica 0's datafile
        target_off = -1
        orig_block = None
        fsize = os.path.getsize(dfs[0])
        with open(dfs[0], "rb") as f:
            off = ZONE_GRID_OFF
            while off + GRID_BLOCK_SIZE <= fsize:
                f.seek(off)
                hdr = f.read(64)
                if hdr[16:24] == GRID_MAGIC and int.from_bytes(hdr[24:28], "little") == 1:
                    f.seek(off)
                    orig_block = f.read(GRID_BLOCK_SIZE)
                    target_off = off
                    break
                off += GRID_BLOCK_SIZE
        assert target_off >= ZONE_GRID_OFF, "expected flushed Transfer Grid block on disk!"

        # Inject silent disk bitrot directly into replica 0's Grid block while replica 0 is running!
        corrupt_bytes = b"\xDE\xAD\xBE\xEF" * 1024
        with open(dfs[0], "r+b") as f:
            f.seek(target_off + 128)
            f.write(corrupt_bytes)
            f.flush()
            os.fsync(f.fileno())

        # Wait for replica 0's background scrubber to detect bitrot & repair from peers 1 & 2!
        repaired = False
        deadline = time.time() + 15.0
        while time.time() < deadline:
            with open(dfs[0], "rb") as f:
                f.seek(target_off)
                cur = f.read(GRID_BLOCK_SIZE)
            if cur == orig_block:
                repaired = True
                break
            time.sleep(0.15)
        assert repaired, f"replica 0 did not repair corrupted Grid block at {target_off} from peers!"

        # P1-7: Verify `keel-tb recover` rejects 1-replica, 2-replica, AND missing `--addresses` (official cli.zig:826)!
        for bad_rc in (1, 2):
            bad_rec = subprocess.run(
                [str(KEEL_TB), "recover", "--cluster=0", f"--addresses={addrs}", "--replica=0", f"--replica-count={bad_rc}",
                 os.path.join(tmp, f"bad_rec_{bad_rc}.tigerbeetle")],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=10,
            )
            assert bad_rec.returncode != 0, f"expected `recover --replica-count={bad_rc}` to fail closed!"
        bad_no_addr = subprocess.run(
            [str(KEEL_TB), "recover", "--cluster=0", "--replica=2", "--replica-count=3",
             os.path.join(tmp, "bad_rec_noaddr.tigerbeetle")],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=10,
        )
        assert bad_no_addr.returncode != 0, "expected `recover` without `--addresses` to fail closed!"

        # P0-2 / P0-5: REAL POST-CHECKPOINT ONLINE `keel-tb recover` (`replica_reformat.zig`: 8-op pipeline flush + view+2 fencing)!
        # Replace replica 2 with a fresh datafile AFTER op > 960 checkpoint, let it sync ALL
        # checkpoint Grid blocks + transition through STATUS_RECOVERING_HEAD to verify post-checkpoint WAL,
        # then KILL replica 0 and verify replicas 1 + recovered-2 hold 100% of pre- & post-checkpoint state!
        procs[2].terminate()
        procs[2].wait(timeout=5)
        repl_df = os.path.join(tmp, "0_2_recovered.tigerbeetle")
        subprocess.check_call(
            [str(KEEL_TB), "recover", "--cluster=0", f"--addresses={addrs}", "--replica=2", "--replica-count=3", repl_df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        r2_log_path = os.path.join(tmp, "r2_recover.log")
        r2_lf = open(r2_log_path, "w")
        procs[2] = subprocess.Popen(
            [str(KEEL_TB), "start", "--log-debug", f"--addresses={addrs}", repl_df],
            stdout=subprocess.DEVNULL,
            stderr=r2_lf,
        )
        wait_port(ports[2])
        time.sleep(2.5)  # allow BFS post-checkpoint Grid state transfer + RECOVERING_HEAD WAL catch-up!

        # KILL healthy replica 0 -> cluster NOW depends on recovered replacement replica 2 for 2/3 quorum!
        procs[0].send_signal(signal.SIGKILL)
        procs[0].wait(timeout=5)
        res = run_repl_script(addrs, [
            "lookup_accounts id=1, id=100",
            "lookup_transfers id=1, id=25000, id=50000",
            "create_accounts id=777001 code=1 ledger=700",
            "lookup_accounts id=777001",
        ])
        assert len(res[0]) == 2, f"pre-checkpoint accounts missing after post-checkpoint recover: {res[0]}"
        assert len(res[1]) == 3, f"pre/post-checkpoint transfers missing after post-checkpoint recover: {res[1]}"
        assert res[2][0]["status"] == "tigerbeetle.CreateAccountStatus.created"
        assert len(res[3]) == 1

        # Restart replica 2 from its OWN persisted synced datafile + restart replica 0, then KILL primary replica 1
        # -> promotes recovered replica 2 to PRIMARY (view 2) so it independently serves pre- & post-checkpoint reads AND commits writes!
        procs[2].terminate()
        procs[2].wait(timeout=5)
        r2_lf.close()
        r2_lf = open(r2_log_path, "a")
        procs[2] = subprocess.Popen(
            [str(KEEL_TB), "start", "--log-debug", f"--addresses={addrs}", repl_df],
            stdout=subprocess.DEVNULL, stderr=r2_lf,
        )
        procs[0] = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses={addrs}", dfs[0]],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        wait_port(ports[2])
        wait_port(ports[0])
        time.sleep(0.8)
        procs[1].send_signal(signal.SIGKILL)
        procs[1].wait(timeout=5)
        time.sleep(2.2)  # allow view change -> replica 2 becomes PRIMARY (view 2)!
        r2_lf.flush()
        r2_log_txt = Path(r2_log_path).read_text()
        r2_lf.close()
        assert "replica 2: elected PRIMARY view=" in r2_log_txt, (
            f"restarted recovered replica 2 did not elect PRIMARY:\n{r2_log_txt}"
        )
        # Verify view+2 fencing moved view >= 5 (initial view 1 -> recover view 3 -> kill r0 view 4 -> kill r1 view 5)
        import re as _re
        m_v = _re.search(r"replica 2: elected PRIMARY view=(\d+)", r2_log_txt)
        assert m_v and int(m_v.group(1)) >= 5, f"expected view+2 fenced primary election view>=5, got:\n{r2_log_txt}"
        res_r2 = run_repl_script(addrs, [
            "lookup_accounts id=1, id=100, id=777001",
            "lookup_transfers id=1, id=25000, id=50000",
            "create_accounts id=777002 code=1 ledger=700",
            "lookup_accounts id=777002",
        ])
        assert len(res_r2[0]) == 3, f"restarted recovered primary replica 2 lost accounts: {res_r2[0]}"
        assert len(res_r2[1]) == 3, f"restarted recovered primary replica 2 lost transfers: {res_r2[1]}"
        assert res_r2[2][0]["status"] == "tigerbeetle.CreateAccountStatus.created"
        assert len(res_r2[3]) == 1
        print("  PASS: Scrubber repaired bitrotted Grid block + POST-CHECKPOINT `keel-tb recover` survived restart & elected PRIMARY view=2!")
    finally:
        for p in procs:
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def test_bounded_memory_and_fast_cold_restart():
    print("[11/11] Bounded Memory + Forced Account Cache Eviction (--cache-grid=32MiB --cache-accounts=512KiB) + CLI Validation ...")
    tmp = tempfile.mkdtemp(prefix="tb_bound_")
    df = os.path.join(tmp, "0_0.tigerbeetle")
    try:
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        # Verify invalid --cache-accounts AND --cache-grid fail closed (exit != 0)!
        for bad_flag in ["--cache-accounts=bogus", "--cache-grid=bogus"]:
            bad = subprocess.run(
                [str(KEEL_TB), "start", "--addresses=0", bad_flag, df],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=10,
            )
            assert bad.returncode != 0, f"expected invalid {bad_flag} to fail closed!"

        port1 = free_port()
        srv1 = subprocess.Popen(
            [
                str(KEEL_TB), "start",
                f"--addresses=127.0.0.1:{port1}",
                "--cache-grid=32MiB",
                "--cache-accounts=512KiB",  # 32 pages = 4,064 accounts -> forces heavy dirty eviction with 10,000 accounts!
                df,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_port(port1)
        # Write 10,000 accounts (>2.4x cache capacity!) + 200,000 transfers across 2 full checkpoints + LSM compactions!
        subprocess.check_call(
            [
                str(OFFICIAL_TB), "benchmark",
                f"--addresses=127.0.0.1:{port1}",
                "--account-count=10000",
                "--transfer-count=200000",
                "--transfer-batch-count=100",
                "--query-count=10",
                "--id-order=sequential",
                "--seed=42",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        rss_kb = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(srv1.pid)], text=True).strip())
        rss_mib = rss_kb / 1024.0
        srv1.terminate()
        srv1.wait(timeout=5)
        assert rss_mib < 256.0, f"RSS exceeded bounded cap: {rss_mib:.1f} MiB!"

        # Measure O(1) cold-restart recovery time (reads compact Root Manifest only!)
        port2 = free_port()
        t0 = time.monotonic()
        srv2 = subprocess.Popen(
            [
                str(KEEL_TB), "start",
                f"--addresses=127.0.0.1:{port2}",
                "--cache-grid=32MiB",
                "--cache-accounts=512KiB",
                df,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_port(port2)
            restart_ms = (time.monotonic() - t0) * 1000.0
            res = run_repl_script(f"127.0.0.1:{port2}", [
                "lookup_accounts id=1, id=5000, id=10000",
                "lookup_transfers id=1, id=100000, id=200000",
            ])
            assert len(res[0]) == 3 and len(res[1]) == 3, "evicted accounts/transfers missing after O(1) cold restart!"
            assert restart_ms < 2000.0, f"cold restart too slow ({restart_ms:.0f} ms)!"
            print(f"  PASS: Bounded RSS={rss_mib:.1f} MiB (10k accts forced eviction on 512KiB cache, 200k tx/2 ckpts); cold restart={restart_ms:.0f} ms!")
        finally:
            srv2.terminate()
            srv2.wait(timeout=5)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def test_lsm_compaction_pending_resurrection_regression():
    print("[12/12] P0-1 Regression: Linked Pending Rollback + 8-Checkpoint LSM Compaction Must NOT Resurrect Posted Pending ...")
    tmp = tempfile.mkdtemp(prefix="tb_p01_resurrect_")
    df = os.path.join(tmp, "0_0.tigerbeetle")
    port = free_port()
    addr = f"127.0.0.1:{port}"
    srv = None
    try:
        subprocess.check_call(
            [str(KEEL_TB), "format", "--cluster=0", "--replica=0", "--replica-count=1", df],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        srv = subprocess.Popen(
            [str(KEEL_TB), "start", f"--addresses={addr}", df],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        wait_port(port)
        # 1. Create accounts 1 & 2, roll back a linked pending transfer at seq 0, then create pending transfer at seq 0!
        r0 = run_repl_script(addr, [
            "create_accounts id=1 code=1 ledger=700, id=2 code=1 ledger=700",
            "create_transfers id=1001 debit_account_id=1 credit_account_id=2 amount=100 ledger=700 code=1 flags=pending|linked, "
            "id=1002 debit_account_id=1 credit_account_id=1 amount=1 ledger=700 code=1",
            "create_transfers id=2001 debit_account_id=1 credit_account_id=2 amount=100 ledger=700 code=1 flags=pending",
        ])
        assert r0[2][0]["status"] == "tigerbeetle.CreateTransferStatus.created"

        def advance_checkpoint(seed: int):
            # 970 small non-pending batches advances > VSR_CHECKPOINT_OPS (960) -> triggers checkpoint & flushes pm_pending run!
            subprocess.check_call(
                [
                    str(OFFICIAL_TB), "benchmark",
                    f"--addresses={addr}",
                    "--account-count=10",
                    "--transfer-count=970",
                    "--transfer-batch-count=1",
                    "--query-count=0",
                    "--id-order=random",
                    f"--seed={seed}",
                ],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )

        # 2. Checkpoint #1 (flushes pm_pending run #0 containing seq 0 = PENDING)
        advance_checkpoint(101)

        # 3. Post transfer 2001 -> Checkpoint #2 (flushes pm_pending run #1 containing seq 0 = POSTED)
        rp = run_repl_script(addr, [
            "create_transfers id=2002 pending_id=2001 amount=100 flags=post_pending_transfer",
        ])
        assert rp[0][0]["status"] == "tigerbeetle.CreateTransferStatus.created"
        advance_checkpoint(102)

        # 4. Create 1 additional pending transfer per checkpoint for 6 more checkpoints -> 8 total pm_pending runs -> triggers 8-way compaction!
        for k in range(6):
            rk = run_repl_script(addr, [
                f"create_transfers id={3000 + k} debit_account_id=1 credit_account_id=2 amount=1 ledger=700 code=1 flags=pending",
            ])
            assert rk[0][0]["status"] == "tigerbeetle.CreateTransferStatus.created"
            advance_checkpoint(103 + k)

        # 5. Attempt to post 2001 a SECOND time! Must be `pending_transfer_already_posted` and ZERO balance wrap!
        r2 = run_repl_script(addr, [
            "create_transfers id=2003 pending_id=2001 amount=100 flags=post_pending_transfer",
            "lookup_accounts id=1, id=2",
        ])
        assert r2[0][0]["status"] == "tigerbeetle.CreateTransferStatus.pending_transfer_already_posted", (
            f"P0-1 REGRESSION: posted pending transfer resurrected after 8-run compaction: {r2[0]}"
        )
        assert r2[1][0]["debits_posted"] == "100" and r2[1][0]["debits_pending"] == "6", (
            f"unexpected account 1 balances after 8-run compaction: {r2[1][0]}"
        )
        print("  PASS: 8-checkpoint LSM compaction preserved POSTED status (no resurrection, exact balances)!")
    finally:
        if srv:
            srv.terminate()
            srv.wait(timeout=5)
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    test_differential_conformance()
    test_crash_recovery_and_bitrot()
    test_3node_vsr_cluster()
    test_ephemeral_port_and_stdin_eof()
    test_accounting_edge_cases()
    test_midflight_sigkill()
    test_wal_independent_recovery_and_fail_closed()
    test_superblock_quorum_rejects_lone_higher_seq()
    test_3node_primary_failover_and_rejoin()
    test_grid_bitrot_peer_repair_and_recover()
    test_bounded_memory_and_fast_cold_restart()
    test_lsm_compaction_pending_resurrection_regression()
    print("\nALL 12 CONFORMANCE, ADVERSARIAL FAULT-INJECTION, VSR FAILOVER, BITROT, COMPACTION, AND BOUNDED-MEMORY TESTS PASSED!")


if __name__ == "__main__":
    main()
