#!/usr/bin/env python3
"""Run against a bootstrapped compiler: python3 tests/safety_test.py."""

import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory


ROOT = Path(__file__).resolve().parents[1]
KEEL = Path(sys.argv[1] if len(sys.argv) > 1 else ROOT / "build/keel2").resolve()
ENV = {**os.environ, "KEEL_HOME": str(ROOT), "UBSAN_OPTIONS": "halt_on_error=1"}
MIN = "(-9223372036854775807 - 1)"
MAX = "9223372036854775807"


def run(*args):
    return subprocess.run(
        args, cwd=ROOT, env=ENV, text=True, stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT, timeout=60,
    )


def require(result, condition):
    if not condition:
        raise AssertionError(f"{result.args} exited {result.returncode}\n{result.stdout}")


def emit(tmp, name, code):
    src = tmp / f"{name}.keel"
    c = tmp / f"{name}.c"
    src.write_text(f"module {name}\n\n{code}\n")
    return run(KEEL, "emit-c", src, "-o", c), c


def build(tmp, name, code, *flags):
    result, c = emit(tmp, name, code)
    require(result, result.returncode == 0)
    binary = tmp / name
    result = run(
        os.environ.get("CC", "clang"), "-std=c11", "-O2", *flags,
        "-I", ROOT / "runtime", c, ROOT / "build/libkeel_rt.a",
        "-lsqlite3", "-lm", "-lpthread", "-o", binary,
    )
    require(result, result.returncode == 0)
    return binary


