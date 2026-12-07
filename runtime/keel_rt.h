#ifndef KEEL_RT_H
#define KEEL_RT_H

#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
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
    int64_t key;
    int64_t val;
    uint8_t state; /* 0 = empty, 1 = occupied, 2 = tombstone */
} KeelIntMapEntry;

typedef struct {
    KeelIntMapEntry *entries;
    int64_t len;
    int64_t used;
    int64_t cap;
} KeelIntMapHdr;

typedef struct {
    KeelIntMapHdr *hdr;
} KeelIntMap;

/* =========================================================================
 * Per-Task Bump-Pointer Arena & Allocation
 * ========================================================================= */

typedef struct KeelSlab KeelSlab;
typedef struct {
    KeelSlab *slab;
    size_t used;
    size_t total_allocated;
} KeelArenaMark;

#define KEEL_ARENA_MAX_MARKS 32

typedef struct KeelArena {
    KeelSlab *head;
    KeelSlab *cur;
    size_t total_allocated;
    size_t max_bytes; /* 0 = unlimited */
    KeelArenaMark marks[KEEL_ARENA_MAX_MARKS];
    int mark_depth;
} KeelArena;

void *keel_alloc(size_t size);
void *keel_alloc_zero(size_t size);
void *keel_alloc_global(size_t size);
void  keel_arena_init(KeelArena *a, size_t max_bytes);
void  keel_arena_reset(KeelArena *a);
void  keel_arena_destroy(KeelArena *a);
size_t keel_task_heap_used(void);

/* =========================================================================
 * Traps & Deadlines
 * ========================================================================= */

typedef struct KeelTask KeelTask;

_Noreturn void keel_trap(const char *msg);
_Noreturn void keel_trap_str(KeelStr msg);
_Noreturn void keel_bounds_trap(void);

static inline void keel_bounds_check(int64_t idx, int64_t len) {
    if (__builtin_expect((uint64_t)idx >= (uint64_t)len, 0)) {
        keel_bounds_trap();
    }
}

int64_t keel_div_i64(int64_t a, int64_t b);
int64_t keel_mod_i64(int64_t a, int64_t b);

/* Deadlines & Cancellation */
int64_t keel_deadline_get(void);
int64_t keel_deadline_swap(int64_t new_deadline_ns);
bool    keel_is_cancelled(void);
void    keel_check_cancelled(void);

/* =========================================================================
 * Strings, Lists & Maps (CoW Value Semantics)
 * ========================================================================= */

KeelStr keel_str_from_cstr(const char *s);
KeelStr keel_str_copy(KeelStr s);
KeelStr keel_str_persist(KeelStr s);
void    keel_str_free_persist(KeelStr s);
void    keel_str_replace_persist(KeelStr *dst, KeelStr src);
KeelStr keel_str_concat(KeelStr a, KeelStr b);

static inline KeelStr keel_str_slice(KeelStr s, int64_t start, int64_t end) {
    if (start < 0) start = 0;
    if (end > s.len) end = s.len;
    if (start >= end) return (KeelStr){ .ptr = "", .len = 0 };
    return (KeelStr){ .ptr = s.ptr + start, .len = end - start };
}

static inline bool keel_str_eq(KeelStr a, KeelStr b) {
    if (a.len != b.len) return false;
    if (a.len == 0) return true;
    return memcmp(a.ptr, b.ptr, (size_t)a.len) == 0;
}

int64_t keel_str_cmp(KeelStr a, KeelStr b);

static inline int64_t keel_str_index_of(KeelStr haystack, KeelStr needle, int64_t from) {
    if (from < 0) from = 0;
    if (needle.len == 0) return from <= haystack.len ? from : -1;
    if (needle.len > haystack.len - from) return -1;
    const char *base = haystack.ptr + from;
    size_t rem = (size_t)(haystack.len - from - needle.len + 1);
    unsigned char first = (unsigned char)needle.ptr[0];
    while (rem > 0) {
        const char *hit = (const char *)memchr(base, first, rem);
        if (!hit) return -1;
        if (needle.len == 1 || memcmp(hit, needle.ptr, (size_t)needle.len) == 0) {
            return (int64_t)(hit - haystack.ptr);
        }
        size_t adv = (size_t)(hit - base) + 1;
        base += adv;
        rem -= adv;
    }
    return -1;
}

