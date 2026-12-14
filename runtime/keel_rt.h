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

typedef void (*KeelListElemFn)(void *elem);

typedef struct {
    uint8_t *data;
    int64_t len;
    int64_t cap;
    uint32_t rc;
    int32_t elem_size;
    KeelListElemFn retain_elem;
    KeelListElemFn release_elem;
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
    int64_t used;
    uint32_t rc;
    bool owns_values;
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
    uint32_t rc;
    bool owns_values;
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

static inline int64_t keel_div_i64(int64_t a, int64_t b) {
    if (__builtin_expect(b == 0, 0)) keel_trap("division by zero");
    if (__builtin_expect(a == INT64_MIN && b == -1, 0)) keel_trap("integer overflow");
    return a / b;
}

static inline int64_t keel_mod_i64(int64_t a, int64_t b) {
    if (__builtin_expect(b == 0, 0)) keel_trap("modulo by zero");
    if (__builtin_expect(a == INT64_MIN && b == -1, 0)) return 0;
    return a % b;
}

static inline uint64_t keel_div_u64(uint64_t a, uint64_t b) {
    if (__builtin_expect(b == 0, 0)) keel_trap("division by zero");
    return a / b;
}

static inline uint64_t keel_mod_u64(uint64_t a, uint64_t b) {
    if (__builtin_expect(b == 0, 0)) keel_trap("modulo by zero");
    return a % b;
}

static inline int64_t keel_add_i64(int64_t a, int64_t b) {
    int64_t result;
    if (__builtin_expect(__builtin_add_overflow(a, b, &result), 0)) keel_trap("integer overflow");
    return result;
}

static inline int64_t keel_sub_i64(int64_t a, int64_t b) {
    int64_t result;
    if (__builtin_expect(__builtin_sub_overflow(a, b, &result), 0)) keel_trap("integer overflow");
    return result;
}

static inline int64_t keel_mul_i64(int64_t a, int64_t b) {
    int64_t result;
    if (__builtin_expect(__builtin_mul_overflow(a, b, &result), 0)) keel_trap("integer overflow");
    return result;
}

static inline int64_t keel_neg_i64(int64_t a) {
    if (__builtin_expect(a == INT64_MIN, 0)) keel_trap("integer overflow");
    return -a;
}

static inline int64_t keel_wrapping_add_i64(int64_t a, int64_t b) {
    return (int64_t)((uint64_t)a + (uint64_t)b);
}

static inline int64_t keel_wrapping_sub_i64(int64_t a, int64_t b) {
    return (int64_t)((uint64_t)a - (uint64_t)b);
}

static inline int64_t keel_wrapping_mul_i64(int64_t a, int64_t b) {
    return (int64_t)((uint64_t)a * (uint64_t)b);
}

static inline int64_t keel_wrapping_neg_i64(int64_t a) {
    return (int64_t)(-(uint64_t)a);
}

static inline int64_t keel_shl_i64(int64_t a, int64_t n) {
    return (int64_t)((uint64_t)a << ((uint64_t)n & 63ULL));
}

static inline int64_t keel_shr_i64(int64_t a, int64_t n) {
    _Static_assert((-2LL >> 1) == -1, "Keel requires arithmetic signed right shift");
    return a >> ((uint64_t)n & 63ULL);
}

/* Probe one native guard page before acquiring resources. A fault here
   precedes allocator side effects and uses the fiber's guard-page handler. */
static inline void keel_stack_probe(void) {
#if defined(__aarch64__)
    uintptr_t address;
    __asm__ volatile("sub %0, sp, #4, lsl #12\n\tldrb wzr, [%0]"
                     : "=&r"(address) : : "memory");
#endif
}

typedef void (*KeelCleanupFn)(void *arg);
typedef struct {
    KeelCleanupFn fn;
    KeelCleanupFn moved_fn;
    void *arg;
    bool frame, moved, stored, boxed;
    _Alignas(max_align_t) unsigned char value[24];
} KeelCleanupNode;

#define KEEL_INLINE_CLEANUPS 64
typedef struct {
    KeelCleanupNode nodes[KEEL_INLINE_CLEANUPS];
    struct KeelCleanupPage *spill;
    int32_t count, disposing;
    bool failed_drop;
} KeelCleanupStack;

extern _Thread_local KeelCleanupStack *keel_active_cleanups;
KeelCleanupStack *keel_root_cleanups(void);
KeelCleanupNode *keel_cleanup_spill_push(KeelCleanupStack *s);
KeelCleanupNode *keel_cleanup_spill_top(KeelCleanupStack *s);
KeelCleanupNode keel_cleanup_spill_take(KeelCleanupStack *s);

static inline KeelCleanupStack *keel_cleanup_stack(void) {
    return keel_active_cleanups ? keel_active_cleanups : keel_root_cleanups();
}

typedef void (*KeelUserDropFn)(void *, bool);
void keel_user_drop(KeelUserDropFn fn, void *arg, bool persistent);

static inline KeelCleanupStack *keel_dispose_begin(void) {
    KeelCleanupStack *s = keel_cleanup_stack();
    ++s->disposing;
    return s;
}

static inline void keel_dispose_end(KeelCleanupStack *s) {
    if (!--s->disposing && __builtin_expect(s->failed_drop, 0)) {
        s->failed_drop = false;
        keel_trap("trap in destructor");
    }
}

static inline void keel_own_dispose(void *p, KeelCleanupFn drop) {
    if (p) {
        KeelCleanupStack *s = keel_dispose_begin();
        drop(p);
        free(p);
        keel_dispose_end(s);
    }
}

static inline int32_t keel_cleanup_mark(void) { return keel_cleanup_stack()->count; }

static inline KeelCleanupNode *keel_cleanup_register(KeelCleanupFn fn, void *arg, bool frame) {
    KeelCleanupStack *s = keel_cleanup_stack();
    KeelCleanupNode *n = s->count < KEEL_INLINE_CLEANUPS
        ? &s->nodes[s->count++] : keel_cleanup_spill_push(s);
    n->fn = fn;
    n->moved_fn = NULL;
    n->arg = arg;
    n->stored = n->moved = n->boxed = false;
    n->frame = frame;
    return n;
}

static inline void keel_cleanup_push(KeelCleanupFn fn, void *arg) {
    keel_cleanup_register(fn, arg, false);
}

/* Small values have stable task-owned addresses, including across spill growth. */
static inline KeelCleanupNode *keel_cleanup_bind(KeelCleanupFn fn, KeelCleanupFn moved_fn,
                                                 void *value, size_t size) {
    KeelCleanupNode *n = keel_cleanup_register(fn, value, !size || size > sizeof(n->value));
    if (size && size <= sizeof(n->value)) {
        memcpy(n->value, value, size);
        n->stored = true;
        n->arg = n->value;
    }
    if (size > sizeof(n->value)) {
        void *box = malloc(size);
        if (!box) keel_trap("out of memory");
        memcpy(box, value, size);
        n->arg = box;
        n->boxed = true;
        n->frame = false;
    }
    n->moved_fn = moved_fn;
    return n;
}

static inline KeelCleanupNode keel_cleanup_take(void) {
    KeelCleanupStack *s = keel_cleanup_stack();
    if (__builtin_expect(!s->count, 0)) keel_trap("empty cleanup stack");
    return s->count <= KEEL_INLINE_CLEANUPS
        ? s->nodes[--s->count] : keel_cleanup_spill_take(s);
}

static inline void keel_cleanup_cancel(KeelCleanupNode *slot) {
    if (__builtin_expect(slot->boxed, 0)) { free(slot->arg); slot->boxed = false; }
    slot->fn = slot->moved_fn = NULL;
    KeelCleanupStack *s = keel_cleanup_stack();
    while (s->count) {
        KeelCleanupNode *top = s->count <= KEEL_INLINE_CLEANUPS
            ? &s->nodes[s->count - 1] : keel_cleanup_spill_top(s);
        if (top->fn) break;
        (void)keel_cleanup_take();
    }
}

void keel_cleanup_call_boxed(KeelCleanupFn fn, void *arg);
static inline void keel_cleanup_call(KeelCleanupNode *n) {
    KeelCleanupFn fn = n->moved ? n->moved_fn : n->fn;
    if (__builtin_expect(n->boxed, 0)) keel_cleanup_call_boxed(fn, n->arg);
    else if (fn) fn(n->stored ? n->value : n->arg);
}

static inline void keel_cleanup_pop(void) {
    KeelCleanupNode n = keel_cleanup_take();
    if (__builtin_expect(n.boxed, 0)) free(n.arg);
}

/* A return value may still be armed above the scope being left. */
static inline void keel_cleanup_run_slot(KeelCleanupNode *slot) {
    KeelCleanupNode n = *slot;
    slot->boxed = false;
    keel_cleanup_cancel(slot);
    KeelCleanupStack *s = keel_dispose_begin();
    keel_cleanup_call(&n);
    keel_dispose_end(s);
}

void keel_cleanup_unwind_to(int32_t mark);

/* Deadlines & Cancellation */
int64_t keel_deadline_get(void);
int64_t keel_deadline_swap(int64_t new_deadline_ns);
bool    keel_is_cancelled(void);
void    keel_check_cancelled(void);

/* =========================================================================
 * Strings, Lists & Maps (CoW Value Semantics)
 * ========================================================================= */

KeelStr keel_str_from_cstr(const char *s);
static inline int64_t keel_handle_identity(int64_t h) { return h; }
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

/* Copy backing storage; generated callers fix up and dispose of nested values. */
KeelList keel_snapshot_list(KeelList source, bool heap);
KeelMap keel_snapshot_map(KeelMap source, bool heap);
KeelIntMap keel_snapshot_intmap(KeelIntMap source, bool heap);
void *keel_snapshot_alloc(size_t size, bool heap);

/* CoW Lists (inlined unique-owner fast path, out-of-line CoW clone / grow) */
KeelList keel_list_new(int32_t elem_size, int64_t initial_cap);
KeelList keel_list_filled(int32_t elem_size, int64_t count, const void *elem);
static inline KeelList keel_list_clone_shallow(KeelList l) {
    if (l.hdr && l.hdr->rc != UINT32_MAX) l.hdr->rc++;
    return l;
}
void keel_list_release_slow(KeelListHdr *h);
static inline void keel_list_release(KeelList l) {
    KeelListHdr *h = l.hdr;
    if (h && h->rc != UINT32_MAX && --h->rc == 0 && h->release_elem) keel_list_release_slow(h);
}
void     keel_list_make_unique(KeelList *l);
/* Register ownership hooks and retain existing elements in a fresh list. */
KeelList keel_list_track_elements(KeelList l, KeelListElemFn retain_elem, KeelListElemFn release_elem);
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
    if (!h) {
        *l = keel_list_new(esz, 8);
        memcpy(l->hdr->data, elem, (size_t)esz);
        l->hdr->len = 1;
        return;
    }
    keel_list_push_slow(l, elem);
}