def check_errors(tmp):
    cases = [
        ("bad_arg", 'fn take(x: Int) {}\nfn main() { take("x") }',
         r"argument|expected.*int|type mismatch"),
        ("bad_cast", 'fn main() { let x = "x" as Int }', r"cast|convert"),
        ("bad_match", """
enum Tag {
    A
    B
}
fn main() { let x = match Tag.A { Tag.A => 1 } }
""", r"exhaust"),
        ("bad_try", """
fn fallible() -> Int ! String { Err("x") }
fn main() { let x = fallible()? }
""", r"fallible|propagat"),
        ("bad_extern", 'extern "C" fn foreign() -> Int = "keel_cpu_count"\nfn main() {}',
         r"@unsafe|unsafe.*extern|extern.*unsafe"),
        ("bad_unsafe_call", '''
@unsafe extern "C" fn foreign() -> Int = "keel_cpu_count"
fn main() { println(foreign().to_string()) }
''', r"unsafe"),
        ("bad_opaque", "opaque type Handle\nfn forge() -> Handle { 42 }\nfn main() {}",
         r"opaque|type mismatch|expected.*handle"),
        ("bad_opaque_cast", "opaque type Handle\nfn main() { unsafe { let h = 1 as Handle } }",
         r"opaque|cast"),
        ("bad_large_literal", f"fn main() {{ let n = {MAX}0 }}", r"integer|literal|range"),
        ("bad_mutation", "fn main() { let x = 1; x = 2 }", r"immutable|mutab|not mut"),
        ("wrong_assignment", 'fn main() { let mut x = "s"; x = 1 }', r"type mismatch"),
        ("wrong_return", 'fn bad() -> Bool { return 1 }', r"type mismatch"),
        ("wrong_field", 'struct P { x: Int } fn main() { let p = P { y: 1 } }', r"unknown field"),
        ("wrong_field_type", 'struct P { x: Int } fn main() { let p = P { x: "x" } }', r"type mismatch"),
        ("wrong_struct", 'struct A { x: Int } struct B { x: Int } fn bad(a: A) -> B { a }', r"type mismatch"),
        ("wrong_enum", 'enum A { X } enum B { X } fn bad() -> A { B.X }', r"type mismatch"),
        ("bad_payload", 'enum A { X(n: Int) } fn bad() -> A { A.X("x") }', r"type mismatch"),
        ("bad_arity", 'fn a(n: Int) {} fn main() { a() }', r"arguments"),
        ("bad_method", 'struct S {} impl S { fn a(self, b: Bool) {} } fn main() { S {}.a(0) }', r"type mismatch"),
        ("bad_vec", 'fn take(v: Vec[Int]) {} fn main() { take(0) }', r"type mismatch"),
        ("bad_shared", 'fn take(v: Shared[Int]) {} fn main() { take(0) }', r"type mismatch"),
        ("bad_constructor", 'fn bad() -> Vec[Int] { List.new() }', r"type mismatch"),
        ("bad_push", 'fn bad(v: Vec[String]) { v.push(1) }', r"type mismatch"),
        ("bad_operator", 'fn bad() -> Int { true * 2 }', r"operator"),
        ("bad_unary", 'fn bad() -> Int { -"s" }', r"unary"),
        ("bad_if", 'fn main() { if 1 {} }', r"type mismatch"),
        ("bad_while", 'fn main() { while 1 {} }', r"type mismatch"),
        ("bad_branches", 'fn main() { let x = if true { 1 } else { false } }', r"type mismatch"),
        ("bad_arms", 'fn main() { let x = match true { true => 1, false => "no" } }', r"type mismatch"),
        ("missing_bool", 'fn main() { let x = match true { false => 1 } }', r"exhaustive"),
        ("missing_option", 'fn main() { let x = match Some(1) { Some(n) => n } }', r"exhaustive"),
        ("missing_result", 'fn main() { let x = match Ok(1) { Ok(n) => n } }', r"exhaustive"),
        ("bad_coalesce", 'fn main() { let n = 4 ?? 1 }', r"Option"),
        ("bad_fallback", 'fn main() { let n = Some(4) ?? true }', r"type mismatch"),
        ("const_try", 'fn f() -> Int ! String { 1 } const N: Int = f()?', r"fallible"),
        ("bad_try_value", 'fn bad() -> Int ! String { 5? }', r"Result"),
        ("unsafe_method", 'struct S {} impl S { @unsafe pub fn raw(self) {} } fn bad(s: S) { s.raw() }', r"unsafe"),
        ("unsafe_alias", '@unsafe fn raw() {} fn main() { let alias = raw; alias() }', r"unsafe"),
        ("opaque_nominal", 'opaque type A opaque type B fn bad(a: A) -> B { a }', r"type mismatch"),
        ("opaque_to_int", 'opaque type A fn bad(a: A) -> Int { a }', r"type mismatch"),
        ("opaque_default", 'opaque type A struct S { a: A } fn bad() -> A { S {}.a }', r"initializer"),
        ("opaque_lambda", 'opaque type H fn bad() -> H { let f = || { return 1 }; f() }', r"type mismatch"),
        ("inferred_returns", 'fn main() { let f = |x: Bool| { if x { return 1 }; return false } }', r"type mismatch"),
        ("immutable_param", 'fn bad(x: Int) { x += 1 }', r"immutable"),
        ("immutable_inout", 'fn write(inout x: Int) {} fn main() { let x = 1; write(inout x) }', r"immutable"),
        ("bad_byte", 'fn take(x: Byte) {} fn main() { take(256) }', r"type mismatch"),
        ("arena_assign", 'fn main() { let mut s = ""; arena { s = "a" + "b" } }', r"arena"),
        ("arena_concat_assign", 'fn main() { let mut s = ""; arena { s += "a" } }', r"arena"),
        ("arena_list_growth", 'fn main() { let mut xs = [1]; arena { xs.push(2) } }', r"arena"),
        ("arena_list_store", 'fn main() { let mut xs = [""]; arena { xs[0] = "a" + "b" } }', r"arena"),
        ("arena_map_growth", 'fn main() { let mut m: Map[Int, Int] = Map.new(); arena { m.set(1, 2) } }', r"arena"),
        ("arena_buf_growth", 'fn main() { let b = Buf.new(1); arena { b.push("more") } }', r"arena"),
        ("arena_inout", 'fn write(inout s: String) { s = "a" + "b" } fn main() { let mut s = ""; arena { write(inout s) } }', r"arena"),
        ("shared_string_inout", 'struct Item { name: String } fn write(inout s: String) { s = "a" + "b" } fn main() { let item = Shared.new(Item { name: "" }); write(inout item.name) }', r"heap-owned string field|[Ss]hared|read.only"),
        ("arena_return", 'fn bad() -> String { arena { return "a" + "b" } }', r"arena"),
        ("arena_tail", 'fn bad() -> String { arena { ("a" + "b").slice(0, 1) } }', r"arena"),
        ("arena_helper", 'fn grow(b: Buf) { b.push("abc") } fn main() { let b = Buf.new(1); arena { grow(b) } }', r"arena"),
        ("arena_indirect_helper", 'fn grow(b: Buf) { b.push("abc") } fn main() { let b = Buf.new(1); arena { let f = |x: Buf| grow(x); f(b) } }', r"arena"),
        ("heap_nested_arena_fill", 'struct Item { s: String } fn main() { let items: Vec[Item] = Vec.filled(1, Item { s: "a" + "b" }) }', r"arena"),
        ("arena_inout_result", 'fn fill(inout s: String) { s = "a" + "b" } fn bad() -> String { arena { let mut tmp = ""; fill(inout tmp); return tmp } }', r"arena"),
        ("arena_struct_return", 'struct Hold { s: String } fn bad() -> Hold { arena { return Hold { s: "a" + "b" } } }', r"arena"),
        ("arena_nested", 'fn main() { arena { let mut x = "a" + "b"; arena { x = "a" + "c" } } }', r"arena"),
        ("raw_reset", 'import std.os\nfn main() { os.arena_reset_current() }', r"unsafe"),
        ("forge_txn", 'import std.lmdb\nfn main() { let t = lmdb.Txn { handle: 12345 } }', r"opaque|private"),
        ("env_close", 'import std.lmdb\nfn close(env: lmdb.Env) { env.close() }', r"unsafe"),
        ("forge_db", 'import std.sql\nfn main() { let d = sql.Db { handle: 12345 } }', r"opaque|private"),
        ("forge_mutex", 'import std.sync\nfn main() { let m = sync.Mutex {} }', r"opaque|private|unknown"),
        ("vec_view", 'fn main() { let v: Vec[String] = Vec.new(); v.push("x"); let s = v.get(0).slice(0, 1); v.set(0, "y"); println(s) }', r"borrow"),
        ("txn_view", 'import std.lmdb\nfn bad(inout t: lmdb.Txn) { if let Some(v) = t.get(1, "k") { t.commit(); println(v) } }', r"borrow"),
        ("bytesbuf_view", 'import std.net\nfn main() { let b = net.bytesbuf(4); b.append("x"); let v = b.view(); b.consume(1); println(v) }', r"borrow"),
        ("borrow_return", 'fn bad(v: Vec[String]) -> String { v.get(0) }', r"borrow"),
        ("borrow_scope", 'import std.net\nfn main() { let mut s = ""; { let b = net.bytesbuf(4); s = b.view() }; println(s) }', r"borrow"),
        ("own_reuse", 'fn main() { let x = Own.new(1); let y = x; assert_eq(x.get(), 1) }', r"use of moved value"),
        ("vector_reuse", 'fn main() { let x: Vec[Int] = Vec.new(); let y = x; x.push(1) }', r"use of moved value"),
        ("heap_set_moves_item", 'fn main() { let set: HeapSet[Own[Int]] = HeapSet.new(); let x = Own.new(1); set.add(x); assert_eq(x.get(), 1) }', r"use of moved value"),
        ("heap_set_cannot_copy", 'fn bad(set: HeapSet[Vec[Int]]) { let values = set.values() }', r"copy handles"),
        ("heap_set_rejects_borrowed_insert", 'fn bad(set: HeapSet[Own[Int]], x: Own[Int]) { set.insert(x) }', r"borrowed affine"),
        ("heap_map_reuse", 'fn main() { let x: HeapMap[Int, Int] = HeapMap.new(); let y = x; x.set(1, 1) }', r"use of moved value"),
        ("own_branch_move", 'fn bad(b: Bool) { let x = Own.new(1); if b { let y = x }; assert_eq(x.get(), 1) }', r"use of moved value"),
        ("own_loop_move", 'fn main() { let x = Own.new(1); for i in 0..2 { let y = x } }', r"use of moved value"),
        ("own_field_move", 'struct S { x: Own[Int] } fn bad(s: S) -> Own[Int] { s.x }', r"borrowed affine"),
        ("own_container_move", 'fn bad(xs: Vec[Own[Int]]) -> Own[Int] { xs.get(0) }', r"borrowed affine"),
        ("own_aggregate_move", 'struct S { x: Option[Own[Int]] } fn main() { let x = Own.new(1); let s = S { x: Some(x) }; assert_eq(x.get(), 1) }', r"use of moved value"),
        ("own_tuple_duplicate", 'fn main() { let x = Own.new(1); let s = (x, x) }', r"use of moved value"),
        ("own_enum_move", 'enum E { Item(x: Own[Int]) } fn main() { let x = Own.new(1); let e = E.Item(x); assert_eq(x.get(), 1) }', r"use of moved value"),
        ("own_parameter_return", 'fn bad(x: Own[Int]) -> Own[Int] { x }', r"borrowed affine"),
        ("own_parameter_explicit_return", 'fn bad(x: Own[Int]) -> Own[Int] { return x }', r"borrowed affine"),
        ("own_element_invalidated", 'fn bad(xs: Vec[Own[Int]]) { let y = xs[0]; xs.clear(); assert_eq(y.get(), 1) }', r"borrowed view"),
        ("shared_element_invalidated", 'fn bad(xs: Vec[Shared[Int]]) { let y = xs[0]; xs.clear(); assert_eq(y.get(), 1) }', r"borrowed view"),
        ("list_affine", 'fn main() { let xs = [Own.new(1)] }', r"affine"),
        ("map_affine", 'fn bad(m: Map[String, Vec[Int]]) {}', r"affine"),
        ("defer_moved", 'fn bad() { let x = Own.new(1); defer assert_eq(x.get(), 1); let y = x }', r"borrowed view"),
        ("defer_invalidated", 'fn bad(v: Vec[String]) { let x = v[0]; defer println(x); v.clear() }', r"borrowed view"),
        ("cached_mutation", 'fn clear(v: Vec[String]) { v.clear() } fn bad(v: Vec[String]) { clear(v); v.push("x"); let s = v[0]; clear(v); println(s) }', r"borrowed view"),
        ("shared_string_field", 'struct S { text: String } fn bad() { let a = Shared.new(S { text: "x" }); let b = a.clone(); let s = a.text; b.text = "y"; println(s) }', r"borrowed view|[Ss]hared|read.only"),
        ("shared_result_error_loan", 'fn bad(xs: Vec[String]) -> Shared[Int] ! Err { Err(xs[0]) }', r"borrowed view"),
        ("shared_get_struct", 'struct S { text: String } fn bad() { let a = Shared.new(S { text: "x" }); let s = a.get(); a.text = "y"; println(s.text) }', r"borrowed view|[Ss]hared|read.only"),
        ("file_writer_close", 'import std.fs\nfn bad() { let f = fs.File.open_ro("").unwrap(); let mut w = fs.BufWriter.new(f, 8); f.close(); w.write("x") }', r"borrowed view"),
        ("closure_escape", 'fn bad() -> fn() -> Int { let n = 1; || n }', r"borrowed view"),
        ("closure_view_escape", 'fn make(x: Shared[String]) -> fn() -> String { || x.get() } fn main() { let s = { let f = make(Shared.new("a" + "b")); f() }; println(s) }', r"outlives"),
        ("closure_short_scope", 'fn bad() { let f = { let n = 1; || n }; assert_eq(f(), 1) }', r"outlives"),
        ("own_parameter_store", 'fn bad(x: Own[Int], xs: Vec[Own[Int]]) { xs.push(x) }', r"borrowed affine"),
        ("own_loop_projection", 'fn bad(xs: Vec[Own[Int]]) { for x in xs { let moved = x } }', r"borrowed affine"),
        ("own_short_circuit", 'fn bad(b: Bool) { let mut x = Own.new(1); let y = x; let t = b && { x = Own.new(2); true }; assert_eq(x.get(), 2) }', r"use of moved value"),
        ("map_affine_get", 'fn bad(xs: HeapMap[Int, Vec[Int]]) -> Vec[Int] { xs.get(0).unwrap() }', r"borrowed affine"),
        ("own_pattern_projection", 'fn bad(xs: Vec[Option[Own[Int]]]) -> Own[Int] { if let Some(x) = xs[0] { return x }; Own.new(0) }', r"borrowed affine"),
        ("own_filled", 'fn main() { let xs = Vec.filled(2, Own.new(1)) }', r"affine"),
        ("missing_own", 'struct S { x: Own[Int] } fn main() { let s = S {} }', r"initializer"),
        ("missing_shared", 'struct S { x: Shared[Int] } fn main() { let s = S {} }', r"initializer"),
        ("missing_weak", 'struct S { x: Weak[Int] } fn main() { let s = S {} }', r"initializer"),
        ("missing_vec", 'struct S { x: Vec[Int] } fn main() { let s = S {} }', r"initializer"),
        ("missing_heap_map", 'struct S { x: HeapMap[Int, Int] } fn main() { let s = S {} }', r"initializer"),
        ("missing_heap_set", 'struct S { x: HeapSet[Int] } fn main() { let s = S {} }', r"initializer"),
        ("shared_null", 'fn main() { let x: Shared[Int] = Shared.null() }', r"not available"),
        ("shared_from_handle", 'fn main() { unsafe { let x: Shared[Int] = Shared.from_handle(1) } }', r"not available"),
        ("shared_handle", 'fn main() { let h = Shared.new(1).handle() }', r"not available"),
        ("shared_retain", 'fn main() { Shared.new(1).retain() }', r"not available"),
        ("shared_release", 'fn main() { Shared.new(1).release() }', r"not available"),
        ("retired_shared_vec", 'fn main() { let x: SharedVec[Int] = SharedVec.new(); x.free() }', r"type arguments|unknown type"),
        ("retired_shared_map", 'fn main() { let x: SharedMap[Int, Int] = SharedMap.new(); x.free() }', r"type arguments|unknown type"),
        ("retired_shared_set", 'fn main() { let x: SharedSet[Int] = SharedSet.new(); x.free() }', r"type arguments|unknown type"),
    ]
    phase5_start = len(cases)
    for container in ("Vec[Int]", "HeapMap[String,Int]", "HeapSet[Int]", "Own[Int]", "List[Int]"):
        cases.append(("shared_container", f"struct S {{ items: {container} }} fn bad(x: Shared[S]) {{}}", r"Syncable"))
    for wrapper in ("Mutex", "RwLock"):
        for payload in ("List[Int]", "Buf", "MutexGuard[Int]"):
            cases.append(("lock_payload", f"fn bad(x: {payload}) {{ let lock = {wrapper}.new(x) }}", r"Sendable"))
    for wrapper in ("Shared", "RwReadGuard", "Frozen"):
        for change in ("s.x = 2", "s.x += 2", "s.bump()", "change(inout s.x)"):
            cases.append(("readonly_projection", f"""struct S {{ x: Int }}
impl S {{ fn bump(mut self) {{ self.x += 1 }} }}
fn change(inout x: Int) {{ x = 2 }}
fn bad(s: {wrapper}[S]) {{ {change} }}""", r"read.only|mutat|inout"))
    for wrapper, container, op in (
        ("RwReadGuard", "Vec[Int]", "push(3)"), ("RwReadGuard", "HeapMap[Int, Int]", "del(3)"),
        ("Frozen", "List[Int]", "push(3)"), ("Frozen", "Map[Int, Int]", "set(2, 3)"),
    ):
        cases.append(("readonly_collection", f"struct S {{ items: {container} }} fn bad(s: {wrapper}[S]) {{ s.items.{op} }}", r"read.only|mutat"))
    for api in ("http", "net"):
        for binding, expr in (("let xs: Vec[Int] = Vec.new()", "xs.len()"),
                              ("let xs = [1]", "xs.len()"), ("let mut n = 7", "n")):
            cases.append(("worker_capture", f"""import std.{api}
fn main() {{
    {binding}
    let handler = |fd: Int| {{ assert_eq(fd, {expr}) }}
    let _ = {api}.serve("127.0.0.1", 0, 2, handler)
}}""", r"Syncable|capture|worker|affine"))
    cases.extend([
        ("escape_guard", 'struct S { text: String } fn bad(s: Mutex[S]) -> String { let g = s.lock(); g.text }', r"borrow|scope"),
        ("unlock_guard", 'struct S { items: Vec[Int] } fn bad(s: Mutex[S]) { let g = s.lock(); let xs = g.items; g.unlock(); assert_eq(xs.len(), 0) }', r"borrow|unlock|moved"),
        ("outer_guard_view", 'struct S { text: String } fn bad(s: Mutex[S]) { let mut text = ""; { let g = s.lock(); text = g.text }; println(text) }', r"borrow|scope|outliv"),
        ("escape_guard_env", 'import std.lmdb\nstruct S { env: lmdb.Env } fn bad(s: RwLock[S]) -> lmdb.Env { let g = s.read(); g.env }', r"borrow|scope"),
        ("relock_guard_env", 'import std.lmdb\nfn bad(s: RwLock[lmdb.Env]) { let g = s.read(); let detached = Mutex.new(g.get()) }', r"borrow|scope"),
        ("guard_inout_invalidates_view", 'struct S { text: String } fn update(inout x: String) { x = "new" } fn bad(s: Mutex[S]) { let g = s.lock(); let old = g.text; update(inout g.text); println(old) }', r"borrow|invalidat"),
        ("escape_guard_txn", 'import std.lmdb\nstruct S { env: lmdb.Env } fn bad(s: RwLock[S]) -> lmdb.Txn { let g = s.read(); g.env.begin_ro().unwrap() }', r"borrow|scope"),
        ("unlock_guard_txn", 'import std.lmdb\nstruct S { env: lmdb.Env } fn bad(s: RwLock[S]) { let g = s.read(); let tx = g.env.begin_ro().unwrap(); g.unlock(); let _ = tx }', r"borrow|scope|live"),
        ("freeze_vec", 'fn bad(xs: Vec[Int]) { let f = Frozen.new(xs) }', r"freezable"),
        ("freeze_file", 'import std.fs\nfn bad(f: fs.File) { let x = Frozen.new(f) }', r"freezable"),
        ("retired_lock_type", 'import std.sync\nfn bad(x: sync.Mutex) {}', r"unknown type"),
        ("retired_rwlock_type", 'import std.sync\nfn bad(x: sync.RwLock) {}', r"unknown type"),
        ("readonly_helper", 'struct S { items: Vec[Int] } fn append(xs: Vec[Int]) { xs.push(1) } fn bad(m: RwLock[S]) { let g = m.read(); append(g.items) }', r"read.only"),
        ("readonly_method_body", 'struct S { items: Vec[Int] } impl S { fn append(self) { self.items.push(1) } } fn bad(m: RwLock[S]) { let g = m.read(); g.append() }', r"read.only"),
        ("guard_replacement", 'struct S { items: Vec[Int] } fn bad(m: Mutex[S]) { let g = m.lock(); let xs = g.items; g.set(S { items: Vec.new() }); assert_eq(xs.len(), 0) }', r"borrowed view|invalidated"),
        ("retired_mutex", 'import std.sync\nfn main() { let m = sync.mutex() }', r"unknown|undefined"),
        ("retired_rwlock", 'import std.sync\nfn main() { let rw = sync.rwlock() }', r"unknown|undefined"),
    ])
    for i, (name, code, diagnostic) in enumerate(cases, 1):
        result, c = emit(tmp, f"reject_{i}", code)
        try:
            require(result, result.returncode != 0 and not c.exists())
            require(result, re.search(rf"reject_{i}\.keel:\d+:", result.stdout))
            require(result, re.search(diagnostic, result.stdout, re.I))
        except AssertionError as error:
            raise AssertionError(f"{name}: {error}") from error
    stage0 = ROOT / "build/keel0"
    for i, (name, code, _) in enumerate(cases[phase5_start:]):
        source = tmp / f"bootstrap_reject_{i}.keel"
        c = source.with_suffix(".c")
        source.write_text(f"module bootstrap_reject_{i}\n{code}\n")
        result = run(stage0, "emit-c", source, "-o", c)
        if result.returncode == 0 or c.exists():
            raise AssertionError(f"Stage 0 accepted {name}\n{code}")


