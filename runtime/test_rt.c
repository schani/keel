#include "keel_rt.h"
#include <assert.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdio.h>
#include <string.h>

static void echo_handler(int fd, void *ctx) {
    (void)ctx;
    KeelStr req = keel_net_read(fd, 4096);
    if (req.len > 0) {
        KeelStr resp = KEEL_STR("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
        keel_net_write(fd, resp);
    }
}

static void *server_thread(void *arg) {
    int port = (int)(intptr_t)arg;
    keel_net_serve(KEEL_STR("127.0.0.1"), port, 2, echo_handler, NULL);
    return NULL;
}

static void test_arithmetic(void) {
    assert(keel_add_i64(INT64_MIN, 1) == INT64_MIN + 1);
    assert(keel_sub_i64(-1, INT64_MIN) == INT64_MAX);
    assert(keel_mul_i64(INT64_MIN / 2, 2) == INT64_MIN);
    assert(keel_neg_i64(INT64_MAX) == -INT64_MAX);
    assert(keel_div_i64(-17, 3) == -5);
    assert(keel_mod_i64(-17, 3) == -2);
    assert(keel_mod_i64(INT64_MIN, -1) == 0);
    assert(keel_wrapping_add_i64(INT64_MAX, 1) == INT64_MIN);
    assert(keel_wrapping_sub_i64(INT64_MIN, 1) == INT64_MAX);
    assert(keel_wrapping_mul_i64(INT64_MAX, 2) == -2);
    assert(keel_wrapping_neg_i64(INT64_MIN) == INT64_MIN);
    assert(keel_shl_i64(1, -1) == INT64_MIN);
    assert(keel_shl_i64(-1, 65) == -2);
    assert(keel_shr_i64(INT64_MIN, 64) == INT64_MIN);
    assert(keel_shr_i64(-3, 65) == -2);
    assert(keel_shr_i64(INT64_MAX, -1) == 0);
}

static int packed_drops[8];

static void drop_packed(int64_t value) {
    assert(value >= 0 && value < 8);
    packed_drops[value]++;
}

static void test_owned_elements(void) {
    int64_t v = keel_intvec_track(keel_intvec_new(), drop_packed);
    keel_intvec_push(v, 0);
    keel_intvec_set(v, 0, 1);
    keel_intvec_push(v, 2);
    keel_intvec_remove_swap(v, 0);
    assert(keel_intvec_remove_val(v, 2));
    keel_intvec_push(v, 3);
    keel_intvec_clear(v);
    keel_intvec_free(v);
    int64_t sm = keel_strmap_track(keel_strmap_new(), drop_packed);
    keel_strmap_set(sm, KEEL_STR("a"), 4);
    keel_strmap_set(sm, KEEL_STR("a"), 5);
    keel_strmap_del(sm, KEEL_STR("a"));
    keel_strmap_free(sm);
    int64_t im = keel_hintmap_track(keel_hintmap_new(), drop_packed);
    keel_hintmap_set(im, 1, 6);
    keel_hintmap_clear(im);
    keel_hintmap_set(im, 2, 7);
    keel_hintmap_free(im);
    for (int i = 0; i < 8; i++) assert(packed_drops[i] == 1);
}

/* The last element owner can run Keel code that accesses the same container. */
static int64_t reentrant_vec, reentrant_string_map, reentrant_int_map;

static void insert_on_drop(int64_t value) {
    if (value != 1) return;
    if (reentrant_vec) keel_intvec_push(reentrant_vec, 2);
    if (reentrant_string_map) keel_strmap_set(reentrant_string_map, KEEL_STR("new"), 2);
    if (reentrant_int_map) keel_hintmap_set(reentrant_int_map, 22, 2);
}

static void test_reentrant_clear(void) {
    reentrant_vec = keel_intvec_track(keel_intvec_new(), insert_on_drop);
    keel_intvec_push(reentrant_vec, 1);
    keel_intvec_clear(reentrant_vec);
    assert(keel_intvec_len(reentrant_vec) == 1 && keel_intvec_get(reentrant_vec, 0) == 2);
    keel_intvec_free(reentrant_vec);
    reentrant_vec = 0;

    reentrant_string_map = keel_strmap_track(keel_strmap_new(), insert_on_drop);
    keel_strmap_set(reentrant_string_map, KEEL_STR("old"), 1);
    keel_strmap_clear(reentrant_string_map);
    assert(keel_strmap_get(reentrant_string_map, KEEL_STR("new"), 0) == 2);
    keel_strmap_free(reentrant_string_map);
    reentrant_string_map = 0;

    reentrant_int_map = keel_hintmap_track(keel_hintmap_new(), insert_on_drop);
    keel_hintmap_set(reentrant_int_map, 11, 1);
    keel_hintmap_clear(reentrant_int_map);
    assert(keel_hintmap_get(reentrant_int_map, 22, 0) == 2);
    keel_hintmap_free(reentrant_int_map);
    reentrant_int_map = 0;
}

static atomic_int drops;

static void drop_shared(void *p) {
    assert(*(int *)p == 42);
    assert(keel_weak_upgrade(p) == NULL);
    atomic_fetch_add(&drops, 1);
}

static void *release_shared(void *p) {
    keel_shared_release(p);
    return NULL;
}

static void test_shared(void) {
    int *p = keel_shared_alloc_drop(sizeof(*p), drop_shared);
    assert(*p == 0);
    *p = 42;
    void *weak = keel_weak_downgrade(p);
    keel_weak_retain(weak);
    keel_shared_retain(p);
    keel_shared_release(p);
    assert(keel_weak_upgrade(weak) == p);
    keel_shared_release(p);
    assert(atomic_load(&drops) == 0);

    pthread_t thread;
    assert(pthread_create(&thread, NULL, release_shared, p) == 0);
    while (keel_weak_upgrade(weak)) {
        assert(*p == 42);
        keel_shared_release(p);
    }
    assert(pthread_join(thread, NULL) == 0);
    assert(atomic_load(&drops) == 1);
    keel_weak_release(weak);
    assert(keel_weak_upgrade(weak) == NULL);
    keel_weak_release(weak);

    p = keel_shared_alloc(sizeof(*p));
    weak = keel_weak_downgrade(p);
    keel_shared_retain(p);
    assert(!keel_shared_dec(p));
    assert(keel_shared_dec(p));
    keel_shared_free_raw(p);
    assert(keel_weak_upgrade(weak) == NULL);
    keel_weak_release(weak);
    assert(!keel_shared_dec(NULL));
    assert(!keel_weak_downgrade(NULL));
    assert(!keel_weak_upgrade(NULL));
    keel_shared_release(NULL);
    keel_weak_release(NULL);
}

static void test_bytesbuf(void) {
    size_t used = keel_task_heap_used();
    int64_t h = keel_bytesbuf_new(8);
    keel_bytesbuf_append(h, KEEL_STR("abcdef"));
    const char *base = keel_bytesbuf_view(h).ptr;
    keel_bytesbuf_consume(h, 4);
    assert(keel_bytesbuf_view(h).ptr == base + 4);
    keel_bytesbuf_append(h, KEEL_STR("gh"));
    assert(keel_bytesbuf_view(h).ptr == base + 4);
    keel_bytesbuf_append(h, keel_bytesbuf_view(h));
    assert(keel_bytesbuf_view(h).ptr == base);
    assert(keel_str_eq(keel_bytesbuf_view(h), KEEL_STR("efghefgh")));
    keel_bytesbuf_append(h, keel_str_slice(keel_bytesbuf_view(h), 1, 4));
    assert(keel_str_eq(keel_bytesbuf_view(h), KEEL_STR("efghefghfgh")));
    base = keel_bytesbuf_view(h).ptr;
    keel_bytesbuf_consume(h, INT64_MAX);
    assert(keel_bytesbuf_len(h) == 0 && keel_bytesbuf_view(h).ptr == base);
    keel_arena_save();
    keel_bytesbuf_append(h, keel_str_copy(KEEL_STR("a\0b")));
    keel_arena_restore();
    assert(keel_str_eq(keel_bytesbuf_view(h), KEEL_STR("a\0b")));
    keel_bytesbuf_clear(h);
    assert(keel_bytesbuf_len(h) == 0);

    int fd[2];
    assert(pipe(fd) == 0);
    assert(keel_bytesbuf_read_fd_timed(h, fd[0], 8, 5) == -2);
    assert(keel_net_last_timed_out());
    assert(write(fd[1], "1234", 4) == 4);
    assert(keel_bytesbuf_read_fd(h, fd[0], 2) == 2);
    assert(!keel_net_last_timed_out());
    close(fd[1]);
    assert(keel_bytesbuf_read_fd_timed(h, fd[0], 8, 1000) == 2);
    assert(keel_bytesbuf_read_fd(h, fd[0], 8) == 0);
    assert(keel_str_eq(keel_bytesbuf_view(h), KEEL_STR("1234")));
    close(fd[0]);
    keel_bytesbuf_free(h);
    assert(keel_task_heap_used() == used);
}

static int next_cleanup;

static void check_cleanup(void *arg) {
    assert(keel_task_heap_used() > 0);
    assert(*(int *)arg == --next_cleanup);
}

static void test_cleanup(void) {
    int *ids = keel_alloc(140 * sizeof(*ids));
    assert(keel_cleanup_mark() == 0);
    for (int i = 0; i < 140; ++i) {
        ids[i] = i;
        keel_cleanup_push(check_cleanup, &ids[i]);
    }
    assert(keel_cleanup_mark() == 140);
    keel_cleanup_pop();
    next_cleanup = 139;
    keel_cleanup_unwind_to(70);
    assert(keel_cleanup_mark() == 70 && next_cleanup == 70);
    keel_cleanup_unwind_to(0);
    assert(keel_cleanup_mark() == 0 && next_cleanup == 0);
}

/* Keep a real frame live across each recursive call, even at -O3. */
__attribute__((noinline)) static void exhaust_stack(unsigned depth) {
    volatile char frame[1024];
    frame[depth % sizeof(frame)] = (char)depth;
    void (*volatile recurse)(unsigned) = exhaust_stack;
    recurse(depth + 1);
    (void)frame[depth % sizeof(frame)];
}

static pthread_mutex_t trap_lock = PTHREAD_MUTEX_INITIALIZER;

static void check_signal_mask(void) {
    sigset_t mask;
    assert(pthread_sigmask(SIG_SETMASK, NULL, &mask) == 0);
    assert(sigismember(&mask, SIGSEGV) == 0 && sigismember(&mask, SIGBUS) == 0);
}

static void test_non_guard_fault(void) {
    size_t size = (size_t)sysconf(_SC_PAGESIZE);
    void *page = mmap(NULL, size, PROT_NONE, MAP_PRIVATE | MAP_ANON, -1, 0);
    assert(page != MAP_FAILED);
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        alarm(3);
        (void)*(volatile char *)page;
        _exit(1);
    }
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFSIGNALED(status) && (WTERMSIG(status) == SIGSEGV || WTERMSIG(status) == SIGBUS));
    assert(munmap(page, size) == 0);
}