static inline void keel_list_push_tracked(KeelList *l, const void *elem, int32_t esz,
                                          KeelListElemFn retain, KeelListElemFn release) {
    if (!l->hdr) *l = keel_list_track_elements(keel_list_new(esz, 8), retain, release);
    keel_list_push_sized(l, elem, esz);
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

void keel_list_replace_tracked(KeelListHdr *h, void *dst, const void *elem);

static inline void keel_list_set_sized(KeelList *l, int64_t idx, const void *elem, int32_t esz) {
    KeelListHdr *h = l->hdr;
    if (__builtin_expect(h && h->rc == 1, 1)) {
        keel_bounds_check(idx, h->len);
        void *dst = h->data + (size_t)idx * (size_t)esz;
        if (h->release_elem) keel_list_replace_tracked(h, dst, elem);
        else memcpy(dst, elem, (size_t)esz);
        return;
    }
    keel_list_set_slow(l, idx, elem);
}

static inline void keel_list_set(KeelList *l, int64_t idx, const void *elem) {
    KeelListHdr *h = l->hdr;
    if (__builtin_expect(h && h->rc == 1, 1)) {
        keel_bounds_check(idx, h->len);
        void *dst = h->data + (size_t)idx * (size_t)h->elem_size;
        if (h->release_elem) keel_list_replace_tracked(h, dst, elem);
        else memcpy(dst, elem, (size_t)h->elem_size);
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
        } else if (h->release_elem) {
            h->release_elem(h->data + (size_t)h->len * (size_t)h->elem_size);
        }
        return;
    }
    keel_list_pop_slow(l, out_elem);
}