def check_valid_types(tmp):
    (tmp / "handles.keel").write_text("""module handles
pub opaque type Handle
@unsafe extern "C" fn raw() -> Handle = "keel_cpu_count"
impl Handle {
    @unsafe pub fn copy(self) -> Handle { self }
}
pub @unsafe fn acquire() -> Handle { raw().copy() }
pub fn get() -> Handle { unsafe { acquire() } }
""")
    binary = build(tmp, "valid_types", """
import handles
fn pass(x: Handle) -> Handle { x }
fn widen(x: Byte) -> Int { x + 1 }
fn lift(x: Option[Int]) -> Int ! String { x ?? 3 }
fn main() {
    let h: handles.Handle = handles.get()
    let copy = || { return h }
    assert(pass(copy()) == h)
    assert_eq(widen(255), 256)
    assert_eq(lift(2).unwrap(), 2)
    assert_eq(match false { any => !any }, true)
}
""")
    result = run(binary)
    require(result, result.returncode == 0)


def check_traps(tmp):
    for name, expr, diagnostic in [
        ("division_zero", "10 / 0", "division by zero"),
        ("modulo_zero", "10 % 0", "modulo by zero"),
        ("division_overflow", f"{MIN} / -1", "integer overflow"),
        ("addition_overflow", f"{MAX} + 1", "integer overflow"),
        ("subtraction_overflow", f"{MIN} - 1", "integer overflow"),
        ("multiplication_overflow", f"{MAX} * 2", "integer overflow"),
        ("negation_overflow", f"-{MIN}", "integer overflow"),
    ]:
        binary = build(tmp, name, f"fn main() {{ println(({expr}).to_string()) }}")
        result = run(binary)
        require(result, result.returncode != 0 and diagnostic in result.stdout)


