![Keel](docs/social-preview.png)

# Keel

A backend language with Rust-grade safety and Go-grade code. No GC, no lifetimes, no data races. The self-hosted compiler emits C11.

**[Presentation →](https://schani.github.io/keel/)** · [Design spec](DESIGN.md)

## Results

| Port | Against | Result |
|---|---|---|
| TechEmpower | Go, Rust | Fastest in 5 of 6 tests, tied in the sixth |
| NATS server | Go `nats-server` | Faster in all 13 scenarios; 248 KB binary vs 16.5 MB |
| Search engine | Meilisearch 1.59 | 2.6–7.5× queries/s, 1.9× indexing |

Harnesses and raw results: [`benchmarks/`](benchmarks).

## Safety without annotations

- **Memory:** `arena { }` blocks, affine `Own`/`Vec`/`HeapMap`, `Shared`/`Weak` ARC. Arena values that escape are compile errors.
- **Concurrency:** `Mutex[T]` and `RwLock[T]` own their data. `Syncable`/`Sendable` are derived, so data races don't compile.
- **Errors:** `T ! Err` unions with `?`, `??` and `defer`.
- **Data:** `schema` types, `Secret[T]` redaction, and `sql"""…"""` checked against migrations at compile time.
- **Arithmetic:** overflow traps; `wrapping_*` opts out. Traps unwind and run cleanup.

## Build

Requires macOS on ARM64 and a Rust toolchain for the bootstrap compiler.

```bash
make test   # bootstrap stage0 → stage1 → stage2, check stage1.c == stage2.c, run all tests
```

```bash
./build/keel build [--release] <file.keel> [-o <out>]
./build/keel run   [--release] <file.keel> [-- args...]
./build/keel test  <file.keel>
./build/keel fmt   <file.keel>
```

## Layout

| Path | Contents |
|---|---|
| `bootstrap/` | Stage 0 compiler (Rust) |
| `compiler/` | Self-hosted compiler (Keel) |
| `runtime/` | C11 runtime: ARM64 fibers on kqueue |
| `std/` | Standard library (Keel): HTTP, SQL, JSON, crypto, … |
| `apps/` | NATS server and Meilisearch ports |
| `benchmarks/` | Benchmark harnesses and results |
| `tests/` | Language, stdlib and must-reject safety tests |
| `docs/` | Presentation |