/* CoW Maps (KeelStr -> int64_t / boxed pointer) */
KeelMap  keel_map_new(int64_t initial_cap);
static inline KeelMap keel_map_clone_shallow(KeelMap m) {
    if (m.hdr && m.hdr->rc != UINT32_MAX) m.hdr->rc++;
    return m;
}
/* Owned values are payload pointers from keel_map_value_alloc. Setting consumes one reference. */
KeelMap  keel_map_own_values(KeelMap m);
void    *keel_map_value_alloc(size_t size, KeelListElemFn release);
void keel_map_release_slow(KeelMapHdr *h);
static inline void keel_map_release(KeelMap m) {
    KeelMapHdr *h = m.hdr;
    if (h && h->rc != UINT32_MAX && --h->rc == 0 && h->owns_values) keel_map_release_slow(h);
}
int64_t  keel_map_len(KeelMap m);
void     keel_map_set(KeelMap *m, KeelStr key, int64_t val);
static inline void keel_map_set_owned(KeelMap *m, KeelStr key, int64_t val) {
    if (!m->hdr) *m = keel_map_own_values(keel_map_new(8));
    keel_map_set(m, key, val);
}
bool     keel_map_get(KeelMap m, KeelStr key, int64_t *out_val);
bool     keel_map_has(KeelMap m, KeelStr key);
bool     keel_map_remove(KeelMap *m, KeelStr key);
KeelList keel_map_keys(KeelMap m);

