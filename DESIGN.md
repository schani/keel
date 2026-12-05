# Keel: A Purpose-Built Backend Programming Language

> **Working Thesis:** Every existing backend language forces you to choose which critical failure mode you can tolerate—GC latency, borrow-checker velocity tax, function coloring, runtime type erasure, reflection-broken AOT, process-wide crashes, or slow builds. **Keel** (`.keel`) is designed from first principles for network servers, APIs, and distributed systems by combining proven PL & runtime ideas that have never been assembled together in one coherent language.

---

## 1. Design Philosophy & Explicit Non-Goals

A language that tries to be perfect for everything ends up compromised everywhere. Keel is unapologetically specialized for **long-running, I/O- and compute-mixed network services**.

### The Six Laws of Keel
1. **Isolation by default:** One bad request must never crash, OOM, or starve another request.
2. **Safety without ceremony:** Memory safety, data-race freedom, null safety, and checked errors without borrow-checker annotations or `if err != nil` noise.
3. **Zero function coloring:** Concurrency is direct-style, preemptive, structured, and cancellation-safe.
4. **Types survive the wire:** Compile-time types automatically validate untrusted external data (HTTP/JSON/RPC/SQL) with zero runtime reflection and zero schema duplication.
5. **Explicit capabilities, zero hidden globals:** I/O, time, randomness, and databases are lexically scoped capabilities—enabling deterministic testing and sandboxed third-party packages.
6. **Sub-second dev loop, native AOT prod binary:** Fast compilation is a first-class architectural constraint, not an afterthought.

### Explicit Non-Goals (What Keel Gives Up)
* **Not a kernel/embedded systems language:** No manual `malloc`/`free` or raw pointer arithmetic in safe Keel. Unsafe C FFI is quarantined behind `@unsafe` boundaries and isolated worker pools.
* **Not a browser/UI language:** Keel does not compromise its standard library to dual-target JavaScript. Instead, it compiles service contracts directly into zero-drift TypeScript/Swift/Kotlin client SDKs.
* **No runtime reflection or monkey-patching:** No Spring-style runtime bytecode proxies or Ruby-style `method_missing`. Everything is statically resolvable for AOT binaries, IDEs, and AI coding tools.
* **No type-level Turing completeness:** No Higher-Kinded Types (HKT) or arbitrary proc-macros. Compilation stays fast and error messages stay human-readable.

---

## 2. End-to-End Taste of Keel