static void check_live_frame(void *arg) {
    assert(*(int *)arg == 42);
}

static void trap_in_cleanup(void *arg) {
    (void)arg;
    int local = 42;
    keel_cleanup_register(check_live_frame, &local, true);
    keel_trap("nested cleanup");
}

static void safety_handler(int fd, void *ctx) {
    (void)ctx;
    assert(keel_cleanup_mark() == 0);
    check_signal_mask();
    KeelStr cmd = keel_net_read(fd, 1);
    assert(cmd.len == 1);
    if (cmd.ptr[0] == 'p') {
        assert(next_cleanup == 0);
        assert(pthread_mutex_trylock(&trap_lock) == 0);
        pthread_mutex_unlock(&trap_lock);
        assert(keel_net_write(fd, KEEL_STR("p")) == 1);
        return;
    }
    if (cmd.ptr[0] == 'b') {
        test_non_guard_fault();
        int64_t h = keel_bytesbuf_new(8);
        assert(keel_bytesbuf_read_fd_timed(h, fd, 1, 5) == -2);
        assert(keel_net_last_timed_out());
        assert(keel_net_write(fd, KEEL_STR("r")) == 1);
        assert(keel_bytesbuf_read_fd(h, fd, 8) == 1);
        assert(!keel_net_last_timed_out());
        assert(keel_net_write(fd, keel_bytesbuf_view(h)) == 1);
        keel_bytesbuf_free(h);
        return;
    }

    keel_mutex_lock((int64_t)(uintptr_t)&trap_lock);
    next_cleanup = 80;
    for (int i = 0; i < next_cleanup; ++i) {
        int *arg = keel_alloc(sizeof(*arg));
        *arg = i;
        keel_cleanup_push(check_cleanup, arg);
    }
    int local = 1;
    keel_cleanup_register(check_live_frame, &local, true);
    local = 42;
    switch (cmd.ptr[0]) {
    case 't': keel_cleanup_register(trap_in_cleanup, NULL, true); keel_trap("outer trap");
    case 'a': (void)keel_add_i64(INT64_MAX, 1); break;
    case 's': (void)keel_sub_i64(INT64_MIN, 1); break;
    case 'm': (void)keel_mul_i64(INT64_MIN, -1); break;
    case 'n': (void)keel_neg_i64(INT64_MIN); break;
    case 'd': (void)keel_div_i64(INT64_MIN, -1); break;
    case '/': (void)keel_div_i64(1, 0); break;
    case '%': (void)keel_mod_i64(1, 0); break;
    case 'x': exhaust_stack(0); break;
    }
    assert(0 && "expected fiber trap");
}