/* CoW Int Maps (int64_t -> int64_t / boxed pointer) */
KeelIntMap keel_intmap_new(int64_t initial_cap);
static inline KeelIntMap keel_intmap_clone_shallow(KeelIntMap m) {
    if (m.hdr && m.hdr->rc != UINT32_MAX) m.hdr->rc++;
    return m;
}
KeelIntMap keel_intmap_own_values(KeelIntMap m);
void keel_intmap_release_slow(KeelIntMapHdr *h);
static inline void keel_intmap_release(KeelIntMap m) {
    KeelIntMapHdr *h = m.hdr;
    if (h && h->rc != UINT32_MAX && --h->rc == 0 && h->owns_values) keel_intmap_release_slow(h);
}
int64_t    keel_intmap_len(KeelIntMap m);
void       keel_intmap_set(KeelIntMap *m, int64_t key, int64_t val);
static inline void keel_intmap_set_owned(KeelIntMap *m, int64_t key, int64_t val) {
    if (!m->hdr) *m = keel_intmap_own_values(keel_intmap_new(8));
    keel_intmap_set(m, key, val);
}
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
    bool managed_env;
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
typedef struct KeelProtect KeelProtect;
KeelProtect *keel_protect_new(bool rw, size_t size, void (*drop)(void *));
void *keel_protect_value(KeelProtect *lock);
KeelProtect *keel_protect_lock(KeelProtect *lock, bool write);
void keel_protect_unlock(KeelProtect *lock);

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
    void (*drop_elem)(int64_t);
} KeelIntVec;

int64_t keel_intvec_new(void);
int64_t keel_intvec_track(int64_t h, void (*drop_elem)(int64_t));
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
    if (__builtin_expect((uint64_t)idx >= (uint64_t)v->len, 0)) {
        if (v->drop_elem) v->drop_elem(val);
        keel_bounds_trap();
    }
    int64_t old = v->data[idx];
    v->data[idx] = val;
    if (v->drop_elem) v->drop_elem(old);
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

typedef struct {
    uint32_t strong_rc;
    uint32_t weak_rc; /* Includes one reference until the payload has been dropped. */
    void (*drop_fn)(void *);
} KeelSharedHdr;

_Static_assert(sizeof(KeelSharedHdr) == 16, "Shared payload requires a 16-byte header");

static inline void *keel_shared_alloc_drop(size_t sz, void (*drop_fn)(void *)) {
    if (sz > SIZE_MAX - sizeof(KeelSharedHdr)) abort();
    KeelSharedHdr *hdr = (KeelSharedHdr *)calloc(1, sizeof(*hdr) + sz);
    if (!hdr) abort();
    hdr->strong_rc = hdr->weak_rc = 1;
    hdr->drop_fn = drop_fn;
    return hdr + 1;
}

static inline void *keel_shared_alloc(size_t sz) {
    return keel_shared_alloc_drop(sz, NULL);
}

static inline void keel_shared_retain(void *p) {
    if (!p) return;
    KeelSharedHdr *hdr = (KeelSharedHdr *)p - 1;
    if (__atomic_fetch_add(&hdr->strong_rc, 1, __ATOMIC_RELAXED) >= INT32_MAX) abort();
}

static inline bool keel_shared_dec(void *p) {
    if (!p) return false;
    KeelSharedHdr *hdr = (KeelSharedHdr *)p - 1;
    return __atomic_sub_fetch(&hdr->strong_rc, 1, __ATOMIC_ACQ_REL) == 0;
}