def check_wrapping_and_shift(tmp):
    binary = build(tmp, "wrapping_and_shift", f"""
const MIN: Int = -9223372036854775808
const MAX: Int = {MAX} - 0

struct Counter {{ count: Int }}
fn index(inout calls: Int) -> Int {{
    calls += 1
    0
}}

fn main() {{
    assert_eq(MIN, {MIN})
    assert_eq(MIN.wrapping_neg(), MIN)
    assert_eq(MIN.wrapping_sub(1), MAX)
    assert_eq(MAX.wrapping_add(1), MIN)
    assert_eq(MAX.wrapping_mul(2), -2)
    assert_eq(MIN % -1, 0)
    assert_eq(1 << 64, 1)
    assert_eq(1 << -1, MIN)
    assert_eq(MIN >> 65, -4611686018427387904)
    assert_eq(MIN >>> 63, 1)
    assert(match MIN {{ -9223372036854775808 => true, _ => false }})

    let mut calls = 0
    let mut counters = [Counter {{ count: 2 }}]
    counters[index(inout calls)].count *= 3
    assert_eq(calls, 1)
    assert_eq(counters[0].count, 6)
    let mut values = [2]
    values[index(inout calls)] += 9
    assert_eq(calls, 2)
    assert_eq(values[0], 11)

    let mut iterations = 0
    for i in (MAX - 1)..=MAX {{
        iterations += 1
        if i == MAX {{ continue }}
    }}
    assert_eq(iterations, 2)
}}
""", "-fsanitize=undefined", "-fno-sanitize-recover=undefined")
    result = run(binary)
    require(result, result.returncode == 0 and "runtime error" not in result.stdout)


