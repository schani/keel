#include "keel_rt.h"
#include <assert.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>

static int g_defer_ran = 0;

static void mark_defer(void *ctx) {
    int *p = (int *)ctx;
    *p += 1;
}

static int64_t panicking_task(void *arg) {
    (void)arg;
    KeelDeferNode dn;
    keel_defer_push(&dn, mark_defer, &g_defer_ran);
    keel_trap("boom from isolated task");
    return 0;
}

static int64_t oom_task(void *arg) {
    (void)arg;
    /* Exceed 64KB per-task memory budget */
    for (int i = 0; i < 100; i++) {
        keel_alloc(4096);
    }
    return 0;
}

static int64_t add_task(void *arg) {
    int64_t x = (int64_t)(intptr_t)arg;
    keel_sleep_ms(5);
    return x * 10 + keel_cap_get(1);
}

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

int main(int argc, char **argv) {
    keel_rt_init(argc, argv);

    /* 1. Fault isolation + shielded defer */
    g_defer_ran = 0;
    KeelTaskOutcome o1 = keel_task_protect(panicking_task, NULL, 1024 * 1024);
    assert(!o1.ok);
    assert(keel_str_eq(o1.error, KEEL_STR("boom from isolated task")));
    assert(g_defer_ran == 1);

    /* 2. Per-task OOM isolation */
    KeelTaskOutcome o2 = keel_task_protect(oom_task, NULL, 64 * 1024);
    assert(!o2.ok);
    assert(keel_str_eq(o2.error, KEEL_STR("task memory budget exceeded")));

    /* 3. Structured concurrency + capability inheritance */
    int64_t prev = keel_cap_swap(1, 7);
    KeelScope *sc = keel_scope_begin();
    KeelJoinHandle *h1 = keel_scope_spawn(sc, add_task, (void *)3);
    KeelJoinHandle *h2 = keel_scope_spawn(sc, add_task, (void *)5);
    KeelTaskOutcome r1 = keel_scope_await(h1);
    KeelTaskOutcome r2 = keel_scope_await(h2);
    keel_scope_end(sc);
    keel_cap_swap(1, prev);
    assert(r1.ok && r1.value == 37);
    assert(r2.ok && r2.value == 57);

    /* 4. CoW List + Map */
    KeelList l1 = keel_list_new(sizeof(int64_t), 4);
    int64_t v1 = 42, v2 = 99;
    keel_list_push(&l1, &v1);
    KeelList l2 = keel_list_clone_shallow(l1);
    keel_list_push(&l2, &v2);
    assert(keel_list_len(l1) == 1);
    assert(keel_list_len(l2) == 2);
    assert(*(int64_t *)keel_list_get_ptr(l2, 1) == 99);

    KeelMap m = keel_map_new(8);
    keel_map_set(&m, KEEL_STR("hello"), 1234);
    int64_t out = 0;
    assert(keel_map_get(m, KEEL_STR("hello"), &out) && out == 1234);

    /* 5. SQLite3 */
    int64_t db = keel_sql_open(KEEL_STR(":memory:"));
    assert(db != 0);
    assert(keel_sql_exec(db, KEEL_STR("CREATE TABLE t(id INT, name TEXT)")) == 0);
    int64_t st = keel_sql_prepare(db, KEEL_STR("INSERT INTO t VALUES (?, ?)"));
    keel_sql_bind_int(st, 1, 7);
    keel_sql_bind_text(st, 2, KEEL_STR("keel"));
    assert(keel_sql_step(st) == 0);
    keel_sql_finalize(st);
    keel_sql_close(db);

    /* 6. ARM64 Fiber + kqueue SO_REUSEPORT Server */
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
