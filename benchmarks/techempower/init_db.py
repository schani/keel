#!/usr/bin/env python3
"""Initialize the official TechEmpower Round 23 SQLite database (WAL mode)."""
import os
import random
import sqlite3
import sys

FORTUNES = [
    (1, "fortune: No such file or directory"),
    (2, "A computer scientist is someone who fixes things that aren't broken."),
    (3, "After enough decimal places, nobody gives a damn."),
    (4, "A bad random number generator: 1, 1, 1, 1, 1, 4.33e+67, 1, 1, 1"),
    (5, "A computer program does what you tell it to do, not what you want it to do."),
    (6, "Emacs is a nice operating system, but I prefer UNIX. — Tom Christaensen"),
    (7, "Any program that runs right is obsolete."),
    (8, "A list is only as strong as its weakest link. — Donald Knuth"),
    (9, "Feature: A bug with seniority."),
    (10, "Computers make very fast, very accurate mistakes."),
    (11, '<script>alert("This should not be displayed in a browser alert box.");</script>'),
    (12, "フレームワークのベンチマーク"),
]


def init_db(db_path: str) -> None:
    for suffix in ("", "-wal", "-shm"):
        p = db_path + suffix
        if os.path.exists(p):
            os.remove(p)

    conn = sqlite3.connect(db_path)
    conn.execute("PRAGMA journal_mode=WAL;")
    conn.execute("PRAGMA synchronous=NORMAL;")
    conn.execute("CREATE TABLE World (id INTEGER PRIMARY KEY, randomNumber INTEGER NOT NULL);")
    conn.execute("CREATE TABLE Fortune (id INTEGER PRIMARY KEY, message TEXT NOT NULL);")

    rng = random.Random(42)
    conn.executemany(
        "INSERT INTO World (id, randomNumber) VALUES (?, ?)",
        [(i, rng.randint(1, 10000)) for i in range(1, 10001)],
    )
    conn.executemany(
        "INSERT INTO Fortune (id, message) VALUES (?, ?)",
        FORTUNES,
    )
    conn.commit()
    conn.close()
    print(f"Initialized TechEmpower DB at {db_path} (10,000 World rows, 12 Fortune rows)")


if __name__ == "__main__":
    path = sys.argv[1] if len(sys.argv) > 1 else "/tmp/techempower.db"
    init_db(path)
