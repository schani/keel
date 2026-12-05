#ifndef KEEL_RT_H
#define KEEL_RT_H

#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <setjmp.h>

#ifdef __cplusplus
extern "C" {
#endif

/* =========================================================================
 * Core Value Types
 * ========================================================================= */

typedef struct {
    const char *ptr;
    int64_t len;
} KeelStr;

#define KEEL_STR(lit) ((KeelStr){ .ptr = (lit), .len = (int64_t)(sizeof(lit) - 1) })

typedef struct {
    uint8_t *data;
    int64_t len;
    int64_t cap;
    int32_t rc;
    int32_t elem_size;
} KeelListHdr;

typedef struct {
    KeelListHdr *hdr;
} KeelList;

typedef struct {
    KeelStr key;
    int64_t val;
    uint64_t hash;
    uint8_t state; /* 0 = empty, 1 = occupied, 2 = tombstone */
} KeelMapEntry;

typedef struct {
    KeelMapEntry *entries;
    int64_t len;
    int64_t cap;
    int32_t rc;
} KeelMapHdr;

typedef struct {
    KeelMapHdr *hdr;
} KeelMap;

typedef struct {
    int64_t hi; /* high bits or integer part; Decimal uses 1e6 fixed scale in int64_t */
    int64_t scaled; /* value * 1,000,000 (6 decimal places, exact up to ~9.2 trillion) */
} KeelDecimal;

/* =========================================================================
 * Per-Task Bump-Pointer Arena & Allocation
 * ========================================================================= */

typedef struct KeelSlab KeelSlab;
typedef struct KeelArena {
    KeelSlab *head;
    KeelSlab *cur;
    size_t total_allocated;
    size_t max_bytes; /* 0 = unlimited */
} KeelArena;

void *keel_alloc(size_t size);
void *keel_alloc_zero(size_t size);
void *keel_alloc_global(size_t size);
void  keel_arena_init(KeelArena *a, size_t max_bytes);
void  keel_arena_reset(KeelArena *a);
void  keel_arena_destroy(KeelArena *a);
size_t keel_task_heap_used(void);

/* =========================================================================
 * Task Fault Isolation, Defers & Lexical Capabilities
 * ========================================================================= */

typedef void (*KeelDeferFn)(void *ctx);

typedef struct KeelDeferNode {
    KeelDeferFn fn;
    void *ctx;
    struct KeelDeferNode *next;
} KeelDeferNode;

typedef struct {
    int32_t id;
    int64_t value;
} KeelCapSlot;

#define KEEL_MAX_CAPS 16

typedef struct KeelTask KeelTask;

void keel_defer_push(KeelDeferNode *node, KeelDeferFn fn, void *ctx);
void keel_defer_run_until(KeelDeferNode *mark);
KeelDeferNode *keel_defer_mark(void);

_Noreturn void keel_trap(const char *msg);
_Noreturn void keel_trap_str(KeelStr msg);
void keel_bounds_check(int64_t idx, int64_t len);
int64_t keel_div_i64(int64_t a, int64_t b);
int64_t keel_mod_i64(int64_t a, int64_t b);

typedef struct {
    bool ok;
    int64_t value;
    KeelStr error;
} KeelTaskOutcome;

typedef int64_t (*KeelTaskFn)(void *arg);

/* Run fn(arg) in a fresh isolated arena + trap boundary (O(1) teardown). */
KeelTaskOutcome keel_task_protect(KeelTaskFn fn, void *arg, size_t max_heap_bytes);

/* Lexical capabilities (uses / with) */
int64_t keel_cap_get(int32_t cap_id);
int64_t keel_cap_swap(int32_t cap_id, int64_t new_val);
bool    keel_cap_has(int32_t cap_id);

/* Deadlines & Cancellation */
int64_t keel_deadline_get(void);
int64_t keel_deadline_swap(int64_t new_deadline_ns);
bool    keel_is_cancelled(void);
void    keel_check_cancelled(void);

/* =========================================================================
 * Colorless Concurrency: Structured Scopes & Fiber Scheduler
 * ========================================================================= */

typedef struct KeelScope KeelScope;
typedef struct KeelJoinHandle KeelJoinHandle;

KeelScope      *keel_scope_begin(void);
KeelJoinHandle *keel_scope_spawn(KeelScope *scope, KeelTaskFn fn, void *arg);
KeelTaskOutcome keel_scope_await(KeelJoinHandle *handle);
void            keel_scope_end(KeelScope *scope);

/* =========================================================================
 * Strings, Lists & Maps (CoW Value Semantics)
 * ========================================================================= */

KeelStr keel_str_from_cstr(const char *s);
KeelStr keel_str_copy(KeelStr s);
KeelStr keel_str_concat(KeelStr a, KeelStr b);
KeelStr keel_str_slice(KeelStr s, int64_t start, int64_t end);
bool    keel_str_eq(KeelStr a, KeelStr b);
int64_t keel_str_cmp(KeelStr a, KeelStr b);
int64_t keel_str_index_of(KeelStr haystack, KeelStr needle, int64_t from);
bool    keel_str_starts_with(KeelStr s, KeelStr prefix);
bool    keel_str_ends_with(KeelStr s, KeelStr suffix);
KeelStr keel_str_trim(KeelStr s);
KeelStr keel_str_to_lower(KeelStr s);
KeelStr keel_str_to_upper(KeelStr s);
KeelStr keel_str_replace(KeelStr s, KeelStr old_s, KeelStr new_s);
KeelStr keel_str_from_int(int64_t v);
KeelStr keel_str_from_float(double v);
KeelStr keel_str_from_bool(bool v);
KeelStr keel_str_from_byte(uint8_t b);
int64_t keel_str_to_int(KeelStr s, bool *ok);
double  keel_str_to_float(KeelStr s, bool *ok);
uint8_t keel_str_byte_at(KeelStr s, int64_t idx);
const char *keel_str_to_cstr(KeelStr s);

/* StringBuilder (fast arena-backed string buffer) */
typedef struct {
    char *buf;
    int64_t len;
    int64_t cap;
} KeelBuf;

KeelBuf *keel_buf_new(int64_t initial_cap);
void     keel_buf_push_str(KeelBuf *b, KeelStr s);
void     keel_buf_push_byte(KeelBuf *b, uint8_t c);
void     keel_buf_push_int(KeelBuf *b, int64_t v);
KeelStr  keel_buf_finish(KeelBuf *b);

/* CoW Lists */
KeelList keel_list_new(int32_t elem_size, int64_t initial_cap);
KeelList keel_list_clone_shallow(KeelList l);
int64_t  keel_list_len(KeelList l);
void     keel_list_push(KeelList *l, const void *elem);
void    *keel_list_get_ptr(KeelList l, int64_t idx);
void     keel_list_set(KeelList *l, int64_t idx, const void *elem);
void     keel_list_pop(KeelList *l, void *out_elem);

/* CoW Maps (KeelStr -> int64_t / boxed pointer) */
KeelMap  keel_map_new(int64_t initial_cap);
int64_t  keel_map_len(KeelMap m);
void     keel_map_set(KeelMap *m, KeelStr key, int64_t val);
bool     keel_map_get(KeelMap m, KeelStr key, int64_t *out_val);
bool     keel_map_has(KeelMap m, KeelStr key);
bool     keel_map_remove(KeelMap *m, KeelStr key);
KeelList keel_map_keys(KeelMap m);

/* =========================================================================
 * Non-Blocking Fiber-Aware Networking (kqueue + SO_REUSEPORT)
 * ========================================================================= */

typedef void (*KeelConnHandler)(int fd, void *user_ctx);

/* Start multi-worker fiber HTTP/TCP server on host:port. Blocks until stopped. */
int64_t keel_net_serve(KeelStr host, int64_t port, int64_t workers,
                       KeelConnHandler handler, void *user_ctx);
void    keel_net_stop_all(void);

typedef int64_t (*KeelNetConnFn)(int64_t fd);

int64_t keel_net_serve_fn(KeelStr host, int64_t port, int64_t workers, KeelNetConnFn handler);

int64_t keel_net_connect(KeelStr host, int64_t port);
KeelStr keel_net_read(int64_t fd, int64_t max_bytes);
int64_t keel_net_write(int64_t fd, KeelStr data);
void    keel_net_close(int64_t fd);

/* =========================================================================
 * SQLite3 Native Substrate (used by std/sql.keel)
 * ========================================================================= */

typedef struct {
    int32_t tag; /* 0 = int, 1 = float, 2 = text, 3 = null */
    int64_t i_val;
    double  f_val;
    KeelStr s_val;
} KeelSqlParam;

typedef struct {
    KeelStr sql;
    KeelList params; /* List of KeelSqlParam */
} KeelSqlQuery;

int64_t keel_sql_open(KeelStr path);
int64_t keel_sql_open_worker(KeelStr path);
int64_t keel_sql_thread_db(KeelStr path);
void    keel_sql_close(int64_t db);
KeelStr keel_sql_last_error(int64_t db);
int64_t keel_sql_exec(int64_t db, KeelStr sql);
int64_t keel_sql_prepare(int64_t db, KeelStr sql);
int64_t keel_sql_prepare_query(int64_t db, KeelSqlQuery q);
int64_t keel_sql_prepare_query_cached(int64_t db, KeelSqlQuery q);
void    keel_sql_reset(int64_t stmt);
int64_t keel_sql_tx_begin(int64_t db);
int64_t keel_sql_tx_commit(int64_t db);
void    keel_sql_tx_rollback(int64_t db);
KeelStr keel_sql_col_text_fast(int64_t stmt, int64_t idx);
void    keel_sql_bind_int(int64_t stmt, int64_t idx, int64_t val);
void    keel_sql_bind_float(int64_t stmt, int64_t idx, double val);
void    keel_sql_bind_text(int64_t stmt, int64_t idx, KeelStr val);
void    keel_sql_bind_null(int64_t stmt, int64_t idx);
int64_t keel_sql_step(int64_t stmt); /* 1 = row, 0 = done, -1 = error */
int64_t keel_sql_col_count(int64_t stmt);
KeelStr keel_sql_col_name(int64_t stmt, int64_t idx);
int64_t keel_sql_col_int(int64_t stmt, int64_t idx);
double  keel_sql_col_float(int64_t stmt, int64_t idx);
KeelStr keel_sql_col_text(int64_t stmt, int64_t idx);
bool    keel_sql_col_is_null(int64_t stmt, int64_t idx);
void    keel_sql_finalize(int64_t stmt);
int64_t keel_sql_changes(int64_t db);

/* =========================================================================
 * OS, Filesystem, Process, Clock, Random & IO Primitives
 * ========================================================================= */

void    keel_rt_init(int argc, char **argv);
int64_t keel_argc(void);
KeelStr keel_argv(int64_t idx);
KeelStr keel_env_get(KeelStr name, bool *found);
KeelStr keel_env_get_or(KeelStr name, KeelStr fallback);
void    keel_print(KeelStr s);
void    keel_println(KeelStr s);
void    keel_eprintln(KeelStr s);
void    keel_exit(int64_t code);

KeelStr keel_fs_read(KeelStr path, bool *ok);
KeelStr keel_fs_read_or_empty(KeelStr path);
bool    keel_fs_write(KeelStr path, KeelStr content);
bool    keel_fs_exists(KeelStr path);
bool    keel_fs_is_dir(KeelStr path);
int64_t keel_fs_size(KeelStr path);
bool    keel_fs_mkdir_all(KeelStr path);
KeelList keel_fs_list_dir(KeelStr path, bool *ok);
KeelList keel_fs_list_dir_simple(KeelStr path);
bool    keel_fs_remove(KeelStr path);

typedef struct {
    int64_t exit_code;
    KeelStr stdout_str;
    KeelStr stderr_str;
} KeelProcResult;

KeelProcResult keel_proc_run(KeelStr cmd);
int64_t keel_proc_exec(KeelStr cmd);
int64_t keel_proc_passthrough(KeelStr cmd);
KeelStr keel_proc_capture(KeelStr cmd);
KeelStr keel_proc_last_stderr(void);

int64_t keel_clock_wall_ms(void);
int64_t keel_clock_mono_ns(void);
void    keel_sleep_ms(int64_t ms);
KeelStr keel_http_date(void);
KeelStr keel_rand_hex(int64_t num_bytes);
uint64_t keel_rand_u64(void);
int64_t keel_fast_rand_range(int64_t lo, int64_t hi);
int64_t keel_cpu_count(void);
int64_t keel_worker_id(void);
int64_t keel_rss_bytes(void);
void    keel_arena_reset_current(void);

/* Thread-safe synchronization & persistent shared collections (std.sync) */
int64_t keel_mutex_new(void);
void    keel_mutex_lock(int64_t h);
void    keel_mutex_unlock(int64_t h);

int64_t keel_rwlock_new(void);
void    keel_rwlock_rlock(int64_t h);
void    keel_rwlock_runlock(int64_t h);
void    keel_rwlock_wlock(int64_t h);
void    keel_rwlock_wunlock(int64_t h);

int64_t keel_atomic_new(int64_t init);
int64_t keel_atomic_load(int64_t h);
int64_t keel_atomic_load_relaxed(int64_t h);
void    keel_atomic_store(int64_t h, int64_t val);
int64_t keel_atomic_add(int64_t h, int64_t delta);
int64_t keel_atomic_add_relaxed(int64_t h, int64_t delta);

int64_t keel_intvec_new(void);
void    keel_intvec_push(int64_t h, int64_t val);
int64_t keel_intvec_get(int64_t h, int64_t idx);
void    keel_intvec_set(int64_t h, int64_t idx, int64_t val);
int64_t keel_intvec_len(int64_t h);
void    keel_intvec_remove_swap(int64_t h, int64_t idx);
void    keel_intvec_clear(int64_t h);
void    keel_intvec_free(int64_t h);

int64_t keel_strvec_new(void);
void    keel_strvec_push(int64_t h, KeelStr val);
KeelStr keel_strvec_get(int64_t h, int64_t idx);
void    keel_strvec_set(int64_t h, int64_t idx, KeelStr val);
int64_t keel_strvec_len(int64_t h);
void    keel_strvec_remove_swap(int64_t h, int64_t idx);
void    keel_strvec_free(int64_t h);

int64_t keel_strmap_new(void);
void    keel_strmap_set(int64_t h, KeelStr key, int64_t val);
int64_t keel_strmap_get(int64_t h, KeelStr key, int64_t fallback);
bool    keel_strmap_has(int64_t h, KeelStr key);
bool    keel_strmap_del(int64_t h, KeelStr key);
int64_t keel_strmap_len(int64_t h);
KeelList keel_strmap_keys(int64_t h);
void    keel_strmap_clear(int64_t h);
void    keel_strmap_free(int64_t h);

/* Thread-safe coalescing async-drain socket writer (std.net.OutBuf) */
KeelStr keel_net_read_append(int64_t fd, KeelStr prefix, int64_t max_bytes);
int64_t keel_net_outbuf_new(int64_t fd, int64_t max_pending);
bool    keel_net_outbuf_append(int64_t h, KeelStr data);
bool    keel_net_outbuf_append2(int64_t h, KeelStr a, KeelStr b);
bool    keel_net_outbuf_append3(int64_t h, KeelStr a, KeelStr b, KeelStr c);
bool    keel_net_outbuf_flush(int64_t h);
int64_t keel_net_outbuf_pending(int64_t h);
bool    keel_net_outbuf_is_closed(int64_t h);
void    keel_net_outbuf_close(int64_t h);
void    keel_net_shutdown_read(int64_t fd);

#ifdef __cplusplus
}
#endif

#endif /* KEEL_RT_H */
