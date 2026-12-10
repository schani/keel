![Keel](docs/social-preview.png)

# Keel (`.keel`)

**Keel** is a statically typed, compiled, **self-hosting** backend programming language engineered specifically for production web APIs and services.

See [`DESIGN.md`](DESIGN.md) for the full language specification and design rationale.

## Highlights

- **Self-Hosting Compiler (`compiler/*.keel`):** Full lexer, parser, module loader, compile-time SQL migration checker, C11 codegen, formatter (`keel fmt`), and TypeScript client SDK generator (`keel codegen --ts`) written in Keel itself — verified through **Stage 0 → Stage 1 → Stage 2** with **bit-for-bit identical C11 output** (`diff stage1.c stage2.c == 0`).
- **100% Pure-Keel Standard Library (`std/*.keel`):**
  - `std.http` — Multi-core HTTP/1.1 keep-alive server, zero-copy request parser, route `:param` matcher, error responder, and HTTP client
  - `std.sql` — Parameterized SQLite WAL client, typed rows, transactions with `defer tx.rollback_if_open()`, and migration runner
  - `std.crypto` — Pure-Keel SHA-256 (verified against NIST vectors), HMAC-SHA256, Base64URL, constant-time compare, and HS256 JWT sign/verify
  - `std.json` — Recursive-descent JSON parser, serializer, and `ObjBuilder`
  - `std.uuid` — Time-ordered UUIDv7 and random UUIDv4 generators
  - `std.log` — Structured JSON logger with `Log` capability override
  - `std.time` — Wall/monotonic clock with deterministic `Clock` capability override for tests
  - `std.os` — Minimal native OS/runtime FFI substrate
- **Zero-GC Per-Task Bump Arenas + Fault Isolation (`runtime/`):**
  - Cooperative ARM64 assembly fibers (`keel_ctx_arm64.S`) multiplexed over `kqueue` with lock-free round-robin multi-core dispatch (`libkeel_rt.a`)
  - Every request runs inside `try_task(4)` (4 MB-capped bump arena): O(1) arena reclamation after each response (flat ~3–4 MB RSS, zero GC pauses) and complete isolation of panics or per-request OOMs
- **Backend-First Language Features:**
  - `schema` types with declarative validation (`@format(email)`, `@min_len`, `@max_len`, `@range`), automatic JSON serde (`from_json`/`to_json`), HTTP 422 error mapping, and `keel codegen --ts`
  - `Secret[T]` opaque wrapper that automatically renders as `[REDACTED]` in logs and JSON unless explicitly `.expose()`d
  - Exact base-10 `Decimal` fixed-point arithmetic (`19.99d`)
  - Compile-time verified `sql"""..."""` queries checked against `./migrations/*.sql` and automatically bound as parameterized statements
  - Structured concurrency (`scope { s -> s.spawn(|| ...) }`) and lexical capability injection (`with (Db = ..., Clock = ..., Log = 0)`)

## Repository Layout

```text
├── DESIGN.md                      # Complete language & runtime design spec
├── Makefile                       # Build, bootstrap, test, example & benchmark targets
├── runtime/                       # Minimal C11 + ARM64 asm runtime substrate (libkeel_rt.a)
│   ├── keel_rt.h
│   ├── keel_rt.c
│   ├── keel_ctx_arm64.S
│   └── test_rt.c
├── bootstrap/                     # Stage 0 Rust bootstrap compiler (keel0)
├── compiler/                      # Self-hosted Keel compiler (keel1 / keel2)
│   ├── token.keel
│   ├── ast.keel
│   ├── parser.keel
│   ├── checker.keel
│   ├── c_runtime_emit.keel
│   ├── codegen.keel
│   ├── fmt.keel
│   ├── tsgen.keel
│   └── main.keel
├── std/                           # Standard library written in pure Keel
│   ├── os.keel, time.keel, uuid.keel, log.keel
│   ├── json.keel, crypto.keel, sql.keel, http.keel
├── tests/
│   ├── lang_test.keel             # Core language test suite (8 tests)
│   └── stdlib_test.keel           # Pure-Keel stdlib test suite (6 tests)
└── examples/orders_api/           # Production web backend example + benchmark suite
    ├── migrations/001_init.sql
    ├── main.keel                  # Multi-core JWT + SQLite + Decimal + fault-isolated API
    ├── client.ts                  # Generated via `keel codegen --ts`
    ├── bench.c                    # Multi-threaded C11 HTTP/1.1 keep-alive load generator
    └── run_bench.py               # Reproducible end-to-end benchmark harness
```