static inline bool keel_str_starts_with(KeelStr s, KeelStr prefix) {
    if (prefix.len > s.len) return false;
    return prefix.len == 0 || memcmp(s.ptr, prefix.ptr, (size_t)prefix.len) == 0;
}

static inline bool keel_str_ends_with(KeelStr s, KeelStr suffix) {
    if (suffix.len > s.len) return false;
    return suffix.len == 0 ||
           memcmp(s.ptr + (s.len - suffix.len), suffix.ptr, (size_t)suffix.len) == 0;
}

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

static inline uint8_t keel_str_byte_at(KeelStr s, int64_t idx) {
    keel_bounds_check(idx, s.len);
    return (uint8_t)s.ptr[idx];
}

static inline int64_t keel_bytes_u16_be(KeelStr s, int64_t off) {
    if (__builtin_expect(off < 0 || off + 2 > s.len, 0)) keel_bounds_trap();
    const uint8_t *p = (const uint8_t *)s.ptr + off;
    return ((int64_t)p[0] << 8) | (int64_t)p[1];
}

static inline int64_t keel_bytes_u32_be(KeelStr s, int64_t off) {
    if (__builtin_expect(off < 0 || off + 4 > s.len, 0)) keel_bounds_trap();
    const uint8_t *p = (const uint8_t *)s.ptr + off;
    return ((int64_t)p[0] << 24) | ((int64_t)p[1] << 16) | ((int64_t)p[2] << 8) | (int64_t)p[3];
}

static inline int64_t keel_bytes_u64_be(KeelStr s, int64_t off) {
    if (__builtin_expect(off < 0 || off + 8 > s.len, 0)) keel_bounds_trap();
    const uint8_t *p = (const uint8_t *)s.ptr + off;
    uint64_t v = ((uint64_t)p[0] << 56) | ((uint64_t)p[1] << 48) | ((uint64_t)p[2] << 40) |
                 ((uint64_t)p[3] << 32) | ((uint64_t)p[4] << 24) | ((uint64_t)p[5] << 16) |
                 ((uint64_t)p[6] << 8) | (uint64_t)p[7];
    return (int64_t)v;
}

static inline int64_t keel_bytes_u16_le(KeelStr s, int64_t off) {
    if (__builtin_expect(off < 0 || off + 2 > s.len, 0)) keel_bounds_trap();
    const uint8_t *p = (const uint8_t *)s.ptr + off;
    return (int64_t)p[0] | ((int64_t)p[1] << 8);
}

static inline int64_t keel_bytes_u32_le(KeelStr s, int64_t off) {
    if (__builtin_expect(off < 0 || off + 4 > s.len, 0)) keel_bounds_trap();
    const uint8_t *p = (const uint8_t *)s.ptr + off;
    return (int64_t)p[0] | ((int64_t)p[1] << 8) | ((int64_t)p[2] << 16) | ((int64_t)p[3] << 24);
}

static inline int64_t keel_bytes_u64_le(KeelStr s, int64_t off) {
    if (__builtin_expect(off < 0 || off + 8 > s.len, 0)) keel_bounds_trap();
    const uint8_t *p = (const uint8_t *)s.ptr + off;
    uint64_t v = (uint64_t)p[0] | ((uint64_t)p[1] << 8) | ((uint64_t)p[2] << 16) |
                 ((uint64_t)p[3] << 24) | ((uint64_t)p[4] << 32) | ((uint64_t)p[5] << 40) |
                 ((uint64_t)p[6] << 48) | ((uint64_t)p[7] << 56);
    return (int64_t)v;
}

static inline int64_t keel_popcount64(int64_t x) {
    return (int64_t)__builtin_popcountll((uint64_t)x);
}

static inline int64_t keel_ctz64(int64_t x) {
    return x == 0 ? 64 : (int64_t)__builtin_ctzll((uint64_t)x);
}

static inline int64_t keel_clz64(int64_t x) {
    return x == 0 ? 64 : (int64_t)__builtin_clzll((uint64_t)x);
}

static inline int64_t keel_ushr64(int64_t x, int64_t n) {
    return (int64_t)((uint64_t)x >> ((uint64_t)n & 63ULL));
}

const char *keel_str_to_cstr(KeelStr s);

/* StringBuilder (fast arena-backed string buffer) */
typedef struct {
    char *buf;
    int64_t len;
    int64_t cap;
} KeelBuf;