static void *safety_server(void *arg) {
    int port = (int)(intptr_t)arg;
    assert(keel_net_serve(KEEL_STR("127.0.0.1"), port, 1, safety_handler, NULL) == 0);
    return NULL;
}

static int64_t send_command(int port, char cmd) {
    int64_t fd = -1;
    for (int i = 0; i < 100 && fd < 0; ++i) {
        fd = keel_net_connect(KEEL_STR("127.0.0.1"), port);
        if (fd < 0) keel_sleep_ms(10);
    }
    assert(fd >= 0);
    assert(keel_net_write(fd, (KeelStr){&cmd, 1}) == 1);
    return fd;
}

static void test_fiber_safety(void) {
    int port = 19877;
    pthread_t thread;
    assert(pthread_create(&thread, NULL, safety_server, (void *)(intptr_t)port) == 0);
    int64_t waiting = send_command(port, 'b');
    assert(keel_str_eq(keel_net_read(waiting, 1), KEEL_STR("r")));
    for (const char *cmd = "tasmnd/%xx"; *cmd; ++cmd) {
        int64_t fd = send_command(port, *cmd);
        assert(keel_net_read(fd, 1).len == 0);
        keel_net_close(fd);
        fd = send_command(port, 'p');
        assert(keel_str_eq(keel_net_read(fd, 1), KEEL_STR("p")));
        keel_net_close(fd);
    }
    assert(keel_net_write(waiting, KEEL_STR("z")) == 1);
    assert(keel_str_eq(keel_net_read(waiting, 1), KEEL_STR("z")));
    keel_net_close(waiting);
    keel_net_stop_all();
    assert(pthread_join(thread, NULL) == 0);
}