def check_arena_and_views(tmp):
    binary = build(tmp, "regions", """
import std.net
import std.os

fn change(inout s: String) { s = "a" + "b" }
fn early() -> String {
    arena { let waste = "abc" + "def"; return "static" }
}
fn heap_strings() -> Vec[String] {
    arena {
        let v: Vec[String] = Vec.new()
        v.push("heap" + " string")
        v
    }
}
fn fail() -> Int ! Err { Err("dynamic" + " error") }
fn propagate() -> Int ! Err {
    arena { arena { let n = fail()?; return n } }
}
fn main() {
    arena { let mut temp = ""; change(inout temp); assert_eq(temp, "ab") }
    let s = "outside" + "!"
    assert_eq(arena { s.slice(0, 3) }, "out")
    assert_eq(early(), "static")
    let heap = heap_strings()
    assert_eq(heap[0], "heap string")
    let bytes = net.bytesbuf(1)
    bytes.append("abc")
    let snapshot = bytes.view().slice(1, 3).copy()
    bytes.clear()
    bytes.append("new data")
    assert_eq(snapshot, "bc")
    let mut strings: Vec[String] = Vec.new()
    arena { strings.push("ab" + "cd") }
    let mut names: HeapMap[String, String] = HeapMap.new()
    let mut ids: HeapMap[Int, Bytes] = HeapMap.new()
    arena {
        names.set("key", strings.get(0))
        ids.set(2, ("raw" + " data").as_bytes())
    }
    let fetched = names.get("key")
    names.set("key", "other")
    names.clear()
    assert_eq(fetched, "abcd")
    assert_eq(ids.get(2).as_str(), "raw data")
    ids.del(2)
    assert_eq(ids.get_or(2, "default".as_bytes()).as_str(), "default")
    let saved = strings.get(0).copy()
    strings.clear()
    assert_eq(saved, "abcd")
    let result = propagate()
    let junk = "another" + " allocation"
    assert_eq(result.error().internal_msg, "dynamic error")
    let used = os.arena_used()
    for i in 0..4 {
        arena {
            let scratch = "temporary" + i.to_string()
            if i == 3 { break }
            continue
        }
    }
    assert_eq(os.arena_used(), used)
    let mut a = [1]
    let mut b = a
    b.push(99)
    assert_eq(a.len(), 1)
    let mut m: Map[String, Int] = Map.new()
    m.set("key", 1)
    let mut n = m
    n.set("key", 2)
    assert_eq(m.get("key").unwrap(), 1)
}
""")
    result = run(binary)
    require(result, result.returncode == 0)