KeelBuf *keel_buf_new(int64_t initial_cap);
void     keel_buf_grow(KeelBuf *b, int64_t need);

static inline void keel_buf_push_str(KeelBuf *b, KeelStr s) {
    if (s.len <= 0) return;
    if (__builtin_expect(b->len + s.len + 1 > b->cap, 0)) {
        keel_buf_grow(b, s.len);
    }
    memcpy(b->buf + b->len, s.ptr, (size_t)s.len);
    b->len += s.len;
}

static inline void keel_buf_push_byte(KeelBuf *b, uint8_t c) {
    if (__builtin_expect(b->len + 2 > b->cap, 0)) {
        keel_buf_grow(b, 1);
    }
    b->buf[b->len++] = (char)c;
}

static inline void keel_buf_put_u16_be(KeelBuf *b, int64_t v) {
    if (__builtin_expect(b->len + 3 > b->cap, 0)) keel_buf_grow(b, 2);
    uint8_t *p = (uint8_t *)b->buf + b->len;
    p[0] = (uint8_t)((v >> 8) & 255);
    p[1] = (uint8_t)(v & 255);
    b->len += 2;
}

static inline void keel_buf_put_u32_be(KeelBuf *b, int64_t v) {
    if (__builtin_expect(b->len + 5 > b->cap, 0)) keel_buf_grow(b, 4);
    uint8_t *p = (uint8_t *)b->buf + b->len;
    p[0] = (uint8_t)((v >> 24) & 255);
    p[1] = (uint8_t)((v >> 16) & 255);
    p[2] = (uint8_t)((v >> 8) & 255);
    p[3] = (uint8_t)(v & 255);
    b->len += 4;
}

static inline void keel_buf_put_u64_be(KeelBuf *b, int64_t v) {
    if (__builtin_expect(b->len + 9 > b->cap, 0)) keel_buf_grow(b, 8);
    uint64_t u = (uint64_t)v;
    uint8_t *p = (uint8_t *)b->buf + b->len;
    p[0] = (uint8_t)((u >> 56) & 255);
    p[1] = (uint8_t)((u >> 48) & 255);
    p[2] = (uint8_t)((u >> 40) & 255);
    p[3] = (uint8_t)((u >> 32) & 255);
    p[4] = (uint8_t)((u >> 24) & 255);
    p[5] = (uint8_t)((u >> 16) & 255);
    p[6] = (uint8_t)((u >> 8) & 255);
    p[7] = (uint8_t)(u & 255);
    b->len += 8;
}

static inline void keel_buf_put_u16_le(KeelBuf *b, int64_t v) {
    if (__builtin_expect(b->len + 3 > b->cap, 0)) keel_buf_grow(b, 2);
    uint8_t *p = (uint8_t *)b->buf + b->len;
    p[0] = (uint8_t)(v & 255);
    p[1] = (uint8_t)((v >> 8) & 255);
    b->len += 2;
}

static inline void keel_buf_put_u32_le(KeelBuf *b, int64_t v) {
    if (__builtin_expect(b->len + 5 > b->cap, 0)) keel_buf_grow(b, 4);
    uint8_t *p = (uint8_t *)b->buf + b->len;
    p[0] = (uint8_t)(v & 255);
    p[1] = (uint8_t)((v >> 8) & 255);
    p[2] = (uint8_t)((v >> 16) & 255);
    p[3] = (uint8_t)((v >> 24) & 255);
    b->len += 4;
}

static inline void keel_buf_put_u64_le(KeelBuf *b, int64_t v) {
    if (__builtin_expect(b->len + 9 > b->cap, 0)) keel_buf_grow(b, 8);
    uint64_t u = (uint64_t)v;
    uint8_t *p = (uint8_t *)b->buf + b->len;
    p[0] = (uint8_t)(u & 255);
    p[1] = (uint8_t)((u >> 8) & 255);
    p[2] = (uint8_t)((u >> 16) & 255);
    p[3] = (uint8_t)((u >> 24) & 255);
    p[4] = (uint8_t)((u >> 32) & 255);
    p[5] = (uint8_t)((u >> 40) & 255);
    p[6] = (uint8_t)((u >> 48) & 255);
    p[7] = (uint8_t)((u >> 56) & 255);
    b->len += 8;
}