static void test_fatal_signal(int sig) {
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        raise(sig);
        _exit(1);
    }
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFSIGNALED(status) && WTERMSIG(status) == sig);
}

static void retain_list_elem(void *p) { keel_list_clone_shallow(*(KeelList *)p); }
static void release_list_elem(void *p) { keel_list_release(*(KeelList *)p); }

int main(int argc, char **argv) {
    keel_rt_init(argc, argv);
    test_fatal_signal(SIGSEGV);
    test_fatal_signal(SIGBUS);
    test_arithmetic();
    test_shared();
    test_owned_elements();
    test_reentrant_clear();
    test_bytesbuf();
    test_cleanup();
    test_fiber_safety();

    /* 1. CoW List (inlined unique-owner fast path + keel_list_filled) + Map */
    KeelList initialized = {0};
    struct { int64_t first, second; } pair = {4, 5};
    keel_list_push_sized(&initialized, &pair, sizeof(pair));
    int64_t *stored = keel_list_get_ptr(initialized, 0);
    assert(stored[0] == 4 && stored[1] == 5);
    keel_list_release(initialized);
    KeelList l1 = keel_list_new(sizeof(int64_t), 4);
    int64_t v1 = 42, v2 = 99, v3 = 123;
    keel_list_push(&l1, &v1);
    keel_list_set(&l1, 0, &v3);
    assert(*(int64_t *)keel_list_get_ptr(l1, 0) == 123);
    KeelList l2 = keel_list_clone_shallow(l1);
    keel_list_push(&l2, &v2);
    assert(keel_list_len(l1) == 1);
    assert(keel_list_len(l2) == 2);
    assert(*(int64_t *)keel_list_get_ptr(l2, 1) == 99);
    KeelList l3 = keel_list_clone_shallow(l2);
    assert(l3.hdr == l2.hdr);
    keel_list_make_unique(&l3);
    keel_list_set(&l3, 0, &v2);
    assert(l3.hdr != l2.hdr && *(int64_t *)keel_list_get_ptr(l2, 0) == 123);
    keel_list_release(l3);
    KeelList l4 = keel_list_clone_shallow(l2);
    keel_list_release(l4);
    KeelListHdr *unique = l2.hdr;
    keel_list_pop(&l2, NULL);
    assert(l2.hdr == unique);

    KeelList parent = keel_list_track_elements(keel_list_filled(sizeof(KeelList), 2, &l2),
                                               retain_list_elem, release_list_elem);
    KeelList child = keel_list_clone_shallow(parent);
    KeelList *nested = keel_list_get_mut_ptr_slow(&child, 0);
    keel_list_set(nested, 0, &v1);
    assert(*(int64_t *)keel_list_get_ptr(*nested, 0) == 42);
    assert(*(int64_t *)keel_list_get_ptr(*(KeelList *)keel_list_get_ptr(parent, 0), 0) == 123);
    assert(*(int64_t *)keel_list_get_ptr(*(KeelList *)keel_list_get_ptr(child, 1), 0) == 123);
    keel_list_release(parent);
    keel_list_release(child);
    assert(l2.hdr->rc == 1);

    int64_t zero = 0;
    KeelList hist = keel_list_filled(sizeof(int64_t), 2048, &zero);
    assert(keel_list_len(hist) == 2048);
    assert(*(int64_t *)keel_list_get_ptr(hist, 0) == 0);
    assert(*(int64_t *)keel_list_get_ptr(hist, 2047) == 0);
    int64_t seven = 7;
    keel_list_set_sized(&hist, 1000, &seven, sizeof(int64_t));
    assert(*(int64_t *)keel_list_get_ptr_sized(hist, 1000, sizeof(int64_t)) == 7);

    KeelMap m = keel_map_new(8);
    keel_map_set(&m, KEEL_STR("hello"), 1234);
    int64_t out = 0;
    assert(keel_map_get(m, KEEL_STR("hello"), &out) && out == 1234);
    KeelMap m2 = keel_map_clone_shallow(m);
    assert(m.hdr == m2.hdr && !keel_map_remove(&m2, KEEL_STR("missing")) && m.hdr == m2.hdr);
    assert(keel_map_remove(&m2, KEEL_STR("hello")));
    assert(keel_map_has(m, KEEL_STR("hello")) && !keel_map_has(m2, KEEL_STR("hello")));
    keel_map_set(&m2, KEEL_STR("hello"), 9);
    assert(keel_map_get(m, KEEL_STR("hello"), &out) && out == 1234);
    for (int64_t i = 0; i < 100; i++) {
        KeelStr key = keel_str_from_int(i);
        keel_map_set(&m2, key, i);
        assert(keel_map_remove(&m2, key));
    }
    assert(keel_map_len(m2) == 1);

    KeelIntMap im = keel_intmap_new(0);
    keel_intmap_set(&im, 0, 3);
    keel_intmap_set(&im, 1, 4);
    KeelIntMap im2 = keel_intmap_clone_shallow(im);
    keel_intmap_set(&im2, 0, 5);
    assert(keel_intmap_get(im, 0, &out) && out == 3);
    KeelIntMap im3 = keel_intmap_clone_shallow(im2);
    assert(keel_intmap_remove(&im3, 1) && keel_intmap_has(im2, 1));
    assert(!keel_intmap_has(im3, 1));
    keel_intmap_release(im3);
    im3 = keel_intmap_clone_shallow(im2);
    keel_intmap_release(im3);
    KeelIntMapHdr *unique_im = im2.hdr;
    keel_intmap_set(&im2, 1, 0);
    assert(im2.hdr == unique_im);

    KeelIntMap boxed = keel_intmap_own_values(keel_intmap_new(0));
    KeelList *boxed_value = keel_map_value_alloc(sizeof(*boxed_value), release_list_elem);
    *boxed_value = keel_list_clone_shallow(l2);
    keel_intmap_set(&boxed, 1, (int64_t)(intptr_t)boxed_value);
    KeelIntMap boxed_copy = keel_intmap_clone_shallow(boxed);
    assert(keel_intmap_remove(&boxed_copy, 1));
    assert(l2.hdr->rc == 2 && keel_intmap_has(boxed, 1));
    keel_intmap_release(boxed_copy);
    keel_intmap_release(boxed);
    assert(l2.hdr->rc == 1);

    /* 3. Zero-copy StrVec get vs arena-copied get_copy */
    int64_t sv = keel_strvec_new();
    keel_strvec_push(sv, KEEL_STR("alpha"));
    keel_strvec_push(sv, KEEL_STR("beta"));
    size_t heap_before = keel_task_heap_used();
    KeelStr borrowed = keel_strvec_get(sv, 0);
    size_t heap_after = keel_task_heap_used();
    assert(keel_str_eq(borrowed, KEEL_STR("alpha")));
    assert(heap_after == heap_before); /* zero arena bytes allocated! */
    KeelStr owned_copy = keel_strvec_get_copy(sv, 1);
    keel_strvec_free(sv);
    assert(keel_str_eq(owned_copy, KEEL_STR("beta"))); /* survives free */

    int64_t ivf = keel_intvec_filled(1024, 0);
    assert(keel_intvec_len(ivf) == 1024);
    assert(keel_intvec_get(ivf, 512) == 0);
    keel_intvec_set(ivf, 512, 42);
    assert(keel_intvec_get(ivf, 512) == 42);
    keel_intvec_push(ivf, 99);
    assert(keel_intvec_len(ivf) == 1025 && keel_intvec_get(ivf, 1024) == 99);
    keel_intvec_free(ivf);

    int64_t svf = keel_strvec_filled(4, KEEL_STR("x"));
    assert(keel_strvec_len(svf) == 4);
    assert(keel_str_eq(keel_strvec_get(svf, 3), KEEL_STR("x")));
    keel_strvec_free(svf);

    KeelBuf *eb = keel_buf_new(32);
    keel_buf_put_u16_be(eb, 0x1234);
    keel_buf_put_u32_be(eb, 0x01020304);
    keel_buf_put_u64_be(eb, 0x0102030405060708LL);
    keel_buf_put_u16_le(eb, 0x5678);
    keel_buf_put_u32_le(eb, 0x0a0b0c0d);
    keel_buf_put_u64_le(eb, 0x1122334455667788LL);
    KeelStr es = keel_buf_finish(eb);
    assert(es.len == 28);
    assert(keel_bytes_u16_be(es, 0) == 0x1234);
    assert(keel_bytes_u32_be(es, 2) == 0x01020304);
    assert(keel_bytes_u64_be(es, 6) == 0x0102030405060708LL);
    assert(keel_bytes_u16_le(es, 14) == 0x5678);
    assert(keel_bytes_u32_le(es, 16) == 0x0a0b0c0d);
    assert(keel_bytes_u64_le(es, 20) == 0x1122334455667788LL);

    /* 4. SQLite3 + cached prepared statement */
    int64_t db = keel_sql_open(KEEL_STR(":memory:"));
    assert(db != 0);
    assert(keel_sql_exec(db, KEEL_STR("CREATE TABLE t(id INT, name TEXT)")) == 0);
    int64_t st = keel_sql_prepare_cached(db, KEEL_STR("INSERT INTO t VALUES (?, ?)"));
    keel_sql_bind_int(st, 1, 7);
    keel_sql_bind_text(st, 2, KEEL_STR("keel"));
    assert(keel_sql_step(st) == 0);
    keel_sql_reset(st);
    keel_sql_close(db);

    /* 5. ARM64 Fiber + kqueue SO_REUSEPORT Server */
    int port = 19876;
    pthread_t th;
    pthread_create(&th, NULL, server_thread, (void *)(intptr_t)port);
    keel_sleep_ms(80);
    for (int i = 0; i < 16; i++) {
        int64_t fd = keel_net_connect(KEEL_STR("127.0.0.1"), port);
        assert(fd >= 0);
        keel_net_write(fd, KEEL_STR("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n"));
        KeelStr resp = keel_net_read(fd, 1024);
        assert(keel_str_starts_with(resp, KEEL_STR("HTTP/1.1 200 OK")));
        keel_net_close(fd);
    }
    keel_net_stop_all();
    pthread_join(th, NULL);

    printf("ALL KEEL RUNTIME TESTS PASSED! RSS = %.2f MB\n",
           (double)keel_rss_bytes() / (1024.0 * 1024.0));
    return 0;
}