def check_scoped_views(tmp):
    failures = {
        "return_view": """
fn bad(v: Vec[String]) -> String { v.get(0).slice(0, 1) }
""",
        "owner_alias": """
fn bad(v: Own[Vec[String]]) {
    let s = v.get().get(0)
    v.get().set(0, "replacement")
    println(s)
}
""",
        "owner_scope": """
fn bad() {
    let s = {
        let v: Vec[String] = Vec.filled(1, "word")
        v[0]
    }
    println(s)
}
""",
        "owner_projection": """
struct Bag { words: Vec[String] }
fn bad(b: Bag) {
    let s = b.words.get(0)
    b.words.clear()
    println(s)
}
""",
        "option_projection": """
import std.lmdb
fn bad(inout t: lmdb.Txn) {
    if let Some(s) = t.get(0, "key") {
        let suffix = s.slice(1, s.len()).as_bytes()
        t.abort()
        println(suffix.as_str())
    }
}
""",
        "cursor_transaction": """
import std.lmdb
fn bad(inout t: lmdb.Txn) {
    let c = t.cursor(0)
    let s = c.val()
    t.abort()
    println(s)
}
""",
        "cursor_after_transaction": """
import std.lmdb
fn bad(inout t: lmdb.Txn) {
    let c = t.cursor(0)
    t.abort()
    println(c.val())
}
""",
        "buffer_after_move": """
import std.net
fn bad() {
    let b = net.bytesbuf(1)
    {
        let moved = b
        moved.append("a")
    }
    println(b.view())
}
""",
        "temporary_owner": """
import std.net
fn bad() {
    let view = net.BytesBuf.new(1).view()
    println(view)
}
""",
        "transfer_caller_buffer": """
import std.net
fn bad(b: net.BytesBuf) -> net.BytesBuf { b }
""",
        "propagated_borrowed_error": """
fn bad(v: Vec[String]) -> Int ! Err {
    let failure: Result[Int] = Err(v.get(0))
    let n = failure?
    ok(n)
}
""",
        "closed_cursor_step": """
import std.lmdb
fn bad(inout t: lmdb.Txn) {
    let c = t.cursor(0)
    t.abort()
    let _ = c.next()
}
""",
        "persistent_view": """
fn bad() {
    let escaped: List[String] = List.new()
    {
        let v: Vec[String] = Vec.filled(1, "a")
        escaped.push(v.get(0))
    }
}
""",
        "loop_carried_chain": """
fn bad(v: Vec[String], n: Int) {
    let mut first = ""
    let mut second = ""
    let mut third = ""
    for i in 0..n {
        third = second
        second = first
        first = v.get(0)
    }
    v.clear()
    println(third)
}
""",
        "loop_break_borrow": """
fn bad(v: Vec[String], flag: Bool) {
    let mut kept = ""
    while true {
        if flag { kept = v.get(0); break } else { kept = "" }
    }
    v.clear()
    println(kept)
}
""",
        "borrowed_call": """
fn mutate(v: Vec[String], change: Bool) {
    if change { v.clear(); return }
}
fn forward(s: String) -> String { s }
fn bad(v: Vec[String]) {
    let s = forward(v[0])
    mutate(v, true)
    println(s)
}
""",
        "loop_carried_view": """
fn bad(v: Vec[String]) {
    let s = v.get(0)
    for _ in 0..2 {
        println(s)
        v.set(0, "next")
    }
}
""",
    }
    for name, code in failures.items():
        result, c = emit(tmp, name, code + "\nfn main() {}")
        require(result, result.returncode != 0 and not c.exists())
        require(result, re.search(r"borrowed (?:view|affine)|temporary owner|use of moved value", result.stdout))

    binary = build(tmp, "view_snapshots", """
struct Item { label: String }
fn main() {
    let v: Vec[String] = Vec.filled(1, "original")
    let v2: Vec[String] = Vec.new()
    v2.push(v[0])
    v.set(0, v.get(0))
    let alternative = v.get(0)
    if false { v.clear() } else { assert_eq(alternative, "original") }
    let saved = v[0].as_bytes().copy()
    let persistent = Shared.new(v[0])
    let item = Own.new(Item { label: "" })
    item.label = v[0]
    v.clear()
    assert_eq(item.label, "original")
    assert_eq(persistent.get(), "original")
    assert_eq(saved.as_str(), "original")
    assert_eq(v2.get(0), "original")
}
""")
    result = run(binary)
    require(result, result.returncode == 0)


def check_cow_borrows(tmp):
    source = """
fn sum(xs: List[Int], sm: Map[String, Int], im: Map[Int,Int]) -> Int {
    let mut v = 0
    for x in xs { v += x }
    v + sm.len() + im.len()
}
fn local_set(xs: List[Int]) -> Int { xs[0] = 9; xs[0] }
fn snapshot(inout xs: List[Int], before: List[Int]) -> Int { xs[0] = 10; before[0] }
fn read(xs: List[Int], ignore: Int) -> Int { xs[0] }
fn main() {
    let mut xs = [2]
    let sm: Map[String,Int] = Map.new()
    let im: Map[Int,Int] = Map.new()
    assert_eq(sum(xs, sm, im), 2)
    assert_eq(local_set(xs), 9)
    assert_eq(xs[0], 2)
    assert_eq(snapshot(inout xs,xs), 2)
    assert_eq(read(xs,{xs[0] = 12; 0}),10)
}
"""
    result, c = emit(tmp, "cow_borrows", source)
    require(result, result.returncode == 0)
    body = re.search(r"static int64_t m_cow_borrows__sum\([^;{]*\) \{(.*?)(?=^static )", c.read_text(), re.S | re.M)
    assert body and "clone_shallow(" not in body[1] and "_release(" not in body[1] and "keel_cleanup_" not in body[1]
    result = run(build(tmp, "cow_borrows", source))
    require(result, result.returncode == 0)


def check_arc_borrows(tmp):
    result, c = emit(tmp, "arc_borrows", """
struct Sub { id: Int }
fn first(subs: Vec[Shared[Sub]]) -> Int { let sub = subs[0]; sub.id }
fn own_tail() -> Shared[Sub] { let sub = Shared.new(Sub { id: 1 }); sub }
fn own_return() -> Shared[Sub] { let sub = Shared.new(Sub { id: 2 }); return sub }
fn borrowed(sub: Shared[Sub]) -> Shared[Sub] { sub }
fn main() {}
""")
    require(result, result.returncode == 0)
    code = c.read_text()

    def body(name):
        match = re.search(rf"^static [^;\n]+ {name}\([^;{{]*\) \{{(.*?)^\}}", code, re.S | re.M)
        assert match, name
        return match[1]

    def retains(function):
        count = function.count("keel_shared_retain(")
        for helper in re.findall(r"(__keel_cow_\w+)_copy\(", function):
            count += body(helper).count("keel_shared_retain(")
        return count

    first = body("m_arc_borrows__first")
    assert retains(first) == 0 and "_release(" not in first and "keel_cleanup_" not in first
    assert retains(body("m_arc_borrows__own_tail")) == 0
    assert retains(body("m_arc_borrows__own_return")) == 0
    assert retains(body("m_arc_borrows__borrowed")) == 1