static inline void keel_buf_push_int(KeelBuf *b, int64_t v) {
    char tmp[24];
    char *p = tmp + sizeof(tmp);
    uint64_t uv = v < 0 ? (uint64_t)(-(v + 1)) + 1ULL : (uint64_t)v;
    do {
        *--p = (char)('0' + (uv % 10ULL));
        uv /= 10ULL;
    } while (uv != 0ULL);
    if (v < 0) *--p = '-';
    int64_t n = (int64_t)((tmp + sizeof(tmp)) - p);
    if (__builtin_expect(b->len + n + 1 > b->cap, 0)) {
        keel_buf_grow(b, n);
    }
    memcpy(b->buf + b->len, p, (size_t)n);
    b->len += n;
}

static inline KeelStr keel_buf_finish(KeelBuf *b) {
    if (__builtin_expect(b->len + 1 > b->cap, 0)) {
        keel_buf_grow(b, 1);
    }
    b->buf[b->len] = '\0';
    return (KeelStr){ .ptr = b->buf, .len = b->len };
}

/* CoW Lists (inlined unique-owner fast path, out-of-line CoW clone / grow) */
KeelList keel_list_new(int32_t elem_size, int64_t initial_cap);
KeelList keel_list_filled(int32_t elem_size, int64_t count, const void *elem);
KeelList keel_list_clone_shallow(KeelList l);
void     keel_list_push_slow(KeelList *l, const void *elem);
void     keel_list_set_slow(KeelList *l, int64_t idx, const void *elem);
void     keel_list_pop_slow(KeelList *l, void *out_elem);

static inline int64_t keel_list_len(KeelList l) {
    return l.hdr ? l.hdr->len : 0;
}

static inline void *keel_list_get_ptr(KeelList l, int64_t idx) {
    int64_t len = l.hdr ? l.hdr->len : 0;
    keel_bounds_check(idx, len);
    return l.hdr->data + (size_t)idx * (size_t)l.hdr->elem_size;
}

static inline void *keel_list_get_ptr_sized(KeelList l, int64_t idx, int32_t esz) {
    int64_t len = l.hdr ? l.hdr->len : 0;
    keel_bounds_check(idx, len);
    return l.hdr->data + (size_t)idx * (size_t)esz;
}

void *keel_list_get_mut_ptr_slow(KeelList *l, int64_t idx);
static inline void *keel_list_get_mut_ptr_sized(KeelList *l, int64_t idx, int32_t esz) {
    KeelListHdr *h = l->hdr;
    if (__builtin_expect(h && h->rc == 1, 1)) {
        keel_bounds_check(idx, h->len);
        return h->data + (size_t)idx * (size_t)esz;
    }
    return keel_list_get_mut_ptr_slow(l, idx);
}

static inline void keel_list_push_sized(KeelList *l, const void *elem, int32_t esz) {
    KeelListHdr *h = l->hdr;
    if (__builtin_expect(h && h->rc == 1 && h->len < h->cap, 1)) {
        memcpy(h->data + (size_t)h->len * (size_t)esz, elem, (size_t)esz);
        h->len++;
        return;
    }
    keel_list_push_slow(l, elem);
}

static inline void keel_list_push(KeelList *l, const void *elem) {
    KeelListHdr *h = l->hdr;
    if (__builtin_expect(h && h->rc == 1 && h->len < h->cap, 1)) {
        memcpy(h->data + (size_t)h->len * (size_t)h->elem_size, elem, (size_t)h->elem_size);
        h->len++;
        return;
    }
    keel_list_push_slow(l, elem);
}

static inline void keel_list_set_sized(KeelList *l, int64_t idx, const void *elem, int32_t esz) {
    KeelListHdr *h = l->hdr;
    if (__builtin_expect(h && h->rc == 1, 1)) {
        keel_bounds_check(idx, h->len);
        memcpy(h->data + (size_t)idx * (size_t)esz, elem, (size_t)esz);
        return;
    }
    keel_list_set_slow(l, idx, elem);
}

static inline void keel_list_set(KeelList *l, int64_t idx, const void *elem) {
    KeelListHdr *h = l->hdr;
    if (__builtin_expect(h && h->rc == 1, 1)) {
        keel_bounds_check(idx, h->len);
        memcpy(h->data + (size_t)idx * (size_t)h->elem_size, elem, (size_t)h->elem_size);
        return;
    }
    keel_list_set_slow(l, idx, elem);
}

