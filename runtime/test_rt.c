#include "keel_rt.h"
#include <assert.h>
#include <pthread.h>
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

int main(int argc, char **argv) {
    keel_rt_init(argc, argv);

    /* 1. Lexical capability swap & clean restore */
    assert(!keel_cap_has(1));
    bool had1 = keel_cap_has(1);
    int64_t prev1 = keel_cap_swap(1, 77);
    assert(keel_cap_has(1));
    assert(keel_cap_get_checked(1, "TestCap") == 77);
    bool had2 = keel_cap_has(1);
    int64_t prev2 = keel_cap_swap(1, 99);
    assert(keel_cap_get_checked(1, "TestCap") == 99);
    keel_cap_restore(1, had2, prev2);
    assert(keel_cap_has(1) && keel_cap_get_checked(1, "TestCap") == 77);
    keel_cap_restore(1, had1, prev1);
    assert(!keel_cap_has(1));

    /* 2. CoW List (inlined unique-owner fast path + keel_list_filled) + Map */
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