def check_managed_heap(tmp):
    result, c = emit(tmp, "managed_heap", """
import std.sync
struct Counter { drops: sync.AtomicInt }
struct Catalog { labels: Set[String], entries: Map[Int, Option[List[Bytes]]], host: Frozen[String] }

fn catalog() -> Frozen[Catalog] {
    arena {
        let mut labels: Set[String] = Set.new()
        labels.add("api" + "-worker")
        let mut entries: Map[Int, Option[List[Bytes]]] = Map.new()
        entries.set(7, Some([("hello" + "-world").as_bytes()]))
        Frozen.new(Catalog { labels: labels, entries: entries, host: Frozen.new("local" + "host") })
    }
}
struct Client { count: Shared[Counter], subs: Mutex[Vec[Shared[Sub]]] }
struct Sub { count: Shared[Counter], client: Weak[Client] }
impl Client { fn drop(mut self) { let _ = self.count.drops.add(1) } }
impl Sub { fn drop(mut self) { let _ = self.count.drops.add(1) } }

fn make_cycle(count: Shared[Counter]) -> Weak[Client] {
    let cli = Shared.new(Client { count: count, subs: Mutex.new(Vec.new()) })
    let sub = Shared.new(Sub { count: count, client: cli.downgrade() })
    { let guard = cli.subs.lock(); guard.push(sub) }
    {
        let saved = sub.client.upgrade()
        assert(saved.is_some())
        assert(saved.unwrap() == cli)
    }
    cli.downgrade()
}
struct Item { count: Shared[Counter], label: String }
impl Item { fn drop(mut self) { let _ = self.count.drops.add(1) } }

fn capture(it: Shared[Item]) -> fn() -> String {
    || it.label.copy()
}

fn read_after_callback(change: fn() -> Unit, item: Shared[Item]) {
    change()
    assert_eq(item.label, "original")
}

fn main() {
    for _ in 0..25 {
        let f = catalog()
        assert(f.labels.has("api-worker"))
        assert_eq(f.host.get(), "localhost")
        assert_eq(f.entries.get(7).unwrap().unwrap()[0].as_str(), "hello-world")
    }
    let counter = Shared.new(Counter { drops: sync.atomic_int(0) })
    let expired = make_cycle(counter)
    assert_eq(counter.drops.load(), 2)
    assert(expired.upgrade().is_none())
    {
        let m: HeapMap[String, Own[Item]] = HeapMap.new()
        m.set("k", Own.new(Item { count: counter, label: "one" + "!" }))
        m.set("k", Own.new(Item { count: counter, label: "two" + "!" }))
        assert_eq(counter.drops.load(), 3)
        m.clear()
        assert_eq(counter.drops.load(), 4)
        let outer: Vec[Vec[Own[Item]]] = Vec.new()
        let items: Vec[Own[Item]] = Vec.new()
        items.push(Own.new(Item { count: counter, label: "three" + "!" }))
        outer.push(items)
        outer.remove_swap(0)
        assert_eq(counter.drops.load(), 5)
    }
    {
        let f = {
            let item = Shared.new(Item { count: counter, label: "captured" })
            capture(item)
        }
        assert_eq(f(), "captured")
        assert_eq(counter.drops.load(), 5)
    }
    assert_eq(counter.drops.load(), 6)
    {
        let mut item = Shared.new(Item { count: counter, label: "original" })
        read_after_callback(|| { item = Shared.new(Item { count: counter, label: "updated" }) }, item)
        assert_eq(item.label, "updated")
    }
    assert_eq(counter.drops.load(), 8)
    {
        let shared = Shared.new(Item { count: counter, label: "set" })
        let weak = shared.downgrade()
        let live: HeapSet[Shared[Item]] = HeapSet.new()
        live.add(shared)
        live.add(shared)
        assert_eq(live.len(), 1)
        live.del(shared)
        assert(live.is_empty())
        let dead: HeapSet[Weak[Item]] = HeapSet.new()
        dead.insert(weak)
        assert(dead.has(weak))
    }
    assert_eq(counter.drops.load(), 9)
    {
        let children: HeapSet[Own[Item]] = HeapSet.new()
        children.add(Own.new(Item { count: counter, label: "unique" }))
        let outer: HeapSet[HeapSet[Own[Item]]] = HeapSet.new()
        outer.insert(children)
        outer.clear()
        assert_eq(counter.drops.load(), 10)
    }
}
""")
    require(result, result.returncode == 0)
    binary = tmp / "managed_heap"
    cc = os.environ.get("CC", "clang")
    if sys.platform == "darwin" and "CC" not in os.environ:
        for prefix in ("/opt/homebrew", "/usr/local"):
            llvm = Path(prefix) / "opt/llvm/bin/clang"
            if llvm.exists():
                cc = str(llvm)
                break
    result = run(
        cc, "-std=c11", "-O1", "-g",
        "-fsanitize=address,undefined", "-fno-omit-frame-pointer",
        "-I", ROOT / "runtime", "-I", ROOT / "runtime/lmdb",
        c, ROOT / "runtime/keel_rt.c", ROOT / "build/libkeel_rt.a",
        "-lsqlite3", "-lm", "-lpthread", "-o", binary,
    )
    require(result, result.returncode == 0)
    result = subprocess.run(
        [binary], cwd=ROOT, env={**ENV, "ASAN_OPTIONS": "detect_leaks=1"},
        text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60,
    )
    require(result, result.returncode == 0)


def check_handle_sets(tmp):
    binary = build(tmp, "handle_sets", """
import std.sync
struct Counter { drops: sync.AtomicInt }
struct Probe { log: Shared[Counter] }
impl Probe { fn drop(mut self) { let _ = self.log.drops.add(1) } }

fn main() {
    let log = Shared.new(Counter { drops: sync.atomic_int(0) })
    let owners: HeapSet[Own[Probe]] = HeapSet.new()
    owners.insert(Own.new(Probe { log: log }))
    assert_eq(owners.len(), 1)
    owners.clear()
    assert_eq(log.drops.load(), 1)

    let strong = Shared.new(9)
    let aliases: HeapSet[Shared[Int]] = HeapSet.new()
    aliases.add(strong)
    aliases.insert(strong)
    assert_eq(aliases.len(), 1)
    assert(aliases.has(strong))
    aliases.del(strong)
    assert(!aliases.has(strong))

    let weak = strong.downgrade()
    let weak_set: HeapSet[Weak[Int]] = HeapSet.new()
    weak_set.insert(weak)
    assert(weak_set.has(weak))
    weak_set.del(weak)
    assert(weak_set.is_empty())
    let weak_map: HeapMap[Int, Weak[Int]] = HeapMap.new()
    weak_map.set(0, weak)
    if let Some(stored) = weak_map.get(0) {
        assert_eq(stored.upgrade().unwrap().get(), 9)
    } else {
        assert(false)
    }

    let options: HeapSet[Option[Shared[Int]]] = HeapSet.new()
    options.add(None)
    options.add(Some(strong))
    assert_eq(options.len(), 2)
    assert(options.has(None))
    assert(options.has(Some(strong)))

    let vectors: HeapSet[Vec[Int]] = HeapSet.new()
    vectors.add(Vec.filled(1, 7))
    assert_eq(vectors.len(), 1)
    let maps: HeapSet[HeapMap[Int, Int]] = HeapSet.new()
    let map: HeapMap[Int, Int] = HeapMap.new()
    map.set(0, 3)
    maps.add(map)
    assert_eq(maps.len(), 1)
}
""")
    result = run(binary)
    require(result, result.returncode == 0)