static inline void keel_list_pop(KeelList *l, void *out_elem) {
    KeelListHdr *h = l->hdr;
    if (__builtin_expect(h && h->rc == 1 && h->len > 0, 1)) {
        h->len--;
        if (out_elem) {
            memcpy(out_elem, h->data + (size_t)h->len * (size_t)h->elem_size, (size_t)h->elem_size);
        }
        return;
    }
    keel_list_pop_slow(l, out_elem);
}

/* CoW Maps (KeelStr -> int64_t / boxed pointer) */
KeelMap  keel_map_new(int64_t initial_cap);
int64_t  keel_map_len(KeelMap m);
void     keel_map_set(KeelMap *m, KeelStr key, int64_t val);
bool     keel_map_get(KeelMap m, KeelStr key, int64_t *out_val);
bool     keel_map_has(KeelMap m, KeelStr key);
bool     keel_map_remove(KeelMap *m, KeelStr key);
KeelList keel_map_keys(KeelMap m);

/* Arena Int Maps (int64_t -> int64_t / boxed pointer) */
KeelIntMap keel_intmap_new(int64_t initial_cap);
int64_t    keel_intmap_len(KeelIntMap m);
void       keel_intmap_set(KeelIntMap *m, int64_t key, int64_t val);
bool       keel_intmap_get(KeelIntMap m, int64_t key, int64_t *out_val);
bool       keel_intmap_has(KeelIntMap m, int64_t key);
bool       keel_intmap_remove(KeelIntMap *m, int64_t key);
KeelList   keel_intmap_keys(KeelIntMap m);

/* =========================================================================
 * Non-Blocking Fiber-Aware Networking (kqueue + SO_REUSEPORT)
 * ========================================================================= */

typedef void (*KeelConnHandler)(int fd, void *user_ctx);

/* Start multi-worker fiber HTTP/TCP server on host:port. Blocks until stopped. */
int64_t keel_net_serve(KeelStr host, int64_t port, int64_t workers,
                       KeelConnHandler handler, void *user_ctx);
void    keel_net_stop_all(void);

typedef struct {
    void *fn;
    void *env;
} KeelClosure;

typedef int64_t (*KeelNetConnFn)(void *env, int64_t fd);

int64_t keel_net_serve_fn(KeelStr host, int64_t port, int64_t workers, KeelClosure handler);

int64_t keel_net_connect(KeelStr host, int64_t port);
KeelStr keel_net_read(int64_t fd, int64_t max_bytes);
int64_t keel_net_write(int64_t fd, KeelStr data);
void    keel_net_close(int64_t fd);

/* =========================================================================
 * SQLite3 Native Substrate (used by std/sql.keel)
 * ========================================================================= */

int64_t keel_sql_open(KeelStr path);
int64_t keel_sql_open_worker(KeelStr path);
int64_t keel_sql_thread_db(KeelStr path);
void    keel_sql_close(int64_t db);
KeelStr keel_sql_last_error(int64_t db);
int64_t keel_sql_exec(int64_t db, KeelStr sql);
int64_t keel_sql_prepare(int64_t db, KeelStr sql);
int64_t keel_sql_prepare_cached(int64_t db, KeelStr sql);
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
bool    keel_fs_write_sync(KeelStr path, KeelStr content);
int64_t keel_fs_open_ro(KeelStr path);
int64_t keel_fs_open_wo(KeelStr path);
KeelStr keel_fs_read_fd(int64_t fd, int64_t max_bytes);
bool    keel_fs_write_fd(int64_t fd, KeelStr data);
void    keel_fs_close_fd(int64_t fd);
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
KeelStr keel_time_iso8601_now(void);
KeelStr keel_rand_hex(int64_t num_bytes);
uint64_t keel_rand_u64(void);
int64_t keel_fast_rand_range(int64_t lo, int64_t hi);
int64_t keel_cpu_count(void);
int64_t keel_worker_id(void);
int64_t keel_rss_bytes(void);
void    keel_arena_reset_current(void);
void    keel_arena_set_limit(int64_t max_bytes);
void    keel_arena_save(void);
void    keel_arena_restore(void);
int64_t keel_arena_used(void);
bool    keel_fs_append(KeelStr path, KeelStr data);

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

static inline int64_t keel_atomic_load(int64_t h) {
    if (!h) return 0;
    return __atomic_load_n((int64_t *)(uintptr_t)h, __ATOMIC_ACQUIRE);
}