static inline void keel_weak_retain(void *p) {
    if (!p) return;
    KeelSharedHdr *hdr = (KeelSharedHdr *)p - 1;
    if (__atomic_fetch_add(&hdr->weak_rc, 1, __ATOMIC_RELAXED) >= INT32_MAX) abort();
}

static inline void *keel_weak_downgrade(void *p) {
    keel_weak_retain(p);
    return p;
}

static inline void keel_weak_release(void *p) {
    if (!p) return;
    KeelSharedHdr *hdr = (KeelSharedHdr *)p - 1;
    if (__atomic_sub_fetch(&hdr->weak_rc, 1, __ATOMIC_ACQ_REL) == 0) free(hdr);
}

static inline void keel_shared_free_raw(void *p) {
    keel_weak_release(p);
}

static inline void keel_shared_release(void *p) {
    if (keel_shared_dec(p)) {
        KeelSharedHdr *hdr = (KeelSharedHdr *)p - 1;
        if (hdr->drop_fn) {
            KeelCleanupStack *s = keel_dispose_begin();
            hdr->drop_fn(p);
            keel_shared_free_raw(p);
            keel_dispose_end(s);
        } else {
            keel_shared_free_raw(p);
        }
    }
}

static inline void *keel_weak_upgrade(void *p) {
    if (!p) return NULL;
    KeelSharedHdr *hdr = (KeelSharedHdr *)p - 1;
    uint32_t count = __atomic_load_n(&hdr->strong_rc, __ATOMIC_RELAXED);
    while (count != 0) {
        if (count >= INT32_MAX) abort();
        if (__atomic_compare_exchange_n(&hdr->strong_rc, &count, count + 1, true,
                                        __ATOMIC_ACQUIRE, __ATOMIC_RELAXED)) return p;
    }
    return NULL;
}

static inline void keel_closure_retain(KeelClosure closure) {
    if (closure.managed_env) keel_shared_retain(closure.env);
}

static inline void keel_closure_release(KeelClosure closure) {
    if (closure.managed_env) keel_shared_release(closure.env);
}