def check_nested_persistence(tmp):
    binary = build(tmp, "nested_persistence", """
struct Inner { text: String, detail: (String, Option[Bytes]) }
enum Variant { Data(contents: Inner) }
struct Outer { inner: Inner, variant: Variant, result: Result[String] }

fn main() {
    let shared = Shared.new(Outer {
        inner: Inner { text: "shared" + " text", detail: ("tuple" + " text", Some(("optional" + " bytes").as_bytes())) },
        variant: Variant.Data(Inner { text: "enum" + " text", detail: ("", None) }),
        result: Err("result" + " error")
    })
    let own = Own.new(Inner { text: "owned" + " text", detail: ("", None) })
    arena {
        own.detail = ("nested" + " replacement", Some(("owned" + " bytes").as_bytes()))
    }
    assert_eq(shared.inner.text, "shared text")
    assert_eq(shared.inner.detail.0, "tuple text")
    assert_eq(shared.inner.detail.1.unwrap().as_str(), "optional bytes")
    match shared.variant { Variant.Data(v) => assert_eq(v.text, "enum text") }
    assert_eq(shared.result.error().internal_msg, "result error")
    assert_eq(own.text, "owned text")
    assert_eq(own.detail.0, "nested replacement")
    assert_eq(own.detail.1.unwrap().as_str(), "owned bytes")
}
""")
    result = run(binary)
    require(result, result.returncode == 0)


def check_worker_locks(tmp):
    import concurrent.futures
    import socket
    import time

    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    binary = build(tmp, "worker_locks", """
import std.net
import std.os
struct State { counter: Mutex[Int], calls: RwLock[Int] }
fn main() {
    let state = Shared.new(State { counter: Mutex.new(0), calls: RwLock.new(0) })
    let label = "count-" + 42.to_string()
    let handler = |fd: Int| {
        assert_eq(label, "count-42")
        let ticket = {
            let g = state.counter.lock()
            let n = g.get() + 1
            g.set(n)
            n
        }
        { let w = state.calls.write(); w.set(w.get() + 1) }
        { let r = state.calls.read(); assert(r.get() > 0) }
        let _ = net.write(fd, ticket.to_string())
    }
    unsafe { os.arena_reset_current() }
    let junk = Buf.new(1024)
    for i in 0..128 { junk.push(i.to_string()) }
    let _ = net.serve("127.0.0.1", PORT, 4, handler)
}
""".replace("PORT", str(port)))
    with subprocess.Popen([binary], cwd=ROOT, env=ENV) as server:
        def request(_):
            with socket.create_connection(("127.0.0.1", port), timeout=5) as conn:
                return int(conn.makefile("rb").read())
        try:
            deadline = time.monotonic() + 5
            while True:
                try:
                    assert request(None) == 1
                    break
                except ConnectionRefusedError:
                    if server.poll() is not None or time.monotonic() >= deadline:
                        raise
                    time.sleep(0.02)
            with concurrent.futures.ThreadPoolExecutor(16) as clients:
                assert sorted(clients.map(request, range(256))) == list(range(2, 258))
        finally:
            server.kill()


def exercise_trap_server(binary):
    import socket
    import time

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        addr = listener.getsockname()

    with subprocess.Popen([binary, str(addr[1])], cwd=ROOT, env=ENV) as server:
        def request(cmd):
            with socket.create_connection(addr, timeout=5) as conn:
                conn.sendall(cmd)
                return conn.makefile("rb").read()

        def descriptor_count():
            if sys.platform == "darwin":
                import ctypes
                proc = ctypes.CDLL("/usr/lib/libproc.dylib")
                fds = ctypes.create_string_buffer(8192)
                size = proc.proc_pidinfo(server.pid, 1, 0, fds, len(fds))
                assert 0 < size < len(fds)
                return size // 8
            return len(os.listdir(f"/proc/{server.pid}/fd"))

        try:
            deadline = time.monotonic() + 10
            while True:
                try:
                    assert request(b"p") == b"0,0,0"
                    break
                except ConnectionRefusedError:
                    if server.poll() is not None or time.monotonic() >= deadline:
                        raise
                    time.sleep(0.02)
            with socket.create_connection(addr, timeout=10) as sibling:
                sibling.sendall(b"w")
                assert sibling.recv(1) == b"w"
                fd_count = descriptor_count()
                for _ in range(50):
                    assert request(b"t") == b""
                    state = request(b"p")
                    assert state == b"54321,0,0", state
                assert descriptor_count() == fd_count
                for cmd, log in [(b"r", 7), (b"f", 61), (b"d", 61), (b"b", 8), (b"l", 89)]:
                    assert request(cmd) == b""
                    state = request(b"p")
                    assert state == f"{log},0,0".encode(), (cmd, state)
                assert request(b"n") == b""
                assert request(b"p") == b"4321,0,0"
                assert request(b"s") == b""
                log, depth, drops = map(int, request(b"p").split(b","))
                assert log == 4321 and depth > 0 and drops == depth, (log, depth, drops)
                sibling.sendall(b"w")
                assert sibling.recv(1) == b"w"
            assert request(b"q") == b""
            assert server.wait(timeout=10) == 0
        finally:
            if server.poll() is None:
                server.kill()


def check_trap_cleanup(tmp):
    binary = tmp / "trap_cleanup"
    result = run(KEEL, "build", "--release", ROOT / "tests/trap_cleanup.keel", "-o", binary)
    require(result, result.returncode == 0)
    exercise_trap_server(binary)
    stage0 = ROOT / "build/keel0"
    result = run(stage0, "build", "--release", ROOT / "tests/trap_cleanup.keel", "-o", binary)
    require(result, result.returncode == 0)
    exercise_trap_server(binary)


def main():
    with TemporaryDirectory(prefix="keel-safety-") as temp:
        tmp = Path(temp)
        check_errors(tmp)
        check_valid_types(tmp)
        check_arena_and_views(tmp)
        check_scoped_views(tmp)
        check_cow_borrows(tmp)
        check_arc_borrows(tmp)
        check_managed_heap(tmp)
        check_handle_sets(tmp)
        check_nested_persistence(tmp)
        check_worker_locks(tmp)
        check_traps(tmp)
        check_trap_cleanup(tmp)
        check_wrapping_and_shift(tmp)
    print("Phase 1–6 safety tests passed")


if __name__ == "__main__":
    main()