```keel
module orders

import std.http.{Router, Status}
import std.sql.{Db}
import std.time.{Clock}
import std.log.{Log}

// Compile-time type + runtime wire validator + zero-reflection JSON/Protobuf codec
schema CreateOrderReq {
    customer_id: Uuid
    items: List[OrderItem] @non_empty @max_len(100)
    idempotency_key: String @min_len(8) @max_len(64)
}

schema OrderItem {
    sku: String @pattern("^[A-Z0-9-]+$")
    qty: Int @range(1..=999)
}

schema OrderRes {
    order_id: Uuid
    total: Decimal
    status: OrderStatus
    created_at: Timestamp
}

enum OrderStatus {
    Pending
    Charged(receipt_id: String)
    Failed(reason: String)
}

enum OrderErr {
    @http(404) UnknownSku(sku: String)
    @http(409) DuplicateOrder(existing_id: Uuid)
    @http(402) PaymentDeclined(@public message: String)
    @http(503) UpstreamUnavailable(@internal cause: String)
}

// Colorless concurrency, typed union errors, lexically scoped capabilities
pub fn create_order(req: CreateOrderReq) -> OrderRes ! OrderErr | Db.Err
    uses (Db, Payments, Clock, Log)
{
    // Structured concurrency: fan-out/fan-in with automatic cancellation & deadline propagation
    let prices = scope { s ->
        req.items
            .map(|item| s.spawn(|| fetch_sku_price(item.sku)))
            .await_all()?
    }

    let total = prices
        .zip(req.items)
        .sum(|(price, item)| price * Decimal.from(item.qty))

    let tx = Db.begin()?
    // Colorless defer: runs async rollback safely under cancellation or panic
    defer tx.rollback_if_open()

    let order_id = Uuid.v7()
    let now = Clock.now()

    // Compile-time verified SQL against migration schema; SQL injection is syntactically impossible
    tx.exec(sql"""
        INSERT INTO orders (id, customer_id, total, idempotency_key, created_at)
        VALUES ({order_id}, {req.customer_id}, {total}, {req.idempotency_key}, {now})
    """)?

    let receipt = with_timeout(3.seconds) {
        Payments.charge(req.customer_id, total, req.idempotency_key)
    } catch {
        Payments.Err.Declined(msg) => return err(OrderErr.PaymentDeclined(msg))
        Payments.Err.Timeout       => return err(OrderErr.UpstreamUnavailable("payment timeout"))
    }

    tx.commit()?
    Log.info("order.created", order_id: order_id, total: total)

    ok(OrderRes {
        order_id,
        total,
        status: OrderStatus.Charged(receipt_id: receipt.id),
        created_at: now,
    })
}

// Built-in deterministic testing: zero mocks, zero DI frameworks, zero reflection
test "rolls back order when payment times out" {
    let fake_db = FakeDb.from_migrations("./migrations")
    let fake_clock = FakeClock.at("2026-12-04T00:00:00Z")
    let fake_payments = FakePayments.always(Payments.Err.Timeout)

    with (Db = fake_db, Clock = fake_clock, Payments = fake_payments, Log = NullLog) {
        let res = create_order(sample_req())
        assert matches(res, Err(OrderErr.UpstreamUnavailable(_)))
        assert fake_db.count("orders") == 0
    }
}
```

---

## 3. Memory Model: Zero Global GC Pauses, Zero Borrow-Checker Friction

Keel resolves the GC-vs-borrow-checker deadlock by combining **BEAM-style per-task heap isolation**, **unboxed value semantics**, and **Perceus-style in-place reuse**—compiled to native machine code.

