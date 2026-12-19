# Rattle Port, Verification & ARM64 Backend (`rattle_port/`)

This document tracks the goal, completed work, honest gap analysis, and exact runbook for porting Keel's three flagship apps (**NATS**, **Meilisearch**, **TigerBeetle**) to [Anthropic's Rattle](https://github.com/anthropics/rattle), building a formally verified **ARM64 (AArch64 Linux) backend** in AnTT, proving their correctness, and benchmarking Rattle vs. Keel.

---

## 1. Goal & Acceptance Criteria

### Full Goal
1. **ARM64 backend with AMD64-grade verification scope**: Formally model ARMv8-A (ISA + weak-memory concurrency + Linux AArch64 `UserMachine` / `asm-generic` syscalls) and verify lowering from Rattle MIR through baseline/quick/O3 codegen to `EM_AARCH64` ELF64 executables with the same refinement guarantees as Rattle's AMD64 stack (`IsCompiledFrom` / `MeetsClaim`).
2. **Full functional parity for all three Keel apps in Rattle**:
   - **NATS 2.x Server** (`apps/keel_nats/` → `rattle_port/nats/`)
   - **Meilisearch 1.59 Engine** (`apps/keel_meili/` → `rattle_port/meili/`)
   - **TigerBeetle 0.18.1 Replica** (`apps/keel_tb/` → `rattle_port/tb/`)
3. **Full formal verification**: End-to-end Rattle compiler verdicts (`bazel build` with proofs enabled, zero holes, zero unverified axioms) linking the `.rt` implementations to their specifications and machine code.
4. **Compiled, running, and benchmarked**: Native Rattle binaries executed and measured head-to-head against Keel using the benchmark harnesses in `benchmarks/`.

### Immediate Next Milestone (on an x86-64 Linux AVX2 Machine)
1. Bootstrap upstream `rattle` natively on **x86-64 Linux with AVX2** (≥12 cores, ≥32 GiB RAM, ≥150 GiB free disk).
2. Compile, formally verify (`bazel build` with `o3 = True`), run conformance tests, and benchmark **`rattle_port/nats`** against **`apps/keel_nats`** (and Go `nats-server`).
3. Expand `rattle_port/meili` and `rattle_port/tb` to full Keel parity, prove them through `rattle`, and benchmark both.
4. Wire `rattle_port/arm64_backend` into Rattle's MIR/stage0 pipeline and incrementally expand ARM64 proof scope toward AMD64 parity.

---

## 2. What Has Been Done So Far

All work lives cleanly under `rattle_port/` (zero changes to Keel's compiler, runtime, stdlib, or `apps/`).

### Summary of Machine-Checked Artifacts
Every AnTT verification suite was independently checked from scratch with `antt check --no-cache src` using a natively built Apple Silicon ARM64 `antt` binary (`nightly-2026-08-15-aarch64-apple-darwin`):

| Component | Path | Rattle `.rt` | AnTT `.antt` | Admitted Decls | Holes / Axioms | `antt check --no-cache` |
| :--- | :--- | ---: | ---: | ---: | :---: | ---: |
| **Verified ARM64 Backend** | `rattle_port/arm64_backend/` | — | 3,747 LOC | **216** | 0 / 0 | 3.32 s |
| **NATS 2.x Server** | `rattle_port/nats/` | 3,566 LOC | 1,300 LOC | **116** | 0 / 0 | 0.63 s |
| **Meilisearch 1.59 Engine** | `rattle_port/meili/` | 5,918 LOC | 1,197 LOC | **99** | 0 / 0 | 0.59 s |
| **TigerBeetle 0.18.1 Replica** | `rattle_port/tb/` | 6,321 LOC | 1,743 LOC | **126** | 0 / 0 | 0.62 s |
| **Total** | `rattle_port/` | **15,805 LOC** | **7,987 LOC** | **557** | **0 / 0** | **5.16 s** |

All four `antt-project.json` files use portable relative mounts pointing to `build/rattle-src/antt/lib` and `build/rattle-src/antt/lib/native`, and all three Rattle crates include `MODULE.bazel`, `.bazelrc`, `.bazelversion`, `BUILD.bazel`, `specs/Lib.antt`, and `proofs/Lib.antt` wired to `build/rattle-src/rattle`.

---

### A. Verified ARM64 (AArch64 Linux) Backend (`rattle_port/arm64_backend/`)
Modeled on Rattle's verified bootstrap backend (`rattle/bootstrap/backend/src/{Words,X64,Commands,Linker/Header}.antt` + `rattle/bootstrap/proof/src/Machine/X64/`):

- `src/Isa.antt` (571 LOC, 64 decls): Formal ARMv8-A user-mode processor model (`X0..X30`, `SP`/`XZR`, NZCV flags, 64-bit little-endian byte memory, 29 concrete instructions, operational semantics, read-after-write & disjoint-memory lemmas, composable `RunsClean` execution).
- `src/Encode.antt` (268 LOC, 15 decls) & `src/EncodeProof.antt` (293 LOC, 19 decls): Authentic 32-bit ARMv8-A instruction encoder/decoder with machine-checked `encode_bound`, `decode_encode` round-trip across all 29 instructions, `le32_roundtrip`, and `run_bytes_eq_run_prog`.
- `src/Words.antt` (435 LOC, 27 decls) & `src/Lower.antt` (305 LOC, 17 decls): Rattle word-level IR (`Word`, `Command`) + verified lowering to AArch64 (`lower_word`, `lower_cmd`, `emit_program`, `AllWF` proofs).
- `src/Elf.antt` (199 LOC, 31 decls): Static PIE **ELF64 `EM_AARCH64` (`e_machine = 183`)** Linux executable generator + AArch64 Linux `svc #0` stubs (`SYS_write = 64`, `SYS_exit_group = 94`, `_start`) with proved magic, PIE type, machine ID, and 4096-byte header-page invariants.
- `src/Theorem.antt` (1,582 LOC, 29 decls): End-to-end semantic refinement proofs (`lower_word_correct`, `lower_cmd_correct`, `encoded_bytes_refine`) proving emitted AArch64 machine bytes compute `eval_word`/`eval_cmd` while preserving `SP`, `FP` (`X29`), `LR` (`X30`), and `X19..X28`.
- `src/Demo.antt` (83 LOC, 14 decls): Concrete program evaluated via `antt nf --whole src/Demo.antt demo_elf` to a 4,744-byte `elf64-littleaarch64` binary, independently verified with `file` and `xcrun objdump -d` (cleanly disassembles to valid ARMv8-A instructions starting at `0x1000`: `mov x29, sp`, `sub sp, sp, #0x800`, `mov x0, #0x7`, `mul x0, x0, x9`, `str x9, [x0]`, …).

### B. NATS 2.x Server (`rattle_port/nats/`)
- **Rattle crate** (`src/{types,protocol,sublist,broker,main}.rt`, 3,566 LOC): Full port of all 5 modules in `apps/keel_nats/` (1,911 LOC), including CLI flags (`-a`, `-p`, `-w`, `-q`, `--max_payload`, `--auth`, `--user`, `--pass`), wire parser/formatter, dual-path exact-bucket + pruned wildcard trie `Sublist`, thread-safe `Broker` & `PubStage` coalescing, queue-group balancing, `503 No Responders`, bounded `OutBuf` slow-consumer protection, and Rust-dialect lock/unwrap compatibility.
- **Pre-flight check**: With Rattle-only attributes/clauses stripped, `rattle_port/nats/src/` compiles cleanly under `rustc --edition=2024` and passes its unit tests (`test_protocol_validation_and_connect`, `test_sublist_routing_and_pruning`). *(Note: this is strictly a Rust-dialect syntax/type pre-flight check, not a Rattle compiler verdict.)*
- **Verified AnTT suite** (`verify/src/{Subject,Sublist,Protocol,Broker}.antt`, 116 decls):
  - `Subject.antt`: `exact_matches_iff_eq`, `gt_matches_any_nonempty`, `star_matches_single`, `gt_nonfinal_invalid`, `valid_pub_implies_valid_sub`.
  - `Sublist.antt`: `sublist_match_sound_and_complete`, `insert_then_match`, `remove_eliminates`, `remove_prunes_empty_buckets`.
  - `Protocol.antt`: `flags_roundtrip`, `payload_limit_enforced`, `hmsg_split_sound`, `no_responders_requires_headers`.
  - `Broker.antt`: `auto_unsub_terminates`, `echo_suppression_sound`, `queue_group_single_delivery`.

### C. Meilisearch 1.59 Engine (`rattle_port/meili/`)
- **Rattle crate** (`src/{obkv,roaring,fst,text,docjson,filter,storage,index,engine,main}.rt`, 5,918 LOC): All 10 architectural modules ported, replacing Keel's `mmap`-based LMDB layer with a pure `std::fs` WAL + atomic-snapshot KV store (`src/storage.rt`) since Rattle's `os::linux` lacks user-space `mmap`.
- **Verified AnTT suite** (`verify/src/{Obkv,Roaring,Fst,Filter,Tasks}.antt`, 99 decls):
  - `Obkv.antt`: `decode_encode_varint`, `obkv_roundtrip`, `obkv_get_insert_same`/`other`.
  - `Roaring.antt`: `union_sorted`, `intersect_sorted`, `diff_sorted`, `mem_union`, `mem_intersect`, `mem_diff`.
  - `Fst.antt`: `prefix_matches_sound`, `prefix_matches_complete`, `empty_prefix_returns_all`.
  - `Filter.antt`: `not_involutive`, `demorgan_and`/`or`, `filter_intersection_sound`.
  - `Tasks.antt`: `task_uids_strictly_monotonic`, `terminal_states_absorbing`.

### D. TigerBeetle 0.18.1 Replica (`rattle_port/tb/`)
- **Rattle crate** (`src/{types,clock,storage,accounts,lsm,state_machine,protocol,view_change,state_sync,scrubber,replica,main}.rt`, 6,321 LOC): All 12 architectural modules ported with contracted kernels for double-entry accounting, two-phase pending/post/void, LSM sorted-run merge, and VSR quorum/transitions.
- **Verified AnTT suite** (`verify/src/{Accounting,TwoPhase,Vsr,Lsm}.antt`, 126 decls):
  - `Accounting.antt`: `double_entry_conservation`, `batch_double_entry_conservation`, `no_overflow_on_accept`, `balance_constraints_preserved`, `same_ledger_enforced`.
  - `TwoPhase.antt`: `pending_conservation`, `post_pending_conservation`, `void_pending_restores`, `no_double_resolution`.
  - `Vsr.antt`: `quorum_intersection`, `tb_flexible_quorum_intersection`, `commit_le_op_invariant`, `view_and_commit_monotonic`, `vsr_trace_invariants`.
  - `Lsm.antt`: `merge_preserves_sorted`, `merge_newest_wins`, `merge_key_membership`, `merge_tombstone_shadows_older`.

---

## 3. Honest Gap Analysis (What Remains to Reach the Full Goal)

1. **ARM64 Proof Scope vs. Upstream AMD64 Stack (~1.93M LOC)**:
   Measured in `build/rattle-src/`:
   - `x86-model/x86/antt` + `x86-user/antt`: **127,255 LOC** (522 files)
   - `rattle/bootstrap/backend` + `bootstrap/proof`: **45,130 LOC** (193 files)
   - `rattle/compiler/backend/{codegen,refinement,x86,link,runtime}`: **1,760,283 LOC** (9,262 files)
   - Our `rattle_port/arm64_backend/` currently covers the single-threaded `Words -> AArch64 -> ELF64` slice (3,747 LOC). Full parity requires: connecting to `RattleLanguage` MIR, modeling ARMv8 weak memory + atomics (`LDXR`/`STXR`/`CASAL`) + FP/NEON, modeling AArch64 Linux `asm-generic` syscalls (`rattle/logic/linux/calls/src/Rows.antt` currently hardcodes x86-64 syscall numbers such as `epoll_create = 213`), verifying function calls/ABI/runtime startup, and building/verifying an ARM64 optimizing backend.
2. **App Parity**:
   - **NATS** (`rattle_port/nats/`): Full 5-module port; ready to compile and prove in Rattle first.
   - **Meilisearch** (`rattle_port/meili/`, ~40% of Keel's 14,760 LOC): Needs full 1.59 conformance expansion across `index.rt`/`engine.rt`/`roaring.rt`/`fst.rt`, and exact LMDB 1.59 on-disk parity requires adding verified user-space `mmap` support to Rattle (`rattle/logic/linux/calls/src/Calls.antt:534` currently excludes `Sysno.mmap`/`munmap`).
   - **TigerBeetle** (`rattle_port/tb/`, ~37% of Keel's 16,908 LOC): Needs full expansion of `replica.rt`, `lsm.rt`, `state_machine.rt`, `storage.rt`, and full AEGIS-128L implementation (replacing the software sponge in `protocol.rt`).
3. **Compiler-Linked Verdicts & Full App Proofs**:
   - The 557 admitted AnTT declarations currently verify standalone formal models in `verify/src/*.antt`. Running `bazel build` with the bootstrapped `rattle` compiler is required to bind `.rt` implementations to `specs/`/`proofs/` and obtain machine-checked memory-safety and functional verdicts down to executable bytes.
4. **Compilation, Execution & Benchmarks**:
   - No Rattle binaries have been compiled or benchmarked yet because this macOS ARM64 machine lacks x86-64 Linux + AVX2 (and had only 86 GiB free disk vs. Rattle's 100 GiB requirement).

---

## 4. Runbook: Running on an x86-64 Linux (AVX2) Machine

### Prerequisites
- **OS / CPU**: x86-64 Linux (`x86-64-v3` / AVX2), Linux 6.7+
- **Hardware**: ≥12 cores, ≥32 GiB RAM, ≥150 GiB free disk
- **Tools**: `git`, `gcc`, `rustup`, `bazel` (Bazelisk; `.bazelversion` is `9.3.1`), GNU `coreutils` ≥ 8.31, `bash` ≥ 4.4, `python3`

### Step 1: Clone Rattle into `build/rattle-src`
From the root of this repository:
```bash
git clone --depth 1 https://github.com/anthropics/rattle.git build/rattle-src
```

### Step 2: Bootstrap the Rattle Compiler (~4–6 hours on 12 cores)
```bash
(cd build/rattle-src/antt && rustup target add x86_64-unknown-linux-musl)
(cd build/rattle-src/rattle && ./bootstrap.sh)
```
This produces `build/rattle-src/rattle/build/rattle` (verified bit-for-bit stage4 == stage5).

### Step 3: Re-verify All 4 Standalone AnTT Suites (`--no-cache`)
```bash
ANTT="$PWD/build/rattle-src/rattle/build/cargo/release/antt"
for dir in rattle_port/arm64_backend rattle_port/nats/verify rattle_port/meili/verify rattle_port/tb/verify; do
  (cd "$dir" && "$ANTT" check --no-cache src)
done
```

### Step 4: Compile & Verify `rattle_port/nats` with Rattle (First Target)
```bash
cd rattle_port/nats

# Fast iteration (incremental proof checking):
bazel run :nats.dev

# Full verified build (checked proofs down to x86-64 Linux executable):
bazel build :nats

# Optimized O3 verified build (set o3 = True in BUILD.bazel):
bazel build :nats
```
*(For rapid bring-up before closing any remaining proof goals in `proofs/Lib.antt` or `proofs/Invariants.antt`, you can temporarily test compilation with `rattle build --unproved`, then re-enable full proofs via `bazel build :nats`.)*

### Step 5: Run NATS Conformance & Benchmarks vs. Keel
Once `bazel-bin/nats` builds cleanly:
```bash
# Run NATS unit tests under Rattle's verified test runner:
(cd rattle_port/nats && bazel test :nats_test)

# Start Rattle NATS and test against benchmarks/nats_go/conformance + nats bench:
./rattle_port/nats/bazel-bin/nats -a 127.0.0.1 -p 4222
```
Compare throughput and latency against Keel's NATS server (`benchmarks/nats_go/run_nats_bench.py`) and record raw results alongside `benchmarks/nats_go/results.json`.

### Step 6: Repeat for Meilisearch, TigerBeetle & Full ARM64 Backend
1. Bring `rattle_port/meili` and `rattle_port/tb` to full feature parity with `apps/keel_meili` and `apps/keel_tb`, close all proof obligations under `bazel build :meili` and `bazel build :tb`, and benchmark with `benchmarks/meilisearch/run_meili_bench.py` and `benchmarks/tigerbeetle/run_tb_bench.py`.
2. Integrate `rattle_port/arm64_backend` into `build/rattle-src/rattle/bootstrap/backend/` (and then `compiler/backend/`) alongside an AArch64 `UserMachine` + `asm-generic` syscall table in `rattle/logic/linux/`.