static inline bool keel_intvec_remove_val(int64_t h, int64_t val) {
    if (!h) return false;
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    for (int64_t i = 0; i < v->len; i++) {
        if (v->data[i] == val) {
            v->len--;
            if (i < v->len) v->data[i] = v->data[v->len];
            if (v->drop_elem) v->drop_elem(val);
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

void keel_strmap_set_str(int64_t h, KeelStr key, KeelStr value);
KeelStr keel_strmap_get_str(int64_t h, KeelStr key, KeelStr fallback);
void keel_strmap_del_str(int64_t h, KeelStr key);
void keel_strmap_clear_str(int64_t h);
void keel_strmap_free_str(int64_t h);
int64_t keel_strmap_new(void);
int64_t keel_strmap_track(int64_t h, void (*drop_elem)(int64_t));
void    keel_strmap_set(int64_t h, KeelStr key, int64_t val);
int64_t keel_strmap_get(int64_t h, KeelStr key, int64_t fallback);
bool    keel_strmap_has(int64_t h, KeelStr key);
bool    keel_strmap_del(int64_t h, KeelStr key);
int64_t keel_strmap_len(int64_t h);
KeelList keel_strmap_keys(int64_t h);
void    keel_strmap_clear(int64_t h);
void    keel_strmap_free(int64_t h);

void keel_hintmap_set_str(int64_t h, int64_t key, KeelStr value);
KeelStr keel_hintmap_get_str(int64_t h, int64_t key, KeelStr fallback);
void keel_hintmap_del_str(int64_t h, int64_t key);
void keel_hintmap_clear_str(int64_t h);
void keel_hintmap_free_str(int64_t h);
int64_t keel_hintmap_new(void);
int64_t keel_hintmap_track(int64_t h, void (*drop_elem)(int64_t));
void    keel_hintmap_set(int64_t h, int64_t key, int64_t val);
int64_t keel_hintmap_get(int64_t h, int64_t key, int64_t fallback);
bool    keel_hintmap_has(int64_t h, int64_t key);
bool    keel_hintmap_del(int64_t h, int64_t key);
int64_t keel_hintmap_len(int64_t h);
KeelList keel_hintmap_keys(int64_t h);
void    keel_hintmap_clear(int64_t h);
void    keel_hintmap_free(int64_t h);

/* Heap-owned carry buffer. Views borrow storage until the next mutation. */
typedef struct KeelBytesBuf KeelBytesBuf;
int64_t keel_bytesbuf_new(int64_t cap);
void    keel_bytesbuf_free(int64_t h);
void    keel_bytesbuf_append(int64_t h, KeelStr data);
/* Return bytes read, 0 on EOF/error, or -2 on timeout. Use nonblocking fds on fibers. */
int64_t keel_bytesbuf_read_fd(int64_t h, int64_t fd, int64_t max_bytes);
int64_t keel_bytesbuf_read_fd_timed(int64_t h, int64_t fd, int64_t max_bytes, int64_t timeout_ms);
KeelStr keel_bytesbuf_view(int64_t h);
void    keel_bytesbuf_consume(int64_t h, int64_t n);
int64_t keel_bytesbuf_len(int64_t h);
void    keel_bytesbuf_clear(int64_t h);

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
int64_t keel_net_outbuf_pending_if_open(int64_t h);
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
bool keel_lmdb_get(int64_t txn, int64_t dbi, KeelStr key, KeelStr *out);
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

/* Hardware-accelerated AEGIS-128L-128 MAC/checksum (zero key, zero nonce) */
int64_t keel_crypto_aegis128l(KeelStr data, int64_t *out_hi);

/* 4 KiB-aligned RAII mutable byte slab (std.bytes.ByteSlab) */
typedef struct {
    uint8_t *ptr;
    int64_t len;
    int64_t cap;
    int64_t refcount;
} KeelByteSlab;

int64_t keel_slab_new(int64_t cap);
void    keel_slab_free(int64_t h);
void    keel_slab_zero(int64_t h, int64_t off, int64_t len);
void    keel_slab_copy_from(int64_t h, int64_t dst_off, KeelStr src);
void    keel_slab_copy_slab(int64_t dst_h, int64_t dst_off, int64_t src_h, int64_t src_off, int64_t len);
bool    keel_slab_pwrite_fd(int64_t h, int64_t fd, int64_t file_off, int64_t off, int64_t len);
bool    keel_slab_pread_fd(int64_t h, int64_t fd, int64_t file_off, int64_t off, int64_t len);

static inline int64_t keel_slab_cap(int64_t h) {
    return h ? ((KeelByteSlab *)(uintptr_t)h)->cap : 0;
}

static inline int64_t keel_slab_len(int64_t h) {
    return h ? ((KeelByteSlab *)(uintptr_t)h)->len : 0;
}

static inline void keel_slab_set_len(int64_t h, int64_t n) {
    if (!h) return;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(n < 0 || n > s->cap, 0)) keel_bounds_trap();
    s->len = n;
}

static inline int64_t keel_slab_get_u8(int64_t h, int64_t off) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect((uint64_t)off >= (uint64_t)s->cap, 0)) keel_bounds_trap();
    return (int64_t)s->ptr[off];
}

static inline void keel_slab_set_u8(int64_t h, int64_t off, int64_t v) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect((uint64_t)off >= (uint64_t)s->cap, 0)) keel_bounds_trap();
    s->ptr[off] = (uint8_t)(v & 0xFF);
}

static inline int64_t keel_slab_get_u16_le(int64_t h, int64_t off) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || off + 2 > s->cap, 0)) keel_bounds_trap();
    uint16_t v;
    memcpy(&v, s->ptr + off, 2);
    return (int64_t)v;
}

static inline void keel_slab_set_u16_le(int64_t h, int64_t off, int64_t v) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || off + 2 > s->cap, 0)) keel_bounds_trap();
    uint16_t u = (uint16_t)v;
    memcpy(s->ptr + off, &u, 2);
}

static inline int64_t keel_slab_get_u32_le(int64_t h, int64_t off) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || off + 4 > s->cap, 0)) keel_bounds_trap();
    uint32_t v;
    memcpy(&v, s->ptr + off, 4);
    return (int64_t)v;
}

static inline void keel_slab_set_u32_le(int64_t h, int64_t off, int64_t v) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || off + 4 > s->cap, 0)) keel_bounds_trap();
    uint32_t u = (uint32_t)v;
    memcpy(s->ptr + off, &u, 4);
}