### 3.1 Unboxed Value Semantics + Copy-on-Write (CoW)
* **Flat value layout:** Structs, enums, fixed arrays, and primitives have **no object headers** and live inline on the stack or inside parent structs (solving Java's decade-long Project Valhalla problem natively).
* **CoW collections with unique-owner mutation:** `String`, `Bytes`, `List[T]`, and `Map[K, V]` present clean value semantics (passing them never creates spooky action-at-a-distance aliasing). Under the hood, compiler-tracked ownership + fast non-atomic local refcounts (Perceus-style) mutate buffers **in place** whenever `refcount == 1`—zero defensive copies in typical backend code.
* **No lifetimes, no `Arc<Mutex<T>>`:** Business logic never annotates lifetimes (`'a`), `Pin`, or interior mutability wrappers.

### 3.2 Per-Task Private Arenas + Task-Local Micro-GC
* **Bump-pointer request arenas:** Every Task (HTTP request, gRPC call, queue consumer job, actor) boots with its own isolated slab arena (starting at 4 KB, scaling dynamically). Allocations are fast bump-pointer increments with **zero cross-core lock contention**.
* **$O(1)$ request teardown:** When a short-lived request completes—or panics—the runtime reclaims its entire arena in constant time. **95%+ of backend requests never trigger garbage collection at all.**
* **Long-lived tasks (WebSockets, stateful actors):** Only long-lived tasks whose arena crosses a watermark run a tiny, **task-local** copying/generational collector that scans exclusively that task's private slabs. There is **no global heap**, **no global stop-the-world pause**, and **no p99 GC cliff**.
* **Hard per-task memory budgets:** Every task runs under a configurable memory ceiling (e.g. `max_heap: 64.mb`). A zip bomb or runaway query kills *only* that task with `Err.TaskMemoryLimit`, never OOM-killing the server pod.

### 3.3 Safe Zero-Copy Cross-Task Communication
Tasks **never share mutable memory** (eliminating data races by construction, without Swift 6 annotation fatigue or Rust `Send`/`Sync` puzzles):
1. **`Frozen` (Deeply Immutable) Values:** Compiler-verified immutable values (configs, read-only caches, large `Bytes` buffers) are promoted to an immutable shared region and passed across tasks in $O(1)$ with zero copying.
2. **Ownership `Move` Transfer:** A task can transfer an entire detached value/slab ownership to another task in $O(1)$ without deep copying (fixing BEAM's expensive message-copying penalty for large payloads).
3. **Runtime Concurrent Stores (`Table[K, V]`, `Channel[T]`):** Built-in sharded concurrent tables (like Erlang ETS, storing `Frozen` values) and bounded channels handle shared cross-request state cleanly.

---

## 4. Concurrency, Fault Isolation & Backpressure

### 4.1 Colorless, Preemptive M:N Green Tasks
* **No `async`/`await`:** All I/O calls look synchronous. Under the hood, Keel compiles to stackful/segmented green tasks multiplexed onto OS threads over native `io_uring` (Linux), `kqueue` (macOS/BSD), and `IOCP` (Windows).
* **True Preemption:** The compiler inserts cheap reduction/safepoint checks at loop back-edges and function prologues (like Go + BEAM). A CPU-heavy JSON transform or regex in one task **cannot starve** other requests on the same core.
* **Safe Blocking FFI:** Calls to blocking C libraries (`@blocking`) automatically detach onto a dedicated OS worker pool so network schedulers never stall.

### 4.2 Mandatory Structured Concurrency & Supervision
* **No fire-and-forget goroutines:** Tasks can only exist inside either:
  * A lexical `scope { s -> ... }` — automatically cancels and joins all child tasks when exiting the block (normal return, error, or panic). **Task leaks are structurally impossible.**
  * A **Supervisor** (`Supervisor.one_for_one`, `rest_for_one`, backoff budgets) — for long-lived background workers, pool managers, and actors.

### 4.3 Shielded, Colorless `defer` (Solving Cancellation Safety)
* Because Keel is colorless, `defer` blocks can execute I/O (DB rollbacks, distributed lock releases, metric flushes).
* When a task is cancelled (e.g., client disconnect or parent timeout), Keel enters a **shielded cleanup phase** with a configurable grace budget (default e.g. `2.seconds`). Cleanup I/O runs to completion instead of being silently abandoned mid-state—eliminating Rust's `AsyncDrop` / cancellation-safety trap.

### 4.4 Per-Request Fault Isolation
* Runtime traps (out-of-bounds indexing, division by zero, integer overflow, explicit `panic!`, per-task OOM) terminate **only the faulting task**, run safe cleanups, reclaim its arena, and surface an isolated boundary error to its HTTP/RPC handler or Supervisor.
* Unlike Node, Go, Rust, Swift, or FrankenPHP worker mode, one bad request **cannot drop thousands of unrelated in-flight connections**.

### 4.5 First-Class Backpressure & Deadline Propagation
* **Bounded by default:** Channels, worker pools, and HTTP listener queues require explicit capacities (`Channel.bounded(128)`). Unbounded queues require an explicit `Channel.unbounded()` opt-in that triggers a linter warning in production profiles.
* **Built-in concurrency limiters & bulkheads:** Connection pools (like `Db`) expose built-in bounded semaphores and queue-wait timeouts, avoiding Java Virtual Threads' accidental downstream DB exhaustion.
* **Automatic deadline & trace propagation:** Every incoming request establishes a scoped `Deadline` and `TraceContext` capability. Outgoing HTTP, gRPC, and SQL calls inherit the remaining deadline automatically and abort immediately when the caller gives up.

---

## 5. Type System & Error Handling

### 5.1 Algebraic Data Types, Zero `null`
* No `null` or `undefined`. Absence is `Option[T]` with clean syntax (`T?`, `?.`, `??`, `if let`).
* Tagged unions (`enum`) with **exhaustive `match`** checking. Adding a new state variant immediately flags every unhandled call site at compile time.

### 5.2 Open Union Errors (`T ! E1 | E2`)
* Solves both Go's unchecked/verbose `if err != nil` AND Rust's `From`/wrapper-enum boilerplate:
  * Functions declare their exact failure modes as a union: `fn get_user(id: Uuid) -> User ! NotFound | Db.Err`.
  * `?` widens unions automatically—if a callee returns `! Db.Err`, it propagates cleanly into `! NotFound | Db.Err` with zero conversion boilerplate.
  * Ignoring a fallible return value is a **compile error**.
  * **Structured error visibility (`@public` vs `@internal`):** Error payloads mark which fields may serialize to external clients versus which are logged internally—preventing accidental SQL/stack-path leaks to API consumers.
  * Lightweight error propagation traces are attached automatically without expensive stack unwinding.

### 5.3 Reified Generics & Coherent Traits
* **Full generics everywhere**—including trait/interface methods (avoiding Go 1.27's interface-method restriction) and preserved type info at runtime without JVM type erasure.
* **Traits** support clean ad-hoc polymorphism and default implementations (avoiding Gleam/OCaml boilerplate), with orphan-rule coherence so behavior never changes silently across imports.

### 5.4 Backend-Native Primitive Types
Built into the standard prelude so teams stop re-inventing them badly:
* `Decimal` (fixed-point exact arithmetic—never floating-point money bugs)
* `Int64` / `UInt64` / `Int128` (exact integers—never JS `Number` 53-bit truncation)
* `Timestamp`, `Duration`, `Uuid`
* `Secret[T]` — a wrapper whose `.expose()` is explicit and auditable; automatically redacts to `"[REDACTED]"` in logs, `Debug` output, error traces, and JSON serialization.

---

## 6. Capabilities & Effects (`uses` / `with`)

Keel includes a pragmatic, zero-jargon **lexical capability/effect system**:

```keel
// Private helpers infer `uses (...)` automatically!
// Public functions declare their capabilities explicitly.
pub fn send_welcome(user_id: Uuid) -> () ! Db.Err | Mail.Err
    uses (Db, Mail, Clock)
{ ... }
```

### Why This Solves Multiple Backend Pain Points Simultaneously
1. **No hidden global state:** Mutable module-level globals do not exist (only `const` / `Frozen` constants). Cross-request state contamination (PHP worker mode / Ruby globals) is impossible.
2. **Zero-cost, reflection-free dependency injection:** Provide implementations lexically via `with (Db = pg, Clock = SystemClock) { ... }`. No Spring annotations, no runtime DI containers, no Zig-style manual context threading through 20 parameters.
3. **Deterministic Simulation Testing (DST) out of the box:** Because `Clock`, `Random`, `Net`, and `Db` are capabilities, `keel test --sim` can run your entire distributed service under a single deterministic PRNG seed—reproducing race conditions, timeouts, and partial failures 100% reliably.
4. **Capability-Sandboxed Dependencies (Killing Supply-Chain Attacks):**
   In `keel.toml`, dependencies declare the capabilities they require. A pure package (like a markdown or JWT parser) has **zero** `Net`, `Fs`, or `Env` capabilities—the compiler statically guarantees it cannot read secrets or phone home:
   ```toml
   [dependencies]
   jwt = { version = "2.1.0", capabilities = [] }            # Proven pure!
   stripe = { version = "4.0.0", capabilities = ["Net(api.stripe.com)"] }
   ```

---

## 7. Breaking the Serialization Boundary Wall

### 7.1 `schema`: Single Source of Truth for Wire & Domain Data
A `schema` is a value type with declarative validation constraints (`@min`, `@max_len`, `@format`, `@pattern`, `@non_empty`, custom `@check(fn)`).
* **Compile-time built-in derivation:** The compiler generates tight, zero-reflection, zero-allocation streaming decoders/encoders for JSON, CBOR, Form, and Protobuf—without slow proc-macros.
* **No untrusted bypass:** External request bodies cannot be cast into a `schema`; they must pass through `decode[T](stream)?`, which produces structured field-level validation errors automatically.
* **Schema evolution linter:** `keel compat` checks your `schema` definitions against the previous Git release to flag breaking wire changes (removed fields, narrowed ranges, changed enum tags) in CI.

### 7.2 Compile-Time Verified `sql`
* SQL is a first-class typed literal verified against your local migration files (`./migrations`) during compilation—no live database required in CI, no heavy ORM runtime magic, no N+1 lazy-loading surprises.
* Interpolated expressions `{var}` are compiled strictly into bind parameters, eliminating SQL injection by construction.

### 7.3 Zero-Drift Client SDK Generation
* Instead of forcing full-stack teams onto TypeScript just to share types, `keel codegen --ts ./web/src/api` emits strictly typed TypeScript (or Swift/Kotlin/OpenAPI) clients directly from your Keel `Router` and `schema` definitions.

---

## 8. Compiler Architecture & Deployment

Fast compilation is engineered into the language grammar and compiler pipeline:

| Mode | Codegen Backend | Generics Strategy | Target Rebuild Time | Output |
| :--- | :--- | :--- | :--- | :--- |
| **`keel dev` / `test`** | Fast native backend (Cranelift-class) | Dictionary-passing (minimal monomorphization) | **< 300 ms** incremental | Local dev binary with hot-relink |
| **`keel build --release`** | LLVM + ThinLTO + optional PGO | Selective monomorphization & inlining | Seconds (parallelized) | Single static binary (~5–15 MB) |

### Key Compiler Choices for Speed
* **Acyclic module DAG & explicit public signatures:** Type-checking and codegen parallelize trivially across modules.
* **Function-body hash caching ("relink, don't rebuild"):** Editing a function body never invalidates downstream crates unless its public signature or `uses` set changes.
* **No Turing-complete proc-macros:** Comptime derivation (`schema`, `sql`, `json`, `eq`, `hash`) is implemented directly in native compiler passes—10–50x faster than Rust proc-macro expansion.
* **Hermetic cross-compilation:** Built-in libc/sysroot bundling (`keel build --target linux-arm64`) produces static musl/glibc-free binaries from any host OS with **< 5 ms cold start** (ideal for containers and serverless).
* **Native Production Telemetry:** The runtime ships built-in OpenTelemetry tracing, structured JSON logs, Prometheus metrics, and a continuous eBPF/safepoint CPU & arena profiler (`keel prof`).

---

## 9. Batteries-Included Toolchain & Governance

One official CLI (`keel`) with zero config bikeshedding:
* `keel fmt` — canonical zero-config formatter
* `keel lint` — correctness, backpressure, and security lints
* `keel test` — parallel unit tests, deterministic simulation (`--sim`), and coverage-guided fuzzing (`--fuzz`)
* `keel compat` — breaking API/schema evolution detector
* `keel codegen` — OpenAPI, Protobuf, TypeScript/Swift/Kotlin client generation
* `keel audit` — dependency CVE + capability-escalation audit

### Standard Library Scope (All Apache-2.0 / MIT, Foundation-Governed)
HTTP/1.1, HTTP/2, HTTP/3 (QUIC), WebSockets, SSE, gRPC wire layer, native memory-safe TLS 1.3, JSON/CBOR/Protobuf, SQL pools & migrations, Postgres/SQLite/Redis drivers, modern cryptography, OpenTelemetry, and structured logging—eliminating `node_modules` sprawl and preventing commercial relicensing rug-pulls.

---

## 10. Scorecard: How Keel Addresses Every Existing Language's Flaws

| Existing Language | Its Core Flaws | How Keel Solves Them |
| :--- | :--- | :--- |
| **Go** | `if err != nil` verbosity; no sum types; weak generics; `nil` traps; goroutine leaks | Open union errors (`T ! E`) + `?`; full ADTs & exhaustive `match`; reified generic traits; no `null`; mandatory `scope` |
| **Rust** | Slow compile times; borrow-checker velocity tax; async coloring/runtime split/no `AsyncDrop` | Dual dev/release backend + no proc-macros; per-task arenas + CoW values; colorless preemptive tasks + shielded `defer` |
| **TypeScript** | Runtime type erasure; single-threaded CPU stalls; runtime split; npm supply-chain risk | `schema` wire validation; preemptive multi-core M:N scheduler; one static binary; capability-sandboxed deps |
| **Python** | Slow execution & high cloud bills; incomplete No-GIL; `asyncio` freezes; optional types | Native AOT speed; true multi-core isolated tasks; colorless preemptive I/O; sound static types |
| **Java** | Heavy RAM & cold starts; Valhalla still preview; Loom DB-pool backpressure traps | 5–15 MB static binaries & <5 ms startup; flat unboxed value types; bounded-by-default pools & deadlines |
| **C# / .NET** | Native AOT breaks MVC/EF Core/reflection; `async` coloring; OSS commercialization | Zero runtime reflection (AOT-native by design); colorless tasks; foundation-owned batteries-included stdlib |
| **PHP / Ruby** | Shared-nothing vs. leaky worker mode / GVL process-fork RAM tax; weak static types | Per-task isolated arenas give PHP-FPM isolation at native speed with zero global mutable state |
| **Elixir / Gleam** | Weak raw CPU math; maturing types (Elixir) or missing traits/boilerplate (Gleam) | Native unboxed LLVM machine code + BEAM-grade task isolation & supervision + traits & `schema` derivation |
| **Swift / Zig / C++** | Process-wide trap crashes (Swift); manual memory unsafety & thin web stack (Zig/C++) | Per-task trap isolation; 100% memory-safe arenas; full batteries-included backend stdlib |
| **Scala / OCaml / Haskell** | Fragmentation; slow builds; untyped effects; lazy space leaks | Strict eager evaluation; typed lexical capabilities; single cohesive runtime; fast incremental builds |

---

## 11. Honest Remaining Risks & Open Design Challenges

No real language design is free of hard engineering problems. Building Keel for real would require nailing four genuinely hard challenges:
1. **Arena Escape & Promotion Overhead:** Moving or promoting deeply nested mutable graphs from a task's local arena to `Frozen` shared memory must be carefully benchmarked so promotion doesn't recreate BEAM's copy bottleneck. (Mitigation: compiler escape analysis allocates `Frozen`-bound objects directly in detachable slabs.)
2. **Preemptive Segmented/Growable Stacks + Native C FFI:** Stack switching and stack growth (as Go learned moving from segmented to contiguous copied stacks) have subtle interactions with C stack pointers and debuggers. (Mitigation: Go-style contiguous growable stacks + separate OS stack trampoline for `@blocking` C FFI.)
3. **Capability Signature Verbosity:** If `uses (...)` lists grow to 8+ capabilities on top-level handlers, signatures get noisy. (Mitigation: named **capability bundles** like `capability AppEnv = Db + Clock + Log + Payments`, plus automatic inference on all non-`pub` functions.)
4. **The Cold-Start Ecosystem Problem:** Technically superior languages still lose to incumbent hiring pools and AI-agent training data. Keel's best adoption wedge is **zero-friction interop** (native Postgres/Redis/gRPC/OTel + auto-generated TypeScript clients + clean, familiar syntax that LLMs learn from a single 2-page reference).