static inline int64_t keel_atomic_load_relaxed(int64_t h) {
    if (!h) return 0;
    return __atomic_load_n((int64_t *)(uintptr_t)h, __ATOMIC_RELAXED);
}

static inline void keel_atomic_store(int64_t h, int64_t val) {
    if (h) __atomic_store_n((int64_t *)(uintptr_t)h, val, __ATOMIC_RELEASE);
}

static inline int64_t keel_atomic_add(int64_t h, int64_t delta) {
    if (!h) return 0;
    return __atomic_add_fetch((int64_t *)(uintptr_t)h, delta, __ATOMIC_ACQ_REL);
}

static inline int64_t keel_atomic_add_relaxed(int64_t h, int64_t delta) {
    if (!h) return 0;
    return __atomic_add_fetch((int64_t *)(uintptr_t)h, delta, __ATOMIC_RELAXED);
}

static inline void keel_atomic_free(int64_t h) {
    if (h) free((void *)(uintptr_t)h);
}

typedef struct {
    int64_t *data;
    int64_t len;
    int64_t cap;
} KeelIntVec;

int64_t keel_intvec_new(void);
int64_t keel_intvec_new_cap(int64_t cap);
int64_t keel_intvec_filled(int64_t count, int64_t val);
void    keel_intvec_push_slow(KeelIntVec *v, int64_t val);

static inline void keel_intvec_push(int64_t h, int64_t val) {
    if (!h) return;
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    if (__builtin_expect(v->len < v->cap, 1)) {
        v->data[v->len++] = val;
    } else {
        keel_intvec_push_slow(v, val);
    }
}

static inline int64_t keel_intvec_get(int64_t h, int64_t idx) {
    if (!h) return 0;
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    keel_bounds_check(idx, v->len);
    return v->data[idx];
}

static inline void keel_intvec_set(int64_t h, int64_t idx, int64_t val) {
    if (!h) return;
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    keel_bounds_check(idx, v->len);
    v->data[idx] = val;
}

static inline int64_t *keel_intvec_get_ptr_mut(int64_t h, int64_t idx) {
    if (!h) keel_trap("index on null Vec");
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    keel_bounds_check(idx, v->len);
    return &v->data[idx];
}

static inline int64_t keel_intvec_len(int64_t h) {
    if (!h) return 0;
    return ((KeelIntVec *)(uintptr_t)h)->len;
}

static inline void *keel_shared_alloc(size_t sz) {
    char *raw = (char *)calloc(1, sz + 16);
    if (!raw) abort();
    __atomic_store_n((int64_t *)raw, 1, __ATOMIC_RELAXED);
    return (void *)(raw + 16);
}

static inline void keel_shared_retain(void *p) {
    if (!p) return;
    __atomic_add_fetch((int64_t *)((char *)p - 16), 1, __ATOMIC_RELAXED);
}

static inline bool keel_shared_dec(void *p) {
    if (!p) return false;
    return __atomic_sub_fetch((int64_t *)((char *)p - 16), 1, __ATOMIC_ACQ_REL) == 0;
}

static inline void keel_shared_free_raw(void *p) {
    if (!p) return;
    free((char *)p - 16);
}

static inline bool keel_intvec_remove_val(int64_t h, int64_t val) {
    if (!h) return false;
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    for (int64_t i = 0; i < v->len; i++) {
        if (v->data[i] == val) {
            v->len--;
            if (i < v->len) v->data[i] = v->data[v->len];
            return true;
        }
    }
    return false;
}

void    keel_intvec_remove_swap(int64_t h, int64_t idx);
void    keel_intvec_clear(int64_t h);
void    keel_intvec_free(int64_t h);

typedef struct {
    char *ptr;
    int64_t len;
} KeelOwnedStr;

typedef struct {
    KeelOwnedStr *data;
    int64_t len;
    int64_t cap;
} KeelStrVec;

int64_t keel_strvec_new(void);
int64_t keel_strvec_new_cap(int64_t cap);
int64_t keel_strvec_filled(int64_t count, KeelStr val);
void    keel_strvec_push(int64_t h, KeelStr val);

static inline KeelStr keel_strvec_get(int64_t h, int64_t idx) {
    if (!h) return (KeelStr){ .ptr = "", .len = 0 };
    KeelStrVec *v = (KeelStrVec *)(uintptr_t)h;
    keel_bounds_check(idx, v->len);
    KeelOwnedStr s = v->data[idx];
    return (KeelStr){ .ptr = s.ptr ? s.ptr : "", .len = s.len };
}