static inline int64_t keel_slab_get_u64_le(int64_t h, int64_t off) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || off + 8 > s->cap, 0)) keel_bounds_trap();
    uint64_t v;
    memcpy(&v, s->ptr + off, 8);
    return (int64_t)v;
}

static inline void keel_slab_set_u64_le(int64_t h, int64_t off, int64_t v) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || off + 8 > s->cap, 0)) keel_bounds_trap();
    uint64_t u = (uint64_t)v;
    memcpy(s->ptr + off, &u, 8);
}

static inline KeelStr keel_slab_view(int64_t h, int64_t off, int64_t len) {
    if (!h || len <= 0) return (KeelStr){ .ptr = "", .len = 0 };
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || len < 0 || off + len > s->cap, 0)) keel_bounds_trap();
    return (KeelStr){ .ptr = (const char *)(s->ptr + off), .len = len };
}

static inline int64_t keel_slab_aegis128l(int64_t h, int64_t off, int64_t len, int64_t *out_hi) {
    return keel_crypto_aegis128l(keel_slab_view(h, off, len), out_hi);
}

/* Native 128-bit unsigned integer (U128) helpers */
typedef unsigned __int128 KeelU128;

static inline KeelU128 keel_u128_from_parts(int64_t lo, int64_t hi) {
    return (((KeelU128)(uint64_t)hi) << 64) | (KeelU128)(uint64_t)lo;
}

static inline int64_t keel_u128_lo(KeelU128 v) {
    return (int64_t)(uint64_t)v;
}

static inline int64_t keel_u128_hi(KeelU128 v) {
    return (int64_t)(uint64_t)(v >> 64);
}

static inline bool keel_u128_add_overflows(KeelU128 a, KeelU128 b) {
    KeelU128 r;
    return __builtin_add_overflow(a, b, &r);
}

static inline bool keel_u128_sub_underflows(KeelU128 a, KeelU128 b) {
    return a < b;
}

static inline KeelU128 keel_u128_div(KeelU128 a, KeelU128 b) {
    if (__builtin_expect(b == 0, 0)) keel_trap("division by zero");
    return a / b;
}

static inline KeelU128 keel_u128_mod(KeelU128 a, KeelU128 b) {
    if (__builtin_expect(b == 0, 0)) keel_trap("modulo by zero");
    return a % b;
}

static inline uint16_t keel_shl_u16(uint16_t a, uint64_t s) {
    return s >= 16ULL ? (uint16_t)0 : (uint16_t)((uint32_t)a << (unsigned)s);
}

static inline uint16_t keel_shr_u16(uint16_t a, uint64_t s) {
    return s >= 16ULL ? (uint16_t)0 : (uint16_t)((uint32_t)a >> (unsigned)s);
}

static inline uint32_t keel_shl_u32(uint32_t a, uint64_t s) {
    return s >= 32ULL ? (uint32_t)0 : (a << (unsigned)s);
}

static inline uint32_t keel_shr_u32(uint32_t a, uint64_t s) {
    return s >= 32ULL ? (uint32_t)0 : (a >> (unsigned)s);
}

static inline uint64_t keel_shl_u64(uint64_t a, uint64_t s) {
    return s >= 64ULL ? (uint64_t)0 : (a << (unsigned)s);
}

static inline uint64_t keel_shr_u64(uint64_t a, uint64_t s) {
    return s >= 64ULL ? (uint64_t)0 : (a >> (unsigned)s);
}

static inline int keel_cmp_u64_i64(uint64_t a, int64_t b) {
    if (b < 0) return 1;
    uint64_t bu = (uint64_t)b;
    return (a > bu) - (a < bu);
}

static inline int keel_cmp_i64_u64(int64_t a, uint64_t b) {
    return -keel_cmp_u64_i64(b, a);
}

static inline KeelU128 keel_u128_shl(KeelU128 a, int64_t s) {
    if ((uint64_t)s >= 128ULL) return (KeelU128)0;
    return a << (unsigned)s;
}

static inline KeelU128 keel_u128_shr(KeelU128 a, int64_t s) {
    if ((uint64_t)s >= 128ULL) return (KeelU128)0;
    return a >> (unsigned)s;
}

static inline KeelU128 keel_u128_shl_u(KeelU128 a, KeelU128 s) {
    if (s >= (KeelU128)128) return (KeelU128)0;
    return a << (unsigned)s;
}