## Quick Start

```bash
# 1. Build runtime, Stage 0, Stage 1, Stage 2, verify Stage 1 == Stage 2 bit-for-bit,
#    and run all runtime, language, stdlib, and example tests:
make test

# 2. Build the example Orders API and generate its TypeScript SDK:
make example

# 3. Run the reproducible end-to-end benchmark & fault-isolation suite:
make bench
```

### CLI Commands (`./build/keel`)

```bash
./build/keel build [--release] <file.keel> [-o <out>]
./build/keel run [--release] <file.keel> [-- args...]
./build/keel test <file.keel>
./build/keel emit-c <file.keel> [-o <out.c>]
./build/keel fmt <file.keel>
./build/keel codegen --ts <file.keel> [-o <out.ts>]
./build/keel version
```

## Measured Benchmarks (Apple Silicon ARM64, Stage 2 Self-Hosted `build/keel2`)

All numbers below are real measured outputs from `make test` and `make bench`:

### Compilation & Bootstrap Verification

| Metric | Measured Result |
|---|---|
| Stage 0 → Stage 1 (`keel0` → `keel1`, release) | `1286 ms` (`275 KB` binary) |
| Stage 1 → Stage 2 (`keel1` → `keel2`, release) | `1259 ms` (`259–275 KB` binary) |
| Stage 1 vs Stage 2 generated C11 (`540 KB`) | **0 bytes diff** (`diff -u stage1.c stage2.c`) |
| `orders_api` dev build (`keel2 build`) | **`304–327 ms`** |
| `orders_api` release build (`keel2 build --release`) | **`426–709 ms`** |
| Self-compile `compiler/main.keel` (dev) | **`582 ms`** |
| `orders_api` native release binary size | **`111–127 KB`** |

### Runtime Performance, Memory & Fault Isolation (`build/orders_api`)

| Benchmark | Measured Result |
|---|---|
| Cold start (process spawn → first HTTP `200 OK`) | **`3.13 ms`** |
| Idle RSS (12 worker threads + SQLite WAL) | **`2.78–2.80 MB`** |
| `GET /health` (1 thread, keep-alive latency) | **`44,325 req/s`**, `p50 = 17 µs`, `p99 = 73 µs`, `p99.9 = 132 µs` |
| `GET /health` (12 threads, non-pipelined keep-alive) | **`97,780 req/s`**, `p50 = 119 µs`, `p99 = 215 µs`, `p99.9 = 388 µs` (`0` errors) |
| `GET /orders/:id` (SQLite WAL read, 8 threads) | **`13,856 req/s`**, `p50 = 192 µs` (`0` errors) |
| Peak RSS after >600k HTTP requests | **`3.53–3.89 MB`** (flat, zero GC growth) |
| Concurrent fault storm (`8t /health` + `4t /crash` panics) | **`36,813` `/health` 200s (`0` dropped)** alongside **`8,576` isolated `/crash` 500s**, RSS **`4.39 MB`** |

### Verification Suite

- `runtime/test_rt.c`: **ALL PASS** (`2.12 MB` RSS)
- `tests/lang_test.keel` via `build/keel2`: **8 passed, 0 failed**
- `tests/stdlib_test.keel` via `build/keel2`: **6 passed, 0 failed**
- `examples/orders_api/main.keel` via `build/keel2`: **4 passed, 0 failed**
- Compile-time SQL validation: confirmed rejecting unknown table references against `migrations/*.sql` at compile time