KeelStr keel_strvec_get_copy(int64_t h, int64_t idx);
void    keel_strvec_set(int64_t h, int64_t idx, KeelStr val);

static inline int64_t keel_strvec_len(int64_t h) {
    if (!h) return 0;
    return ((KeelStrVec *)(uintptr_t)h)->len;
}

void    keel_strvec_remove_swap(int64_t h, int64_t idx);
void    keel_strvec_clear(int64_t h);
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

int64_t keel_hintmap_new(void);
void    keel_hintmap_set(int64_t h, int64_t key, int64_t val);
int64_t keel_hintmap_get(int64_t h, int64_t key, int64_t fallback);
bool    keel_hintmap_has(int64_t h, int64_t key);
bool    keel_hintmap_del(int64_t h, int64_t key);
int64_t keel_hintmap_len(int64_t h);
KeelList keel_hintmap_keys(int64_t h);
void    keel_hintmap_clear(int64_t h);
void    keel_hintmap_free(int64_t h);

/* Thread-safe coalescing async-drain socket writer (std.net.OutBuf) & trap hooks */
void    keel_task_set_trap_cleanup(KeelClosure cleanup, int64_t arg);
void    keel_task_clear_trap_cleanup(void);
KeelStr keel_net_read_append(int64_t fd, KeelStr prefix, int64_t max_bytes);
KeelStr keel_net_read_timed(int64_t fd, int64_t max_bytes, int64_t timeout_ms);
bool    keel_net_last_timed_out(void);
int64_t keel_net_read_into_buf(int64_t fd, KeelBuf *b, int64_t max_bytes, int64_t timeout_ms);
int64_t keel_net_outbuf_new(int64_t fd, int64_t max_pending);
bool    keel_net_outbuf_append(int64_t h, KeelStr data);
bool    keel_net_outbuf_append2(int64_t h, KeelStr a, KeelStr b);
bool    keel_net_outbuf_append3(int64_t h, KeelStr a, KeelStr b, KeelStr c);
bool    keel_net_outbuf_write_now(int64_t h, KeelStr data);
bool    keel_net_outbuf_flush(int64_t h);
int64_t keel_net_outbuf_pending(int64_t h);
bool    keel_net_outbuf_is_closed(int64_t h);
void    keel_net_outbuf_close(int64_t h);
void    keel_net_shutdown_read(int64_t fd);

/* General IEEE-754 bitcast, clock_unix_ns, recursive rm */
int64_t keel_float_to_bits(double v);
double  keel_bits_to_float(int64_t bits);
int64_t keel_clock_unix_ns(void);
bool    keel_fs_remove_all(KeelStr path);

/* General-purpose LMDB 0.9.x bindings (std.lmdb) */
int64_t keel_lmdb_env_open(KeelStr path, int64_t max_dbs, int64_t map_size);
void    keel_lmdb_env_close(int64_t env);
int64_t keel_lmdb_env_set_mapsize(int64_t env, int64_t map_size);
int64_t keel_lmdb_txn_begin(int64_t env, bool readonly);
int64_t keel_lmdb_txn_commit(int64_t txn);
void    keel_lmdb_txn_abort(int64_t txn);
int64_t keel_lmdb_dbi_open(int64_t txn, KeelStr name, bool create);
KeelStr keel_lmdb_get(int64_t txn, int64_t dbi, KeelStr key);
int64_t keel_lmdb_put(int64_t txn, int64_t dbi, KeelStr key, KeelStr val, bool append);
int64_t keel_lmdb_del(int64_t txn, int64_t dbi, KeelStr key);
int64_t keel_lmdb_drop(int64_t txn, int64_t dbi, bool delete_db);
int64_t keel_lmdb_stat_entries(int64_t txn, int64_t dbi);
int64_t keel_lmdb_stat_bytes(int64_t txn, int64_t dbi);
int64_t keel_lmdb_cursor_open(int64_t txn, int64_t dbi);
void    keel_lmdb_cursor_close(int64_t cur);
bool    keel_lmdb_cursor_op(int64_t cur, int64_t op, KeelStr key);
KeelStr keel_lmdb_cursor_key(int64_t cur);
KeelStr keel_lmdb_cursor_val(int64_t cur);

#ifdef __cplusplus
}
#endif

#endif /* KEEL_RT_H */