static inline KeelU128 keel_u128_shr_u(KeelU128 a, KeelU128 s) {
    if (s >= (KeelU128)128) return (KeelU128)0;
    return a >> (unsigned)s;
}

KeelStr keel_str_from_u128(KeelU128 v);

static inline KeelU128 keel_crypto_aegis128l_u128(KeelStr data) {
    int64_t hi = 0;
    int64_t lo = keel_crypto_aegis128l(data, &hi);
    return keel_u128_from_parts(lo, hi);
}

static inline KeelU128 keel_slab_aegis128l_u128(int64_t h, int64_t off, int64_t len) {
    return keel_crypto_aegis128l_u128(keel_slab_view(h, off, len));
}

static inline KeelU128 keel_slab_get_u128_le(int64_t h, int64_t off) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || off + 16 > s->cap, 0)) keel_bounds_trap();
    KeelU128 v;
    memcpy(&v, s->ptr + off, 16);
    return v;
}

static inline void keel_slab_set_u128_le(int64_t h, int64_t off, KeelU128 v) {
    if (!h) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || off + 16 > s->cap, 0)) keel_bounds_trap();
    memcpy(s->ptr + off, &v, 16);
}

static inline uint8_t *keel_slab_ptr_checked(int64_t h, int64_t off, int64_t need) {
    if (__builtin_expect(!h, 0)) keel_bounds_trap();
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__builtin_expect(off < 0 || need < 0 || (uint64_t)off + (uint64_t)need > (uint64_t)s->cap, 0)) {
        keel_bounds_trap();
    }
    return s->ptr + off;
}

static inline const uint8_t *keel_str_ptr_checked(KeelStr s, int64_t off, int64_t need) {
    if (__builtin_expect(off < 0 || need < 0 || (uint64_t)off + (uint64_t)need > (uint64_t)s.len, 0)) {
        keel_bounds_trap();
    }
    return (const uint8_t *)s.ptr + off;
}

/* Direct positioned block file I/O (F_NOCACHE, F_FULLFSYNC, flock, F_PREALLOCATE) */
int64_t keel_fs_direct_open(KeelStr path, bool create, int64_t size_min, bool direct_io);
bool    keel_fs_direct_pwrite_zeros(int64_t fd, int64_t offset, int64_t len);
bool    keel_fs_direct_full_fsync(int64_t fd);
int64_t keel_fs_direct_fsize(int64_t fd);
bool    keel_fs_direct_ftruncate(int64_t fd, int64_t size);
void    keel_fs_direct_close(int64_t fd);
KeelStr keel_fs_direct_pread_str(int64_t fd, int64_t offset, int64_t len);
bool    keel_fs_direct_pwrite_str(int64_t fd, int64_t offset, KeelStr data);

/* Fiber-integrated non-blocking Async Direct I/O and batched concurrent I/O */
bool    keel_slab_pread_async(int64_t h, int64_t fd, int64_t file_off, int64_t off, int64_t len);
bool    keel_slab_pwrite_async(int64_t h, int64_t fd, int64_t file_off, int64_t off, int64_t len);
bool    keel_fs_direct_full_fsync_async(int64_t fd);
int64_t keel_iobatch_new(int64_t cap);
void    keel_iobatch_reset(int64_t bh);
void    keel_iobatch_add_pread(int64_t bh, int64_t slab_h, int64_t fd, int64_t file_off, int64_t off, int64_t len);
void    keel_iobatch_add_pwrite(int64_t bh, int64_t slab_h, int64_t fd, int64_t file_off, int64_t off, int64_t len);
void    keel_iobatch_add_fsync(int64_t bh, int64_t fd);
bool    keel_iobatch_submit_wait(int64_t bh);
bool    keel_iobatch_op_ok(int64_t bh, int64_t idx);
void    keel_iobatch_free(int64_t bh);

/* Bound-port fiber server, timed connect, background OS thread, stdout flush */
int64_t keel_net_serve_bound(KeelStr host, int64_t port, int64_t workers,
                             KeelClosure on_ready, KeelClosure handler, bool watch_stdin);
int64_t keel_net_connect_timeout(KeelStr host, int64_t port, int64_t timeout_ms);
void    keel_net_set_sockbuf(int64_t fd, int64_t bytes);
void    keel_os_spawn_thread(KeelClosure fn, int64_t arg);
void    keel_stdout_flush(void);

#ifdef __cplusplus
}
#endif

#endif /* KEEL_RT_H */
