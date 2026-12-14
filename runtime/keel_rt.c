#define _DARWIN_C_SOURCE
#define _POSIX_C_SOURCE 200809L

#include "keel_rt.h"

#include <arpa/inet.h>
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <mach/mach.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#if __has_feature(address_sanitizer)
#include <sanitizer/common_interface_defs.h>
#endif
#if __has_feature(thread_sanitizer)
#include <sanitizer/tsan_interface.h>
#endif
#include <sqlite3.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/file.h>
#include <sys/mman.h>
#if defined(__aarch64__)
#include <arm_neon.h>
#endif
#include <sys/socket.h>
#include <sys/stat.h>
#ifdef __APPLE__
#include <sys/sysctl.h>
#endif
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* =========================================================================
 * Internal Constants & Thread-Local State
 * ========================================================================= */

#define KEEL_INITIAL_SLAB_SIZE (16 * 1024)
#define KEEL_MAX_SLAB_SIZE     (256 * 1024)
#define KEEL_FIBER_STACK_SIZE  (128 * 1024)
#define KEEL_PAGE_SIZE         16384 /* Apple Silicon 16KB pages */
#define KEEL_MAX_POOLED_SLABS  64
#define KEEL_MAX_POOLED_FIBERS 256

struct KeelSlab {
    struct KeelSlab *next;
    size_t cap;
    size_t used;
    size_t _pad16;
    _Alignas(16) uint8_t data[];
};

typedef struct {
    int64_t handle;
    uint8_t kind; /* 0 = mutex, 1 = rwlock, 2 = protected payload */
} KeelHeldLock;

#define KEEL_MAX_HELD_LOCKS 16


struct KeelTask {
    KeelArena arena;
    sigjmp_buf trap_jmp;
    volatile sig_atomic_t has_trap_handler;
    const char *trap_msg;
    int64_t deadline_ns;
    _Atomic bool cancelled;
    KeelHeldLock held_locks[KEEL_MAX_HELD_LOCKS];
    int32_t held_lock_count;
    KeelCleanupStack cleanups;
    sigjmp_buf *cleanup_recovery;
    int32_t recovery_mark;
    KeelClosure trap_cleanup;
    int64_t trap_cleanup_arg;
    int64_t last_pace_ns;
    bool last_read_timed_out;
};

_Thread_local KeelCleanupStack *keel_active_cleanups;
static _Thread_local KeelTask *tls_task = NULL;
static _Thread_local KeelTask  tls_root_task;
static _Thread_local bool      tls_root_inited = false;
static _Thread_local KeelSlab *tls_slab_pool = NULL;
static _Thread_local int       tls_slab_pool_count = 0;
static _Thread_local KeelSlab *tls_scratch_slab = NULL;

static int    g_argc = 0;
static char **g_argv = NULL;
static _Atomic bool g_server_stop = false;

static KeelTask *cur_task(void) {
    if (!tls_task) {
        if (!tls_root_inited) {
            memset(&tls_root_task, 0, sizeof(tls_root_task));
            keel_arena_init(&tls_root_task.arena, 0);
            tls_root_inited = true;
        }
        tls_task = &tls_root_task;
    }
    return tls_task;
}

/* =========================================================================
 * Per-Task Bump-Pointer Arena Allocator
 * ========================================================================= */

static KeelSlab *slab_acquire(size_t min_cap) {
    if (min_cap > KEEL_INITIAL_SLAB_SIZE && tls_scratch_slab && tls_scratch_slab->cap >= min_cap) {
        KeelSlab *s = tls_scratch_slab;
        tls_scratch_slab = NULL;
        s->next = NULL;
        s->used = 0;
        return s;
    }
    if (min_cap <= KEEL_INITIAL_SLAB_SIZE && tls_slab_pool) {
        KeelSlab *s = tls_slab_pool;
        tls_slab_pool = s->next;
        tls_slab_pool_count--;
        s->next = NULL;
        s->used = 0;
        return s;
    }
    size_t cap = min_cap < KEEL_INITIAL_SLAB_SIZE ? KEEL_INITIAL_SLAB_SIZE : min_cap;
    KeelSlab *s = (KeelSlab *)malloc(sizeof(KeelSlab) + cap);
    if (!s) {
        fprintf(stderr, "keel fatal: host out of memory\n");
        abort();
    }
    s->next = NULL;
    s->cap = cap;
    s->used = 0;
    return s;
}

static void slab_release(KeelSlab *s) {
    if (s->cap == KEEL_INITIAL_SLAB_SIZE && tls_slab_pool_count < KEEL_MAX_POOLED_SLABS) {
        s->next = tls_slab_pool;
        tls_slab_pool = s;
        tls_slab_pool_count++;
    } else {
        free(s);
    }
}

void keel_arena_init(KeelArena *a, size_t max_bytes) {
    a->head = NULL;
    a->cur = NULL;
    a->total_allocated = 0;
    a->max_bytes = max_bytes;
    a->mark_depth = 0;
}

void keel_arena_reset(KeelArena *a) {
    a->mark_depth = 0;
    if (!a->head) {
        a->total_allocated = 0;
        return;
    }
    KeelSlab *s = a->head->next;
    while (s) {
        KeelSlab *next = s->next;
        slab_release(s);
        s = next;
    }
    a->head->next = NULL;
    a->head->used = 0;
    a->cur = a->head;
    a->total_allocated = 0;
}

void keel_arena_destroy(KeelArena *a) {
    a->mark_depth = 0;
    KeelSlab *s = a->head;
    while (s) {
        KeelSlab *next = s->next;
        slab_release(s);
        s = next;
    }
    a->head = NULL;
    a->cur = NULL;
    a->total_allocated = 0;
}

static void *arena_alloc(KeelArena *a, size_t size) {
    size_t aligned = (size + 15u) & ~(size_t)15u;
    if (aligned == 0) aligned = 16;

    if (a->max_bytes > 0 && a->total_allocated + aligned > a->max_bytes) {
        keel_trap("task memory budget exceeded");
    }

    if (!a->cur || a->cur->used + aligned > a->cur->cap) {
        size_t next_cap = a->cur ? a->cur->cap * 2 : KEEL_INITIAL_SLAB_SIZE;
        if (next_cap > KEEL_MAX_SLAB_SIZE) next_cap = KEEL_MAX_SLAB_SIZE;
        if (next_cap < aligned) next_cap = aligned;
        KeelSlab *s = slab_acquire(next_cap);
        if (!a->head) {
            a->head = s;
            a->cur = s;
        } else if (a->mark_depth == 0 && a->head == a->cur && a->head->used == 0 && aligned <= 512 * 1024) {
            /* Promote working slab to head so arena_reset reuses it with zero malloc/page-fault churn */
            slab_release(a->head);
            a->head = s;
            a->cur = s;
        } else {
            a->cur->next = s;
            a->cur = s;
        }
    }

    void *ptr = a->cur->data + a->cur->used;
    a->cur->used += aligned;
    a->total_allocated += aligned;
    return ptr;
}

static void arena_shrink_tail(KeelArena *a, void *ptr, size_t old_size, size_t new_size) {
    size_t old_aligned = (old_size + 15u) & ~(size_t)15u;
    if (old_aligned == 0) old_aligned = 16;
    size_t new_aligned = (new_size + 15u) & ~(size_t)15u;
    if (new_aligned == 0) new_aligned = 16;
    if (new_aligned >= old_aligned || !a->cur) return;
    if ((uint8_t *)ptr + old_aligned == a->cur->data + a->cur->used) {
        size_t diff = old_aligned - new_aligned;
        a->cur->used -= diff;
        if (a->total_allocated >= diff) a->total_allocated -= diff;
    }
}

void *keel_alloc(size_t size) {
    return arena_alloc(&cur_task()->arena, size);
}

void *keel_alloc_zero(size_t size) {
    void *p = keel_alloc(size);
    memset(p, 0, size);
    return p;
}

void *keel_alloc_global(size_t size) {
    void *p = calloc(1, size ? size : 1);
    if (!p) {
        fprintf(stderr, "keel fatal: global out of memory\n");
        abort();
    }
    return p;
}

size_t keel_task_heap_used(void) {
    return cur_task()->arena.total_allocated;
}

/* =========================================================================
 * Traps & Per-Task Fault Isolation
 * ========================================================================= */

/* Finish the enclosing field/container teardown even if user code traps. */
void keel_user_drop(KeelUserDropFn fn, void *arg, bool persistent) {
    KeelTask *t = cur_task();
    if (!t->has_trap_handler || !t->cleanups.disposing) {
        fn(arg, persistent);
        return;
    }
    sigjmp_buf checkpoint;
    sigjmp_buf *outer = t->cleanup_recovery;
    int32_t mark = t->recovery_mark;
    int32_t depth = t->cleanups.disposing;
    t->cleanup_recovery = &checkpoint;
    t->recovery_mark = t->cleanups.count;
    if (!sigsetjmp(checkpoint, 0)) fn(arg, persistent);
    else t->cleanups.failed_drop = true;
    t->cleanups.disposing = depth;
    t->cleanup_recovery = outer;
    t->recovery_mark = mark;
}

void keel_cleanup_call_boxed(KeelCleanupFn fn, void *arg) {
    if (fn) {
        KeelCleanupNode *release = keel_cleanup_register(free, arg, false);
        fn(arg);
        keel_cleanup_cancel(release);
    }
    free(arg);
}

static void unwind_trap(KeelTask *t, bool frames_live, int32_t mark) {
    t->arena.max_bytes = 0;
    while (t->cleanups.count > mark) {
        KeelCleanupNode n = keel_cleanup_take();
        if ((n.fn || n.boxed) && (frames_live || !n.frame)) {
            sigjmp_buf recovery;
            int32_t depth = t->cleanups.disposing++;
            t->recovery_mark = t->cleanups.count;
            t->cleanup_recovery = &recovery;
            if (!sigsetjmp(recovery, 1)) keel_cleanup_call(&n);
            t->cleanups.disposing = depth;
            t->cleanup_recovery = NULL;
        }
    }
}

static _Noreturn void task_trap(KeelTask *t) {
    if (t->cleanup_recovery) {
        /* A nested callback may itself have registered frame-bound cleanups.
           Drain them before discarding its frame. */
        sigjmp_buf *resume = t->cleanup_recovery;
        unwind_trap(t, true, t->recovery_mark);
        siglongjmp(*resume, 1);
    }
    unwind_trap(t, true, 0);
    siglongjmp(t->trap_jmp, 1);
}

_Noreturn void keel_trap(const char *msg) {
    KeelTask *t = cur_task();
    if (t->has_trap_handler) task_trap(t);
    fprintf(stderr, "keel unhandled panic: %s\n", msg ? msg : "runtime trap");
    exit(1);
}

_Noreturn void keel_trap_str(KeelStr msg) {
    KeelTask *t = cur_task();
    if (t->has_trap_handler) task_trap(t);
    fprintf(stderr, "keel unhandled panic: %.*s\n", (int)msg.len, msg.ptr ? msg.ptr : "");
    exit(1);
}

_Noreturn void keel_bounds_trap(void) {
    keel_trap("index out of bounds");
}

typedef struct KeelCleanupPage {
    struct KeelCleanupPage *prev;
    KeelCleanupNode nodes[KEEL_INLINE_CLEANUPS];
} KeelCleanupPage;

KeelCleanupStack *keel_root_cleanups(void) {
    return keel_active_cleanups = &cur_task()->cleanups;
}

KeelCleanupNode *keel_cleanup_spill_push(KeelCleanupStack *s) {
    int32_t index = s->count % KEEL_INLINE_CLEANUPS;
    if (!index) {
        KeelCleanupPage *p = malloc(sizeof(*p));
        if (!p) abort();
        p->prev = s->spill;
        s->spill = p;
    }
    s->count++;
    return &s->spill->nodes[index];
}

KeelCleanupNode *keel_cleanup_spill_top(KeelCleanupStack *s) {
    return &s->spill->nodes[(s->count - 1) % KEEL_INLINE_CLEANUPS];
}

KeelCleanupNode keel_cleanup_spill_take(KeelCleanupStack *s) {
    int32_t index = --s->count % KEEL_INLINE_CLEANUPS;
    KeelCleanupPage *p = s->spill;
    KeelCleanupNode n = p->nodes[index];
    if (!index) {
        s->spill = p->prev;
        free(p);
    }
    return n;
}

void keel_cleanup_unwind_to(int32_t mark) {
    if (mark < 0 || mark > keel_cleanup_mark()) keel_trap("invalid cleanup mark");
    while (keel_cleanup_mark() > mark) {
        KeelCleanupNode n = keel_cleanup_take();
        keel_cleanup_call(&n);
    }
}

/* =========================================================================
 * Deadlines
 * ========================================================================= */

int64_t keel_deadline_get(void) {
    return cur_task()->deadline_ns;
}

int64_t keel_deadline_swap(int64_t new_deadline_ns) {
    KeelTask *t = cur_task();
    int64_t old = t->deadline_ns;
    t->deadline_ns = new_deadline_ns;
    return old;
}

bool keel_is_cancelled(void) {
    KeelTask *t = cur_task();
    if (atomic_load_explicit(&t->cancelled, memory_order_relaxed)) return true;
    if (t->deadline_ns > 0 && keel_clock_mono_ns() >= t->deadline_ns) return true;
    return false;
}

void keel_check_cancelled(void) {
    if (keel_is_cancelled()) {
        keel_trap("task cancelled or deadline exceeded");
    }
}

/* =========================================================================
 * ARM64 Fiber Context Switch + Per-Worker kqueue Scheduler
 * ========================================================================= */

typedef struct __attribute__((aligned(16))) {
    uint64_t regs[22];
#if __has_feature(thread_sanitizer)
    void *tsan_fiber;
#endif
#if __has_feature(address_sanitizer)
    void *fake_stack;
    const void *stack_bottom;
    size_t stack_size;
#endif
} KeelCtx;

extern void keel_ctx_switch(KeelCtx *from, KeelCtx *to);
extern void keel_fiber_trampoline(void);

typedef enum {
    FIBER_READY = 0,
    FIBER_RUNNING,
    FIBER_WAITING_IO,
    FIBER_WAITING_TIMER,
    FIBER_WAITING_IO_TIMER,
    FIBER_WAITING_PACE,
    FIBER_WAITING_ASYNC_IO,
    FIBER_DONE
} FiberState;

typedef struct KeelFiber KeelFiber;
typedef struct KeelSched KeelSched;

struct KeelFiber {
    KeelCtx ctx;
    void *stack_mmap;
    size_t stack_mmap_len;
    KeelTask task;
    KeelTask *active_task;
    FiberState state;
    void (*entry)(void *);
    void *arg;
    int64_t result;
    bool has_trap;
    const char *trap_msg;
    int64_t wake_ns;
    int wait_fd;
    int reg_read_fd;
    int read_drained_fd;
    int consec_reads;
    bool read_eof_seen;
    bool timed_out;
    bool pace_waiting;
    bool pace_claimed_by_timer;
    KeelSched *pace_sched;
    KeelFiber *next_pace;
    KeelFiber *next_ready;
    KeelFiber *next_timer;
    KeelFiber *next_wake;
    KeelFiber *next_free;
    KeelFiber *next_active, **active_link;
    bool reusable;
};

struct KeelSched {
    int kq;
    KeelCtx sched_ctx;
    KeelFiber *current;
    KeelFiber *ready_head;
    KeelFiber *ready_tail;
    KeelFiber *timers_head;
    KeelFiber *free_fibers;
    KeelFiber *active_head;
    bool stopping;
    pthread_mutex_t wake_mu;
    KeelFiber *wake_head;
    KeelFiber *wake_tail;
    _Atomic bool wake_pending;
    _Atomic int32_t aio_pending;
    int free_fiber_count;
    int active_fibers;
    bool running;
};

static _Thread_local KeelSched *tls_sched = NULL;
static void outbuf_detach_sched(KeelSched *s);

static pthread_once_t guard_handler_once = PTHREAD_ONCE_INIT;

static void fiber_fault_handler(int sig, siginfo_t *info, void *context) {
    (void)context;
    KeelFiber *f = tls_sched ? tls_sched->current : NULL;
    if (f && f->stack_mmap && tls_task && tls_task->has_trap_handler) {
        uintptr_t addr = (uintptr_t)info->si_addr;
        uintptr_t guard = (uintptr_t)f->stack_mmap;
        if (addr >= guard && addr < guard + KEEL_PAGE_SIZE) {
            tls_task->trap_msg = "stack overflow";
            siglongjmp(tls_task->trap_jmp, 3);
        }
    }
    struct sigaction fatal = { .sa_handler = SIG_DFL };
    sigemptyset(&fatal.sa_mask);
    sigaction(sig, &fatal, NULL);
    raise(sig);
}

static void install_guard_handler(void) {
    struct sigaction sa = { .sa_sigaction = fiber_fault_handler,
                            .sa_flags = SA_SIGINFO | SA_ONSTACK };
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSEGV, &sa, NULL) || sigaction(SIGBUS, &sa, NULL)) abort();
}

static void sched_push_ready(KeelSched *s, KeelFiber *f) {
    f->state = FIBER_READY;
    f->next_ready = NULL;
    if (!s->ready_tail) {
        s->ready_head = s->ready_tail = f;
    } else {
        s->ready_tail->next_ready = f;
        s->ready_tail = f;
    }
}

static KeelFiber *sched_pop_ready(KeelSched *s) {
    KeelFiber *f = s->ready_head;
    if (!f) return NULL;
    s->ready_head = f->next_ready;
    if (!s->ready_head) s->ready_tail = NULL;
    f->next_ready = NULL;
    return f;
}

static void sched_add_timer(KeelSched *s, KeelFiber *f, int64_t wake_ns) {
    f->state = FIBER_WAITING_TIMER;
    f->wake_ns = wake_ns;
    f->next_timer = NULL;
    if (!s->timers_head || wake_ns < s->timers_head->wake_ns) {
        f->next_timer = s->timers_head;
        s->timers_head = f;
        return;
    }
    KeelFiber *cur = s->timers_head;
    while (cur->next_timer && cur->next_timer->wake_ns <= wake_ns) {
        cur = cur->next_timer;
    }
    f->next_timer = cur->next_timer;
    cur->next_timer = f;
}

static void sched_remove_timer(KeelSched *s, KeelFiber *f) {
    KeelFiber **pp = &s->timers_head;
    while (*pp) {
        if (*pp == f) {
            *pp = f->next_timer;
            f->next_timer = NULL;
            return;
        }
        pp = &(*pp)->next_timer;
    }
}

static KeelFiber *fiber_acquire(KeelSched *s) {
    KeelFiber *f;
    if (s->free_fibers) {
        f = s->free_fibers;
        s->free_fibers = f->next_free;
        s->free_fiber_count--;
        f->next_free = NULL;
        keel_arena_reset(&f->task.arena);
        f->task.arena.max_bytes = 32 * 1024 * 1024;
    } else {
        f = (KeelFiber *)calloc(1, sizeof(KeelFiber));
        size_t total = KEEL_PAGE_SIZE + KEEL_FIBER_STACK_SIZE;
        void *mem = mmap(NULL, total, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANON, -1, 0);
        if (mem == MAP_FAILED) {
            fprintf(stderr, "keel fatal: mmap fiber stack failed\n");
            abort();
        }
        /* Guard page at stack bottom to catch stack overflow deterministically */
        if (mprotect(mem, KEEL_PAGE_SIZE, PROT_NONE) != 0) abort();
        f->stack_mmap = mem;
        f->stack_mmap_len = total;
        keel_arena_init(&f->task.arena, 32 * 1024 * 1024); /* 32MB default task cap */
    }
    f->next_active = s->active_head;
    f->active_link = &s->active_head;
    if (f->next_active) f->next_active->active_link = &f->next_active;
    s->active_head = f;
    f->task.has_trap_handler = false;
    f->task.trap_msg = NULL;
    f->task.deadline_ns = 0;
    atomic_store_explicit(&f->task.cancelled, false, memory_order_relaxed);
    f->task.held_lock_count = 0;
    f->task.cleanups.disposing = 0;
    f->task.cleanups.failed_drop = false;
    f->task.cleanup_recovery = NULL;
    f->task.trap_cleanup = (KeelClosure){0};
    f->task.trap_cleanup_arg = 0;
    f->task.last_pace_ns = 0;
    f->task.last_read_timed_out = false;
    f->active_task = &f->task;
    f->reg_read_fd = -1;
    f->read_drained_fd = -1;
    f->consec_reads = 0;
    f->read_eof_seen = false;
    f->timed_out = false;
    f->pace_waiting = false;
    f->pace_claimed_by_timer = false;
    f->pace_sched = NULL;
    f->next_pace = NULL;
    f->has_trap = false;
    f->trap_msg = NULL;
    f->result = 0;
    f->next_ready = NULL;
    f->next_timer = NULL;
    f->next_wake = NULL;
    f->reusable = true;
    return f;
}

static void fiber_release(KeelSched *s, KeelFiber *f) {
    *f->active_link = f->next_active;
    if (f->next_active) f->next_active->active_link = f->active_link;
#if __has_feature(thread_sanitizer)
    __tsan_destroy_fiber(f->ctx.tsan_fiber);
#endif
    if (f->reusable && s->free_fiber_count < KEEL_MAX_POOLED_FIBERS) {
        if (f->task.arena.head && f->task.arena.head->cap > KEEL_INITIAL_SLAB_SIZE) {
            keel_arena_destroy(&f->task.arena);
        } else {
            keel_arena_reset(&f->task.arena);
        }
        f->next_free = s->free_fibers;
        s->free_fibers = f;
        s->free_fiber_count++;
    } else {
        keel_arena_destroy(&f->task.arena);
        if (f->stack_mmap) munmap(f->stack_mmap, f->stack_mmap_len);
        free(f);
    }
}

static inline void fiber_switch(KeelCtx *from, KeelCtx *to, bool finished) {
#if __has_feature(address_sanitizer)
    __sanitizer_start_switch_fiber(finished ? NULL : &from->fake_stack,
                                   to->stack_bottom, to->stack_size);
#else
    (void)finished;
#endif
#if __has_feature(thread_sanitizer)
    __tsan_switch_to_fiber(to->tsan_fiber, 0);
#endif
    keel_ctx_switch(from, to);
#if __has_feature(address_sanitizer)
    __sanitizer_finish_switch_fiber(from->fake_stack, NULL, NULL);
#endif
}

#if __has_feature(address_sanitizer)
static void fiber_start_asan(void *arg) {
    KeelFiber *f = arg;
    KeelCtx *scheduler = &tls_sched->sched_ctx;
    __sanitizer_finish_switch_fiber(NULL, &scheduler->stack_bottom, &scheduler->stack_size);
    f->entry(f->arg);
}
#endif

static void fiber_init_ctx(KeelFiber *f, void (*entry)(void *), void *arg) {
    f->entry = entry;
    f->arg = arg;
    memset(&f->ctx, 0, sizeof(f->ctx));
#if __has_feature(thread_sanitizer)
    f->ctx.tsan_fiber = __tsan_create_fiber(0);
#endif
#if __has_feature(address_sanitizer)
    f->ctx.stack_bottom = (char *)f->stack_mmap + KEEL_PAGE_SIZE;
    f->ctx.stack_size = KEEL_FIBER_STACK_SIZE;
    entry = fiber_start_asan;
    arg = f;
#endif
    uintptr_t top = ((uintptr_t)f->stack_mmap + f->stack_mmap_len) & ~(uintptr_t)15;
    f->ctx.regs[0] = (uint64_t)(uintptr_t)entry;               /* x19 */
    f->ctx.regs[1] = (uint64_t)(uintptr_t)arg;                 /* x20 */
    f->ctx.regs[10] = 0;                                       /* x29 (fp) */
    f->ctx.regs[11] = (uint64_t)(uintptr_t)keel_fiber_trampoline; /* x30 (lr) */
    f->ctx.regs[12] = (uint64_t)top;                           /* sp */
}

void keel_fiber_finish(void) {
    KeelSched *s = tls_sched;
    KeelFiber *f = s->current;
    f->state = FIBER_DONE;
    s->active_fibers--;
    fiber_switch(&f->ctx, &s->sched_ctx, true);
    abort();
}

static void sched_yield_current(void) {
    KeelSched *s = tls_sched;
    KeelFiber *f = s->current;
    fiber_switch(&f->ctx, &s->sched_ctx, false);
    if (s->stopping && tls_task->has_trap_handler) keel_trap("server stopped");
}

static void sched_sleep_ns(int64_t ns) {
    KeelSched *s = tls_sched;
    if (!s || ns <= 0) return;
    KeelFiber *f = s->current;
    f->consec_reads = 0;
    sched_add_timer(s, f, keel_clock_mono_ns() + ns);
    sched_yield_current();
}

static bool sched_wait_fd(int fd, int16_t filter) {
    KeelSched *s = tls_sched;
    KeelFiber *f = s->current;
    if (filter == EVFILT_READ) {
        if (f->reg_read_fd != fd) {
            struct kevent ev;
            EV_SET(&ev, (uintptr_t)fd, EVFILT_READ, EV_ADD | EV_CLEAR, 0, 0, f);
            if (kevent(s->kq, &ev, 1, NULL, 0, NULL) < 0) {
                return false;
            }
            f->reg_read_fd = fd;
        }
    } else {
        struct kevent ev;
        EV_SET(&ev, (uintptr_t)fd, filter, EV_ADD | EV_ONESHOT, 0, 0, f);
        if (kevent(s->kq, &ev, 1, NULL, 0, NULL) < 0) {
            return false;
        }
    }
    f->consec_reads = 0;
    f->state = FIBER_WAITING_IO;
    f->wait_fd = fd;
    sched_yield_current();
    return true;
}

/* Returns 1 if IO became ready, 0 if timed out, -1 on kqueue error. */
static int sched_wait_fd_timeout(int fd, int16_t filter, int64_t timeout_ms) {
    if (timeout_ms <= 0) {
        return sched_wait_fd(fd, filter) ? 1 : -1;
    }
    KeelSched *s = tls_sched;
    KeelFiber *f = s->current;
    if (filter == EVFILT_READ) {
        if (f->reg_read_fd != fd) {
            struct kevent ev;
            EV_SET(&ev, (uintptr_t)fd, EVFILT_READ, EV_ADD | EV_CLEAR, 0, 0, f);
            if (kevent(s->kq, &ev, 1, NULL, 0, NULL) < 0) {
                return -1;
            }
            f->reg_read_fd = fd;
        }
    } else {
        struct kevent ev;
        EV_SET(&ev, (uintptr_t)fd, filter, EV_ADD | EV_ONESHOT, 0, 0, f);
        if (kevent(s->kq, &ev, 1, NULL, 0, NULL) < 0) {
            return -1;
        }
    }
    f->consec_reads = 0;
    f->timed_out = false;
    sched_add_timer(s, f, keel_clock_mono_ns() + timeout_ms * 1000000LL);
    f->state = FIBER_WAITING_IO_TIMER;
    f->wait_fd = fd;
    sched_yield_current();
    return f->timed_out ? 0 : 1;
}

static inline void sched_drain_wakes(KeelSched *s) {
    if (!atomic_load_explicit(&s->wake_pending, memory_order_acquire)) return;
    pthread_mutex_lock(&s->wake_mu);
    KeelFiber *wf = s->wake_head;
    s->wake_head = NULL;
    s->wake_tail = NULL;
    atomic_store_explicit(&s->wake_pending, false, memory_order_release);
    pthread_mutex_unlock(&s->wake_mu);
    while (wf) {
        KeelFiber *next = wf->next_wake;
        wf->next_wake = NULL;
        if (wf->state == FIBER_WAITING_PACE) {
            sched_remove_timer(s, wf);
            sched_push_ready(s, wf);
        } else if (wf->state == FIBER_WAITING_ASYNC_IO) {
            sched_push_ready(s, wf);
        }
        wf = next;
    }
}

static void sched_run(KeelSched *s) {
    struct kevent events[128];
    s->running = true;
    while (s->running && s->active_fibers > 0 && !atomic_load(&g_server_stop)) {
        /* 0. Drain any cross-thread event-driven fiber wakeups */
        sched_drain_wakes(s);

        /* 1. Wake expired timers */
        if (s->timers_head) {
            int64_t now = keel_clock_mono_ns();
            while (s->timers_head && s->timers_head->wake_ns <= now) {
                KeelFiber *tf = s->timers_head;
                s->timers_head = tf->next_timer;
                tf->next_timer = NULL;
                if (tf->state == FIBER_WAITING_IO_TIMER) {
                    tf->timed_out = true;
                    sched_push_ready(s, tf);
                } else if (tf->state == FIBER_WAITING_PACE) {
                    pthread_mutex_lock(&s->wake_mu);
                    bool claimed = tf->pace_waiting;
                    if (claimed) tf->pace_waiting = false;
                    pthread_mutex_unlock(&s->wake_mu);
                    if (claimed) {
                        tf->pace_claimed_by_timer = true;
                        sched_push_ready(s, tf);
                    }
                } else if (tf->state == FIBER_WAITING_TIMER) {
                    sched_push_ready(s, tf);
                }
            }
        }

        /* 2. Run one bounded pass of currently ready fibers */
        KeelFiber *batch_end = s->ready_tail;
        if (batch_end) {
            for (;;) {
                KeelFiber *f = sched_pop_ready(s);
                if (!f) break;
                s->current = f;
                tls_task = f->active_task ? f->active_task : &f->task;
                keel_active_cleanups = &tls_task->cleanups;
                f->state = FIBER_RUNNING;
                fiber_switch(&s->sched_ctx, &f->ctx, false);
                f->active_task = tls_task;
                s->current = NULL;
                tls_task = NULL;
                keel_active_cleanups = NULL;
                bool done_batch = (f == batch_end);
                if (f->state == FIBER_DONE && f->reusable) {
                    fiber_release(s, f);
                }
                if (done_batch) break;
            }
        }

        if (s->active_fibers <= 0 || atomic_load(&g_server_stop)) break;

        /* Drain wakes that arrived during the fiber pass before sleeping in kevent */
        sched_drain_wakes(s);

        /* 3. Poll kqueue (non-blocking if fibers remain ready, else until IO or timer) */
        struct timespec ts;
        if (s->ready_head) {
            ts.tv_sec = 0;
            ts.tv_nsec = 0;
        } else {
            int64_t timeout_ns = 100 * 1000000LL; /* 100ms heartbeat for clean shutdown */
            if (s->timers_head) {
                int64_t diff = s->timers_head->wake_ns - keel_clock_mono_ns();
                if (diff < 0) diff = 0;
                if (diff < timeout_ns) timeout_ns = diff;
            }
            ts.tv_sec = timeout_ns / 1000000000LL;
            ts.tv_nsec = timeout_ns % 1000000000LL;
        }

        int n = kevent(s->kq, NULL, 0, events, 128, &ts);
        if (n > 0) {
            for (int i = 0; i < n; i++) {
                if (events[i].filter == EVFILT_USER) continue;
                KeelFiber *wf = (KeelFiber *)events[i].udata;
                if (wf && (wf->state == FIBER_WAITING_IO || wf->state == FIBER_WAITING_IO_TIMER)) {
                    if (wf->state == FIBER_WAITING_IO_TIMER) {
                        sched_remove_timer(s, wf);
                        wf->timed_out = false;
                    }
                    sched_push_ready(s, wf);
                }
            }
            sched_drain_wakes(s);
        }
    }
}

/* =========================================================================
 * Multi-Core SO_REUSEPORT Fiber Server & Non-Blocking Networking
 * ========================================================================= */

typedef struct {
    int notify_r;
    int notify_w;
    KeelConnHandler handler;
    void *user_ctx;
    int worker_id;
} WorkerArgs;

typedef struct {
    int fd;
    KeelConnHandler handler;
    void *user_ctx;
} ConnFiberArg;

static void set_nonblocking(int fd) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags >= 0) fcntl(fd, F_SETFL, flags | O_NONBLOCK);
}

void keel_task_set_trap_cleanup(KeelClosure cleanup, int64_t arg) {
    KeelTask *t = cur_task();
    keel_closure_retain(cleanup);
    keel_closure_release(t->trap_cleanup);
    t->trap_cleanup = cleanup;
    t->trap_cleanup_arg = arg;
}

void keel_task_clear_trap_cleanup(void) {
    KeelTask *t = cur_task();
    keel_closure_release(t->trap_cleanup);
    t->trap_cleanup = (KeelClosure){0};
    t->trap_cleanup_arg = 0;
}

static void conn_fiber_entry(void *arg) {
    ConnFiberArg *ca = (ConnFiberArg *)arg;
    int fd = ca->fd;
    KeelConnHandler handler = ca->handler;
    void *user_ctx = ca->user_ctx;
    /* Isolated trap handler per connection/request */
    KeelTask *t = cur_task();
    int jv = sigsetjmp(t->trap_jmp, 1);
    if (jv == 0) {
        t->has_trap_handler = true;
        if (!tls_sched->stopping) handler(fd, user_ctx);
    } else {
        t->cleanup_recovery = NULL;
        if (jv == 3) unwind_trap(t, false, 0);
        t->has_trap_handler = false;
        /* Unwind any Mutex/RwLock held across the faulting trap in LIFO order */
        while (t->held_lock_count > 0) {
            KeelHeldLock hl = t->held_locks[t->held_lock_count - 1];
            if (hl.kind != 2) t->held_lock_count--;
            if (hl.kind == 0) {
                pthread_mutex_unlock((pthread_mutex_t *)(uintptr_t)hl.handle);
            } else if (hl.kind == 1) {
                pthread_rwlock_unlock((pthread_rwlock_t *)(uintptr_t)hl.handle);
            } else {
                keel_protect_unlock((KeelProtect *)(uintptr_t)hl.handle);
            }
        }
        keel_arena_reset(&t->arena);
        if (t->trap_cleanup.fn) {
            KeelClosure cl = t->trap_cleanup;
            int64_t carg = t->trap_cleanup_arg;
            t->trap_cleanup = (KeelClosure){0};
            t->trap_cleanup_arg = 0;
            KeelNetConnFn cfn = (KeelNetConnFn)cl.fn;
            cfn(cl.env, carg);
            keel_closure_release(cl);
        }
    }
    t->has_trap_handler = false;
    keel_closure_release(t->trap_cleanup);
    t->trap_cleanup = (KeelClosure){0};
    t->trap_cleanup_arg = 0;
    close(fd);
}

typedef struct {
    int notify_r;
    KeelConnHandler handler;
    void *user_ctx;
} DispatchFiberArg;

static void dispatch_fiber_entry(void *arg) {
    DispatchFiberArg *da = (DispatchFiberArg *)arg;
    KeelSched *s = tls_sched;
    int fds[64];
    while (!atomic_load(&g_server_stop)) {
        ssize_t n = read(da->notify_r, fds, sizeof(fds));
        if (n < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                if (!sched_wait_fd(da->notify_r, EVFILT_READ)) break;
                continue;
            }
            if (errno == EINTR) continue;
            break;
        }
        if (n == 0) break; /* Server shutting down */
        int count = (int)(n / (ssize_t)sizeof(int));
        for (int i = 0; i < count; i++) {
            int cfd = fds[i];
            KeelFiber *cf = fiber_acquire(s);
            ConnFiberArg *ca = (ConnFiberArg *)arena_alloc(&cf->task.arena, sizeof(ConnFiberArg));
            ca->fd = cfd;
            ca->handler = da->handler;
            ca->user_ctx = da->user_ctx;
            fiber_init_ctx(cf, conn_fiber_entry, ca);
            s->active_fibers++;
            sched_push_ready(s, cf);
        }
    }
    close(da->notify_r);
}

static int make_listen_socket(const char *host, int port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    setsockopt(fd, SOL_SOCKET, SO_REUSEPORT, &one, sizeof(one));
    set_nonblocking(fd);

    struct sockaddr_in sin;
    memset(&sin, 0, sizeof(sin));
    sin.sin_family = AF_INET;
    sin.sin_port = htons((uint16_t)port);
    if (!host || strcmp(host, "0.0.0.0") == 0 || host[0] == '\0') {
        sin.sin_addr.s_addr = INADDR_ANY;
    } else if (inet_pton(AF_INET, host, &sin.sin_addr) != 1) {
        sin.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    }

    if (bind(fd, (struct sockaddr *)&sin, sizeof(sin)) < 0) {
        close(fd);
        return -1;
    }
    if (listen(fd, 4096) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static _Thread_local int64_t tls_worker_id = 0;

static _Thread_local int64_t tls_db_handle;

static void *worker_thread_main(void *arg) {
    stack_t alt = { .ss_size = 64 * 1024 }, previous;
    alt.ss_sp = malloc(alt.ss_size);
    if (!alt.ss_sp || sigaltstack(&alt, &previous) != 0) abort();
    WorkerArgs *wa = (WorkerArgs *)arg;
    tls_worker_id = (int64_t)wa->worker_id;

    KeelSched sched;
    memset(&sched, 0, sizeof(sched));
#if __has_feature(thread_sanitizer)
    sched.sched_ctx.tsan_fiber = __tsan_get_current_fiber();
#endif
    sched.kq = kqueue();
    pthread_mutex_init(&sched.wake_mu, NULL);
    atomic_store_explicit(&sched.wake_pending, false, memory_order_relaxed);
    atomic_store_explicit(&sched.aio_pending, 0, memory_order_relaxed);
    if (sched.kq >= 0) {
        struct kevent uev;
        EV_SET(&uev, 1, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0, NULL);
        kevent(sched.kq, &uev, 1, NULL, 0, NULL);
    }
    tls_sched = &sched;

    KeelFiber *df = fiber_acquire(&sched);
    DispatchFiberArg *da = (DispatchFiberArg *)arena_alloc(&df->task.arena, sizeof(DispatchFiberArg));
    da->notify_r = wa->notify_r;
    da->handler = wa->handler;
    da->user_ctx = wa->user_ctx;
    fiber_init_ctx(df, dispatch_fiber_entry, da);
    sched.active_fibers = 1;
    sched_push_ready(&sched, df);

    sched_run(&sched);

    sched.stopping = true;
    outbuf_detach_sched(&sched);
    /* Wait for all in-flight async I/O operations targeting this scheduler/fibers
       before resuming parked fibers or tearing down stacks and kqueue. */
    while (atomic_load_explicit(&sched.aio_pending, memory_order_acquire) > 0) {
        struct timespec ts = { 0, 100000 };
        nanosleep(&ts, NULL);
    }
    sched_drain_wakes(&sched);
    /* Resume parked handlers on their own stacks so task cancellation can
       release their resources before their stack mappings disappear. */
    while (sched.active_head) {
        KeelFiber *f = sched.active_head;
        sched.current = f;
        tls_task = f->active_task;
        keel_active_cleanups = &tls_task->cleanups;
        fiber_switch(&sched.sched_ctx, &f->ctx, false);
        if (f->state == FIBER_DONE) fiber_release(&sched, f);
    }
    sched.current = NULL;
    tls_task = NULL;
    keel_active_cleanups = NULL;

    /* Cleanup pooled fibers */
    KeelFiber *ff = sched.free_fibers;
    while (ff) {
        KeelFiber *next = ff->next_free;
        keel_arena_destroy(&ff->task.arena);
        if (ff->stack_mmap) munmap(ff->stack_mmap, ff->stack_mmap_len);
        free(ff);
        ff = next;
    }
    keel_sql_close(tls_db_handle);
    pthread_mutex_destroy(&sched.wake_mu);
    free(tls_scratch_slab);
    tls_scratch_slab = NULL;
    while (tls_slab_pool) {
        KeelSlab *next = tls_slab_pool->next;
        free(tls_slab_pool);
        tls_slab_pool = next;
    }
    tls_slab_pool_count = 0;
    close(sched.kq);
    tls_sched = NULL;
    /* Darwin validates ss_size even when disabling the alternate stack. */
    if (previous.ss_flags & SS_DISABLE) previous.ss_size = alt.ss_size;
    if (sigaltstack(&previous, NULL) != 0) abort();
    free(alt.ss_sp);
    return NULL;
}

static int64_t keel_perf_cpu_count(void) {
#ifdef __APPLE__
    int32_t pcores = 0;
    size_t sz = sizeof(pcores);
    if (sysctlbyname("hw.perflevel0.physicalcpu", &pcores, &sz, NULL, 0) == 0 && pcores > 0) {
        return (int64_t)pcores;
    }
#endif
    return keel_cpu_count();
}

int64_t keel_net_serve(KeelStr host, int64_t port, int64_t workers,
                       KeelConnHandler handler, void *user_ctx) {
    pthread_once(&guard_handler_once, install_guard_handler);
    signal(SIGPIPE, SIG_IGN);
    atomic_store(&g_server_stop, false);

    if (workers <= 0) workers = keel_perf_cpu_count();
    if (workers < 1) workers = 1;
    if (workers > 64) workers = 64;

    char host_buf[128];
    size_t hlen = (size_t)host.len < sizeof(host_buf) - 1 ? (size_t)host.len : sizeof(host_buf) - 1;
    if (hlen > 0) memcpy(host_buf, host.ptr, hlen);
    host_buf[hlen] = '\0';

    int lfd = make_listen_socket(host_buf, (int)port);
    if (lfd < 0) {
        fprintf(stderr, "keel net: failed to bind %s:%lld: %s\n",
                host_buf, (long long)port, strerror(errno));
        return -1;
    }

    pthread_t *threads = (pthread_t *)calloc((size_t)workers, sizeof(pthread_t));
    WorkerArgs *args = (WorkerArgs *)calloc((size_t)workers, sizeof(WorkerArgs));

    for (int64_t i = 0; i < workers; i++) {
        int pfd[2];
        if (pipe(pfd) != 0) {
            close(lfd);
            free(threads);
            free(args);
            return -1;
        }
        set_nonblocking(pfd[0]);
        args[i].notify_r = pfd[0];
        args[i].notify_w = pfd[1];
        args[i].handler = handler;
        args[i].user_ctx = user_ctx;
        args[i].worker_id = (int)i;
        pthread_create(&threads[i], NULL, worker_thread_main, &args[i]);
    }

    /* Main thread: lock-free round-robin kqueue acceptor */
    int akq = kqueue();
    struct kevent aev;
    EV_SET(&aev, (uintptr_t)lfd, EVFILT_READ, EV_ADD, 0, 0, NULL);
    kevent(akq, &aev, 1, NULL, 0, NULL);
    struct kevent out_ev;
    struct timespec ats = { .tv_sec = 0, .tv_nsec = 100 * 1000000LL };
    uint64_t rr = 0;

    while (!atomic_load(&g_server_stop)) {
        int nev = kevent(akq, NULL, 0, &out_ev, 1, &ats);
        if (nev <= 0) continue;
        for (;;) {
            struct sockaddr_storage addr;
            socklen_t alen = sizeof(addr);
            int cfd = accept(lfd, (struct sockaddr *)&addr, &alen);
            if (cfd < 0) {
                if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                if (errno == EINTR) continue;
                break;
            }
            set_nonblocking(cfd);
            int one = 1;
            setsockopt(cfd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
            int target = (int)(rr++ % (uint64_t)workers);
            if (write(args[target].notify_w, &cfd, sizeof(int)) != (ssize_t)sizeof(int)) {
                close(cfd);
            }
        }
    }

    close(akq);
    close(lfd);
    for (int64_t i = 0; i < workers; i++) {
        close(args[i].notify_w);
    }
    for (int64_t i = 0; i < workers; i++) {
        pthread_join(threads[i], NULL);
    }

    free(threads);
    free(args);
    return 0;
}

void keel_net_stop_all(void) {
    atomic_store(&g_server_stop, true);
}

int64_t keel_net_connect(KeelStr host, int64_t port) {
    const char *h = keel_str_to_cstr(host);
    char port_str[32];
    snprintf(port_str, sizeof(port_str), "%lld", (long long)port);

    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(h, port_str, &hints, &res) != 0 || !res) return -1;

    int fd = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
    if (fd < 0) {
        freeaddrinfo(res);
        return -1;
    }
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));

    if (tls_sched) {
        set_nonblocking(fd);
        int rc = connect(fd, res->ai_addr, res->ai_addrlen);
        if (rc < 0 && errno == EINPROGRESS) {
            sched_wait_fd(fd, EVFILT_WRITE);
            int so_err = 0;
            socklen_t slen = sizeof(so_err);
            getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_err, &slen);
            if (so_err != 0) {
                close(fd);
                freeaddrinfo(res);
                return -1;
            }
        } else if (rc < 0) {
            close(fd);
            freeaddrinfo(res);
            return -1;
        }
    } else {
        if (connect(fd, res->ai_addr, res->ai_addrlen) < 0) {
            close(fd);
            freeaddrinfo(res);
            return -1;
        }
    }
    freeaddrinfo(res);
    return (int64_t)fd;
}

static inline void net_maybe_cooperative_yield(void) {
    if (tls_sched && tls_sched->current) {
        KeelFiber *f = tls_sched->current;
        if (++f->consec_reads >= 16) {
            f->consec_reads = 0;
            sched_push_ready(tls_sched, f);
            sched_yield_current();
        }
    }
}

bool keel_net_last_timed_out(void) {
    return cur_task()->last_read_timed_out;
}

KeelStr keel_net_read_timed(int64_t fd, int64_t max_bytes, int64_t timeout_ms) {
    KeelTask *t = cur_task();
    t->last_read_timed_out = false;
    if (max_bytes <= 0) return (KeelStr){ .ptr = "", .len = 0 };
    net_maybe_cooperative_yield();
    size_t req_sz = (size_t)max_bytes + 1;
    char *buf = (char *)keel_alloc(req_sz);
    for (;;) {
        ssize_t n = recv((int)fd, buf, (size_t)max_bytes, 0);
        if (n >= 0) {
            buf[n] = '\0';
            arena_shrink_tail(&t->arena, buf, req_sz, (size_t)n + 1);
            return (KeelStr){ .ptr = buf, .len = (int64_t)n };
        }
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            if (tls_sched) {
                int wr = sched_wait_fd_timeout((int)fd, EVFILT_READ, timeout_ms);
                if (wr == 1) continue;
                if (wr == 0) t->last_read_timed_out = true;
                arena_shrink_tail(&t->arena, buf, req_sz, 1);
                return (KeelStr){ .ptr = "", .len = 0 };
            }
        }
        if (errno == EINTR) continue;
        arena_shrink_tail(&t->arena, buf, req_sz, 1);
        return (KeelStr){ .ptr = "", .len = 0 };
    }
}

KeelStr keel_net_read(int64_t fd, int64_t max_bytes) {
    return keel_net_read_timed(fd, max_bytes, 0);
}

KeelStr keel_net_read_append(int64_t fd, KeelStr prefix, int64_t max_bytes) {
    KeelTask *t = cur_task();
    t->last_read_timed_out = false;
    if (max_bytes <= 0) return prefix;
    net_maybe_cooperative_yield();
    size_t plen = prefix.len > 0 ? (size_t)prefix.len : 0;
    size_t req_sz = plen + (size_t)max_bytes + 1;
    char *buf = (char *)keel_alloc(req_sz);
    if (plen > 0) memcpy(buf, prefix.ptr, plen);
    for (;;) {
        ssize_t n = recv((int)fd, buf + plen, (size_t)max_bytes, 0);
        if (n > 0) {
            buf[plen + (size_t)n] = '\0';
            arena_shrink_tail(&t->arena, buf, req_sz, plen + (size_t)n + 1);
            return (KeelStr){ .ptr = buf, .len = (int64_t)(plen + (size_t)n) };
        }
        if (n == 0) {
            arena_shrink_tail(&t->arena, buf, req_sz, 1);
            return (KeelStr){ .ptr = "", .len = 0 };
        }
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            if (tls_sched) {
                if (!sched_wait_fd((int)fd, EVFILT_READ)) {
                    arena_shrink_tail(&t->arena, buf, req_sz, 1);
                    return (KeelStr){ .ptr = "", .len = 0 };
                }
                continue;
            }
        }
        if (errno == EINTR) continue;
        arena_shrink_tail(&t->arena, buf, req_sz, 1);
        return (KeelStr){ .ptr = "", .len = 0 };
    }
}

/* Read directly into KeelBuf with zero extra arena slabs. Returns >0 bytes, 0 EOF/err, -2 timeout. */
int64_t keel_net_read_into_buf(int64_t fd, KeelBuf *b, int64_t max_bytes, int64_t timeout_ms) {
    KeelTask *t = cur_task();
    t->last_read_timed_out = false;
    if (!b || max_bytes <= 0) return 0;
    net_maybe_cooperative_yield();
    if (b->len + max_bytes + 1 > b->cap) {
        keel_buf_grow(b, max_bytes);
    }
    for (;;) {
        ssize_t n = recv((int)fd, b->buf + b->len, (size_t)max_bytes, 0);
        if (n > 0) {
            b->len += (int64_t)n;
            b->buf[b->len] = '\0';
            return (int64_t)n;
        }
        if (n == 0) return 0;
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            if (tls_sched) {
                int wr = sched_wait_fd_timeout((int)fd, EVFILT_READ, timeout_ms);
                if (wr == 1) continue;
                if (wr == 0) {
                    t->last_read_timed_out = true;
                    return -2;
                }
                return 0;
            }
        }
        if (errno == EINTR) continue;
        return 0;
    }
}

struct KeelBytesBuf {
    char *data;
    size_t cap, head, len;
};

int64_t keel_bytesbuf_new(int64_t cap) {
    KeelBytesBuf *b = calloc(1, sizeof(*b));
    if (!b) keel_trap("BytesBuf allocation failed");
    if (cap > 0) {
        b->data = malloc((size_t)cap);
        if (!b->data) {
            free(b);
            keel_trap("BytesBuf allocation failed");
        }
        b->cap = (size_t)cap;
    }
    return (int64_t)(uintptr_t)b;
}

void keel_bytesbuf_free(int64_t h) {
    KeelBytesBuf *b = (KeelBytesBuf *)(uintptr_t)h;
    if (b) free(b->data);
    free(b);
}

static void bytesbuf_reserve(KeelBytesBuf *b, size_t extra) {
    if (extra <= b->cap - b->head - b->len) return;
    if (extra > INT64_MAX - b->len) keel_trap("BytesBuf capacity overflow");
    size_t need = b->len + extra;
    if (need > b->cap) {
        size_t cap = b->cap <= INT64_MAX / 2 ? b->cap * 2 : need;
        if (cap < need) cap = need;
        char *data = realloc(b->data, cap);
        if (!data) keel_trap("BytesBuf allocation failed");
        b->data = data;
        b->cap = cap;
    }
    if (b->head) {
        memmove(b->data, b->data + b->head, b->len);
        b->head = 0;
    }
}

void keel_bytesbuf_append(int64_t h, KeelStr data) {
    KeelBytesBuf *b = (KeelBytesBuf *)(uintptr_t)h;
    if (!b || data.len <= 0) return;
    if ((size_t)data.len > b->cap - b->head - b->len) {
        /* A slice of our own view must follow the data across compaction or growth. */
        uintptr_t offset = (uintptr_t)data.ptr - ((uintptr_t)b->data + b->head);
        bool from_view = offset < b->len;
        bytesbuf_reserve(b, (size_t)data.len);
        if (from_view) data.ptr = b->data + b->head + offset;
    }
    memcpy(b->data + b->head + b->len, data.ptr, (size_t)data.len);
    b->len += (size_t)data.len;
}

int64_t keel_bytesbuf_read_fd_timed(int64_t h, int64_t fd, int64_t max_bytes, int64_t timeout_ms) {
    KeelBytesBuf *b = (KeelBytesBuf *)(uintptr_t)h;
    KeelTask *t = cur_task();
    t->last_read_timed_out = false;
    if (!b || max_bytes <= 0 || fd < 0 || fd > INT_MAX) return 0;
    net_maybe_cooperative_yield();
    // A socket read may return a short chunk. Reuse the available half-buffer
    // before doubling capacity just to receive the rest of a partial frame.
    size_t room = b->cap - b->head - b->len;
    size_t after_compaction = b->cap - b->len;
    size_t minimum = (size_t)max_bytes / 2 + ((size_t)max_bytes & 1);
    if (room < (size_t)max_bytes && room >= minimum) max_bytes = (int64_t)room;
    else if (after_compaction < (size_t)max_bytes && after_compaction >= minimum) max_bytes = (int64_t)after_compaction;
    bytesbuf_reserve(b, (size_t)max_bytes);
    int64_t start = timeout_ms > 0 ? keel_clock_mono_ns() : 0;
    bool wait = !tls_sched && timeout_ms > 0;
    for (;;) {
        if (wait) {
            int ms = -1;
            if (timeout_ms > 0) {
                int64_t left = timeout_ms - (keel_clock_mono_ns() - start) / 1000000;
                if (left <= 0) {
                    t->last_read_timed_out = true;
                    return -2;
                }
                ms = left > INT_MAX ? INT_MAX : (int)left;
            }
            int ready;
            if (tls_sched) {
                ready = sched_wait_fd_timeout((int)fd, EVFILT_READ, ms);
            } else {
                struct pollfd pfd = { .fd = (int)fd, .events = POLLIN };
                ready = poll(&pfd, 1, ms);
            }
            if (ready == 0 || (ready < 0 && errno == EINTR)) continue;
            if (ready < 0) return 0;
        }
        ssize_t n = read((int)fd, b->data + b->head + b->len, (size_t)max_bytes);
        if (n >= 0) {
            b->len += (size_t)n;
            return n;
        }
        if (errno == EINTR) continue;
        if (errno != EAGAIN && errno != EWOULDBLOCK) return 0;
        wait = true;
    }
}

int64_t keel_bytesbuf_read_fd(int64_t h, int64_t fd, int64_t max_bytes) {
    return keel_bytesbuf_read_fd_timed(h, fd, max_bytes, 0);
}

KeelStr keel_bytesbuf_view(int64_t h) {
    KeelBytesBuf *b = (KeelBytesBuf *)(uintptr_t)h;
    if (!b || !b->data) return KEEL_STR("");
    return (KeelStr){ .ptr = b->data + b->head, .len = (int64_t)b->len };
}

void keel_bytesbuf_consume(int64_t h, int64_t n) {
    KeelBytesBuf *b = (KeelBytesBuf *)(uintptr_t)h;
    if (!b || n <= 0) return;
    if ((size_t)n >= b->len) {
        b->head = b->len = 0;
    } else {
        b->head += (size_t)n;
        b->len -= (size_t)n;
    }
}

int64_t keel_bytesbuf_len(int64_t h) {
    KeelBytesBuf *b = (KeelBytesBuf *)(uintptr_t)h;
    return b ? (int64_t)b->len : 0;
}

void keel_bytesbuf_clear(int64_t h) {
    KeelBytesBuf *b = (KeelBytesBuf *)(uintptr_t)h;
    if (b) b->head = b->len = 0;
}

int64_t keel_net_write(int64_t fd, KeelStr data) {
    int64_t sent = 0;
    while (sent < data.len) {
        ssize_t n = send((int)fd, data.ptr + sent, (size_t)(data.len - sent), 0);
        if (n > 0) {
            sent += n;
            continue;
        }
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            if (tls_sched) {
                if (!sched_wait_fd((int)fd, EVFILT_WRITE)) return -1;
                continue;
            }
        }
        if (n < 0 && errno == EINTR) continue;
        return -1;
    }
    return sent;
}

void keel_net_close(int64_t fd) {
    if (fd >= 0) {
        KeelFiber *f = tls_sched ? tls_sched->current : NULL;
        if (f && f->reg_read_fd == (int)fd) {
            f->reg_read_fd = -1;
        }
        close((int)fd);
    }
}

/* =========================================================================
 * Strings & StringBuilder
 * ========================================================================= */

KeelStr keel_str_from_cstr(const char *s) {
    if (!s) return (KeelStr){ .ptr = "", .len = 0 };
    size_t n = strlen(s);
    char *buf = (char *)keel_alloc(n + 1);
    memcpy(buf, s, n + 1);
    return (KeelStr){ .ptr = buf, .len = (int64_t)n };
}

KeelStr keel_str_copy(KeelStr s) {
    if (s.len == 0) return KEEL_STR("");
    char *buf = (char *)keel_alloc((size_t)s.len + 1);
    if (s.len > 0) memcpy(buf, s.ptr, (size_t)s.len);
    buf[s.len] = '\0';
    return (KeelStr){ .ptr = buf, .len = s.len };
}

KeelStr keel_str_persist(KeelStr s) {
    if (s.len <= 0) return (KeelStr){ .ptr = "", .len = 0 };
    char *buf = (char *)malloc((size_t)s.len + 1);
    if (!buf) keel_trap("out of memory");
    memcpy(buf, s.ptr, (size_t)s.len);
    buf[s.len] = '\0';
    return (KeelStr){ .ptr = buf, .len = s.len };
}

void keel_str_free_persist(KeelStr s) {
    if (s.len > 0 && s.ptr) free((void *)s.ptr);
}

void keel_str_replace_persist(KeelStr *dst, KeelStr src) {
    KeelStr next = keel_str_persist(src);
    keel_str_free_persist(*dst);
    *dst = next;
}

KeelStr keel_str_concat(KeelStr a, KeelStr b) {
    if (a.len == 0) return b;
    if (b.len == 0) return a;
    int64_t n = a.len + b.len;
    char *buf = (char *)keel_alloc((size_t)n + 1);
    memcpy(buf, a.ptr, (size_t)a.len);
    memcpy(buf + a.len, b.ptr, (size_t)b.len);
    buf[n] = '\0';
    return (KeelStr){ .ptr = buf, .len = n };
}

int64_t keel_str_cmp(KeelStr a, KeelStr b) {
    int64_t m = a.len < b.len ? a.len : b.len;
    int r = m > 0 ? memcmp(a.ptr, b.ptr, (size_t)m) : 0;
    if (r != 0) return r < 0 ? -1 : 1;
    if (a.len < b.len) return -1;
    if (a.len > b.len) return 1;
    return 0;
}

KeelStr keel_str_trim(KeelStr s) {
    int64_t start = 0;
    int64_t end = s.len;
    while (start < end && isspace((unsigned char)s.ptr[start])) start++;
    while (end > start && isspace((unsigned char)s.ptr[end - 1])) end--;
    return keel_str_slice(s, start, end);
}

KeelStr keel_str_to_lower(KeelStr s) {
    char *buf = (char *)keel_alloc((size_t)s.len + 1);
    for (int64_t i = 0; i < s.len; i++) buf[i] = (char)tolower((unsigned char)s.ptr[i]);
    buf[s.len] = '\0';
    return (KeelStr){ .ptr = buf, .len = s.len };
}

KeelStr keel_str_to_upper(KeelStr s) {
    char *buf = (char *)keel_alloc((size_t)s.len + 1);
    for (int64_t i = 0; i < s.len; i++) buf[i] = (char)toupper((unsigned char)s.ptr[i]);
    buf[s.len] = '\0';
    return (KeelStr){ .ptr = buf, .len = s.len };
}

KeelStr keel_str_replace(KeelStr s, KeelStr old_s, KeelStr new_s) {
    if (old_s.len == 0) return s;
    KeelBuf *b = keel_buf_new(s.len + 16);
    int64_t pos = 0;
    while (pos <= s.len) {
        int64_t idx = keel_str_index_of(s, old_s, pos);
        if (idx < 0) {
            keel_buf_push_str(b, keel_str_slice(s, pos, s.len));
            break;
        }
        keel_buf_push_str(b, keel_str_slice(s, pos, idx));
        keel_buf_push_str(b, new_s);
        pos = idx + old_s.len;
    }
    return keel_buf_finish(b);
}

KeelStr keel_str_from_int(int64_t v) {
    char tmp[24];
    char *p = tmp + sizeof(tmp);
    uint64_t uv = v < 0 ? (uint64_t)(-(v + 1)) + 1ULL : (uint64_t)v;
    do {
        *--p = (char)('0' + (uv % 10ULL));
        uv /= 10ULL;
    } while (uv != 0ULL);
    if (v < 0) *--p = '-';
    int64_t n = (int64_t)((tmp + sizeof(tmp)) - p);
    char *buf = (char *)keel_alloc((size_t)n + 1);
    memcpy(buf, p, (size_t)n);
    buf[n] = '\0';
    return (KeelStr){ .ptr = buf, .len = n };
}

KeelStr keel_str_from_float(double v) {
    char tmp[64];
    int n = snprintf(tmp, sizeof(tmp), "%.15g", v);
    char *buf = (char *)keel_alloc((size_t)n + 1);
    memcpy(buf, tmp, (size_t)n + 1);
    return (KeelStr){ .ptr = buf, .len = n };
}

KeelStr keel_str_from_bool(bool v) {
    return v ? KEEL_STR("true") : KEEL_STR("false");
}

KeelStr keel_str_from_byte(uint8_t b) {
    char *buf = (char *)keel_alloc(2);
    buf[0] = (char)b;
    buf[1] = '\0';
    return (KeelStr){ .ptr = buf, .len = 1 };
}

int64_t keel_str_to_int(KeelStr s, bool *ok) {
    KeelStr t = keel_str_trim(s);
    if (t.len == 0) { if (ok) *ok = false; return 0; }
    const char *c = keel_str_to_cstr(t);
    char *end = NULL;
    errno = 0;
    long long v = strtoll(c, &end, 10);
    if (errno != 0 || end == c || *end != '\0') {
        if (ok) *ok = false;
        return 0;
    }
    if (ok) *ok = true;
    return (int64_t)v;
}

double keel_str_to_float(KeelStr s, bool *ok) {
    KeelStr t = keel_str_trim(s);
    if (t.len == 0) { if (ok) *ok = false; return 0.0; }
    const char *c = keel_str_to_cstr(t);
    char *end = NULL;
    errno = 0;
    double v = strtod(c, &end);
    if (errno != 0 || end == c || *end != '\0') {
        if (ok) *ok = false;
        return 0.0;
    }
    if (ok) *ok = true;
    return v;
}

const char *keel_str_to_cstr(KeelStr s) {
    char *buf = (char *)keel_alloc((size_t)s.len + 1);
    if (s.len > 0) memcpy(buf, s.ptr, (size_t)s.len);
    buf[s.len] = '\0';
    return buf;
}

/* StringBuilder */
KeelBuf *keel_buf_new(int64_t initial_cap) {
    if (initial_cap < 32) initial_cap = 32;
    KeelBuf *b = (KeelBuf *)keel_alloc(sizeof(KeelBuf));
    b->buf = (char *)keel_alloc((size_t)initial_cap);
    b->len = 0;
    b->cap = initial_cap;
    return b;
}

void keel_buf_grow(KeelBuf *b, int64_t need) {
    if (b->len + need + 1 <= b->cap) return;
    int64_t ncap = b->cap * 2;
    while (ncap < b->len + need + 1) ncap *= 2;
    char *nb = (char *)keel_alloc((size_t)ncap);
    if (b->len > 0) memcpy(nb, b->buf, (size_t)b->len);
    b->buf = nb;
    b->cap = ncap;
}

/* =========================================================================
 * CoW Lists & Maps
 * ========================================================================= */

void *keel_snapshot_alloc(size_t size, bool heap) {
    if (!heap) return keel_alloc(size);
    void *p = malloc(size ? size : 1);
    if (!p) abort();
    return p;
}

KeelList keel_snapshot_list(KeelList source, bool heap) {
    if (!source.hdr) return source;
    KeelListHdr *h = keel_snapshot_alloc(sizeof(*h), heap);
    *h = *source.hdr;
    h->rc = heap ? UINT32_MAX : 1;
    size_t size = (size_t)h->len * (size_t)h->elem_size;
    h->cap = h->len;
    h->data = keel_snapshot_alloc(size, heap);
    if (size) memcpy(h->data, source.hdr->data, size);
    return (KeelList){h};
}

KeelMap keel_snapshot_map(KeelMap source, bool heap) {
    if (!source.hdr) return source;
    KeelMapHdr *h = keel_snapshot_alloc(sizeof(*h), heap);
    *h = *source.hdr;
    h->rc = heap ? UINT32_MAX : 1;
    size_t size = (size_t)h->cap * sizeof(*h->entries);
    h->entries = keel_snapshot_alloc(size, heap);
    memcpy(h->entries, source.hdr->entries, size);
    return (KeelMap){h};
}

KeelIntMap keel_snapshot_intmap(KeelIntMap source, bool heap) {
    if (!source.hdr) return source;
    KeelIntMapHdr *h = keel_snapshot_alloc(sizeof(*h), heap);
    *h = *source.hdr;
    h->rc = heap ? UINT32_MAX : 1;
    size_t size = (size_t)h->cap * sizeof(*h->entries);
    h->entries = keel_snapshot_alloc(size, heap);
    memcpy(h->entries, source.hdr->entries, size);
    return (KeelIntMap){h};
}

KeelList keel_list_new(int32_t elem_size, int64_t initial_cap) {
    if (initial_cap < 4) initial_cap = 4;
    if (elem_size < 1) elem_size = 8;
    KeelListHdr *h = (KeelListHdr *)keel_alloc(sizeof(KeelListHdr));
    h->data = (uint8_t *)keel_alloc((size_t)elem_size * (size_t)initial_cap);
    h->len = 0;
    h->cap = initial_cap;
    h->rc = 1;
    h->elem_size = elem_size;
    h->retain_elem = NULL;
    h->release_elem = NULL;
    return (KeelList){ .hdr = h };
}

KeelList keel_list_filled(int32_t elem_size, int64_t count, const void *elem) {
    if (count < 0) count = 0;
    if (elem_size < 1) elem_size = 8;
    int64_t cap = count < 4 ? 4 : count;
    KeelListHdr *h = (KeelListHdr *)keel_alloc(sizeof(KeelListHdr));
    h->len = count;
    h->cap = cap;
    h->rc = 1;
    h->elem_size = elem_size;
    h->retain_elem = NULL;
    h->release_elem = NULL;
    bool all_zero = true;
    const uint8_t *eb = (const uint8_t *)elem;
    for (int32_t i = 0; i < elem_size; i++) {
        if (eb[i] != 0) { all_zero = false; break; }
    }
    if (all_zero) {
        h->data = (uint8_t *)keel_alloc_zero((size_t)elem_size * (size_t)cap);
    } else {
        h->data = (uint8_t *)keel_alloc((size_t)elem_size * (size_t)cap);
        for (int64_t i = 0; i < count; i++) {
            memcpy(h->data + (size_t)i * (size_t)elem_size, elem, (size_t)elem_size);
        }
    }
    return (KeelList){ .hdr = h };
}

void keel_list_release_slow(KeelListHdr *h) {
    for (int64_t i = 0; i < h->len; i++)
        h->release_elem(h->data + (size_t)i * (size_t)h->elem_size);
}

static void list_ensure_unique(KeelList *l, int64_t min_cap) {
    if (!l->hdr) {
        *l = keel_list_new(8, min_cap > 4 ? min_cap : 4);
        return;
    }
    KeelListHdr *h = l->hdr;
    if (h->rc > 1) {
        int64_t ncap = h->cap > min_cap ? h->cap : min_cap;
        KeelListHdr *nh = (KeelListHdr *)keel_alloc(sizeof(KeelListHdr));
        nh->data = (uint8_t *)keel_alloc((size_t)h->elem_size * (size_t)ncap);
        if (h->len > 0) memcpy(nh->data, h->data, (size_t)h->elem_size * (size_t)h->len);
        nh->len = h->len;
        nh->cap = ncap;
        nh->rc = 1;
        nh->elem_size = h->elem_size;
        nh->retain_elem = h->retain_elem;
        nh->release_elem = h->release_elem;
        if (nh->retain_elem) {
            for (int64_t i = 0; i < nh->len; i++)
                nh->retain_elem(nh->data + (size_t)i * (size_t)nh->elem_size);
        }
        keel_list_release(*l);
        l->hdr = nh;
        return;
    }
    if (h->cap < min_cap) {
        int64_t ncap = h->cap * 2;
        if (ncap < min_cap) ncap = min_cap;
        uint8_t *nd = (uint8_t *)keel_alloc((size_t)h->elem_size * (size_t)ncap);
        if (h->len > 0) memcpy(nd, h->data, (size_t)h->elem_size * (size_t)h->len);
        h->data = nd;
        h->cap = ncap;
    }
}

KeelList keel_list_track_elements(KeelList l, KeelListElemFn retain_elem, KeelListElemFn release_elem) {
    l.hdr->retain_elem = retain_elem;
    l.hdr->release_elem = release_elem;
    for (int64_t i = 0; i < l.hdr->len; i++)
        retain_elem(l.hdr->data + (size_t)i * (size_t)l.hdr->elem_size);
    return l;
}

void keel_list_make_unique(KeelList *l) {
    if (l->hdr) list_ensure_unique(l, l->hdr->len);
}

void keel_list_push_slow(KeelList *l, const void *elem) {
    int64_t cur_len = l->hdr ? l->hdr->len : 0;
    list_ensure_unique(l, cur_len + 1);
    KeelListHdr *h = l->hdr;
    memcpy(h->data + (size_t)h->len * (size_t)h->elem_size, elem, (size_t)h->elem_size);
    h->len++;
}

void keel_list_replace_tracked(KeelListHdr *h, void *dst, const void *elem) {
    size_t size = (size_t)h->elem_size;
    _Alignas(max_align_t) unsigned char scratch[64];
    void *old = size <= sizeof(scratch) ? scratch : malloc(size);
    if (!old) keel_trap("out of memory");
    memcpy(old, dst, size);
    memcpy(dst, elem, size);
    h->release_elem(old);
    if (old != scratch) free(old);
}

void keel_list_set_slow(KeelList *l, int64_t idx, const void *elem) {
    int64_t len = l->hdr ? l->hdr->len : 0;
    keel_bounds_check(idx, len);
    list_ensure_unique(l, len);
    KeelListHdr *h = l->hdr;
    void *dst = h->data + (size_t)idx * (size_t)h->elem_size;
    if (h->release_elem) keel_list_replace_tracked(h, dst, elem);
    else memcpy(dst, elem, (size_t)h->elem_size);
}

void *keel_list_get_mut_ptr_slow(KeelList *l, int64_t idx) {
    int64_t len = l->hdr ? l->hdr->len : 0;
    keel_bounds_check(idx, len);
    list_ensure_unique(l, len);
    KeelListHdr *h = l->hdr;
    return h->data + (size_t)idx * (size_t)h->elem_size;
}

void keel_list_pop_slow(KeelList *l, void *out_elem) {
    int64_t len = l->hdr ? l->hdr->len : 0;
    if (len <= 0) keel_trap("pop on empty list");
    list_ensure_unique(l, len);
    KeelListHdr *h = l->hdr;
    h->len--;
    if (out_elem) {
        memcpy(out_elem, h->data + (size_t)h->len * (size_t)h->elem_size, (size_t)h->elem_size);
    } else if (h->release_elem) {
        h->release_elem(h->data + (size_t)h->len * (size_t)h->elem_size);
    }
}

typedef struct {
    uint32_t rc;
    KeelListElemFn release;
    unsigned char data[];
} KeelMapValue;

void *keel_map_value_alloc(size_t size, KeelListElemFn release) {
    KeelMapValue *value = (KeelMapValue *)keel_alloc(sizeof(*value) + size);
    value->rc = 1;
    value->release = release;
    return value->data;
}

static void map_value_retain(int64_t payload) {
    KeelMapValue *value = (KeelMapValue *)((unsigned char *)(intptr_t)payload - offsetof(KeelMapValue, data));
    if (value->rc != UINT32_MAX) value->rc++;
}

static void map_value_release(int64_t payload) {
    KeelMapValue *value = (KeelMapValue *)((unsigned char *)(intptr_t)payload - offsetof(KeelMapValue, data));
    if (value->rc != UINT32_MAX && --value->rc == 0) value->release(value->data);
}

/* Open-addressing FNV-1a HashMap */
static uint64_t fnv1a(KeelStr s) {
    uint64_t h = 14695981039346656037ULL;
    for (int64_t i = 0; i < s.len; i++) {
        h ^= (uint8_t)s.ptr[i];
        h *= 1099511628211ULL;
    }
    return h ? h : 1;
}

KeelMap keel_map_new(int64_t initial_cap) {
    int64_t cap = 16;
    while (cap < initial_cap * 2) cap *= 2;
    KeelMapHdr *h = (KeelMapHdr *)keel_alloc(sizeof(KeelMapHdr));
    h->entries = (KeelMapEntry *)keel_alloc_zero((size_t)cap * sizeof(KeelMapEntry));
    h->len = 0;
    h->used = 0;
    h->cap = cap;
    h->rc = 1;
    h->owns_values = false;
    return (KeelMap){ .hdr = h };
}

KeelMap keel_map_own_values(KeelMap m) {
    m.hdr->owns_values = true;
    return m;
}

void keel_map_release_slow(KeelMapHdr *h) {
    for (int64_t i = 0; i < h->cap; i++)
        if (h->entries[i].state == 1) map_value_release(h->entries[i].val);
}

static KeelMapHdr *map_ensure_unique(KeelMap *m) {
    KeelMapHdr *h = m->hdr;
    if (h->rc == 1) return h;
    KeelMapHdr *copy = (KeelMapHdr *)keel_alloc(sizeof(*copy));
    *copy = *h;
    size_t size = (size_t)h->cap * sizeof(*h->entries);
    copy->entries = (KeelMapEntry *)keel_alloc(size);
    memcpy(copy->entries, h->entries, size);
    copy->rc = 1;
    if (copy->owns_values) {
        for (int64_t i = 0; i < copy->cap; i++)
            if (copy->entries[i].state == 1) map_value_retain(copy->entries[i].val);
    }
    keel_map_release(*m);
    return m->hdr = copy;
}

static void map_rehash(KeelMapHdr *h, int64_t ncap) {
    KeelMapEntry *ne = (KeelMapEntry *)keel_alloc_zero((size_t)ncap * sizeof(KeelMapEntry));
    uint64_t mask = (uint64_t)(ncap - 1);
    for (int64_t i = 0; i < h->cap; i++) {
        if (h->entries[i].state == 1) {
            uint64_t slot = h->entries[i].hash & mask;
            while (ne[slot].state == 1) slot = (slot + 1) & mask;
            ne[slot] = h->entries[i];
        }
    }
    h->entries = ne;
    h->cap = ncap;
    h->used = h->len;
}

int64_t keel_map_len(KeelMap m) {
    return m.hdr ? m.hdr->len : 0;
}

void keel_map_set(KeelMap *m, KeelStr key, int64_t val) {
    if (!m->hdr) *m = keel_map_new(8);
    KeelMapHdr *h = map_ensure_unique(m);
    if ((h->used + 1) * 10 >= h->cap * 7) {
        int64_t ncap = (h->len * 10 >= h->cap * 5) ? h->cap * 2 : h->cap;
        map_rehash(h, ncap);
    }
    uint64_t hash = fnv1a(key);
    uint64_t mask = (uint64_t)(h->cap - 1);
    uint64_t slot = hash & mask;
    int64_t first_tomb = -1;
    for (;;) {
        KeelMapEntry *e = &h->entries[slot];
        if (e->state == 0) {
            uint64_t dst = first_tomb >= 0 ? (uint64_t)first_tomb : slot;
            if (h->entries[dst].state == 0) h->used++;
            h->entries[dst].key = key;
            h->entries[dst].val = val;
            h->entries[dst].hash = hash;
            h->entries[dst].state = 1;
            h->len++;
            return;
        }
        if (e->state == 1 && e->hash == hash && keel_str_eq(e->key, key)) {
            int64_t old = e->val;
            e->val = val;
            if (h->owns_values) map_value_release(old);
            return;
        }
        if (e->state == 2 && first_tomb < 0) first_tomb = (int64_t)slot;
        slot = (slot + 1) & mask;
    }
}

bool keel_map_get(KeelMap m, KeelStr key, int64_t *out_val) {
    if (!m.hdr || m.hdr->len == 0) return false;
    KeelMapHdr *h = m.hdr;
    uint64_t hash = fnv1a(key);
    uint64_t mask = (uint64_t)(h->cap - 1);
    uint64_t slot = hash & mask;
    for (;;) {
        KeelMapEntry *e = &h->entries[slot];
        if (e->state == 0) return false;
        if (e->state == 1 && e->hash == hash && keel_str_eq(e->key, key)) {
            if (out_val) *out_val = e->val;
            return true;
        }
        slot = (slot + 1) & mask;
    }
}

bool keel_map_has(KeelMap m, KeelStr key) {
    return keel_map_get(m, key, NULL);
}

bool keel_map_remove(KeelMap *m, KeelStr key) {
    if (!m->hdr || m->hdr->len == 0) return false;
    KeelMapHdr *h = m->hdr;
    uint64_t hash = fnv1a(key);
    uint64_t mask = (uint64_t)(h->cap - 1);
    uint64_t slot = hash & mask;
    for (;;) {
        KeelMapEntry *e = &h->entries[slot];
        if (e->state == 0) return false;
        if (e->state == 1 && e->hash == hash && keel_str_eq(e->key, key)) {
            h = map_ensure_unique(m);
            int64_t old = h->entries[slot].val;
            h->entries[slot].state = 2;
            h->len--;
            if (h->owns_values) map_value_release(old);
            return true;
        }
        slot = (slot + 1) & mask;
    }
}

KeelList keel_map_keys(KeelMap m) {
    KeelList out = keel_list_new((int32_t)sizeof(KeelStr), m.hdr ? m.hdr->len + 1 : 4);
    if (!m.hdr) return out;
    for (int64_t i = 0; i < m.hdr->cap; i++) {
        if (m.hdr->entries[i].state == 1) {
            KeelStr key = m.hdr->entries[i].key;
            if (m.hdr->rc == UINT32_MAX) key = keel_str_copy(key);
            keel_list_push(&out, &key);
        }
    }
    return out;
}

static inline uint64_t int64_hash(int64_t k) {
    uint64_t x = (uint64_t)k;
    x ^= x >> 30;
    x *= 0xbf58476d1ce4e5b9ULL;
    x ^= x >> 27;
    x *= 0x94d049bb133111ebULL;
    x ^= x >> 31;
    return x;
}

KeelIntMap keel_intmap_new(int64_t initial_cap) {
    int64_t cap = 16;
    while (cap < initial_cap * 2) cap *= 2;
    KeelIntMapHdr *h = (KeelIntMapHdr *)keel_alloc(sizeof(KeelIntMapHdr));
    h->entries = (KeelIntMapEntry *)keel_alloc_zero((size_t)cap * sizeof(KeelIntMapEntry));
    h->len = 0;
    h->used = 0;
    h->cap = cap;
    h->rc = 1;
    h->owns_values = false;
    return (KeelIntMap){ .hdr = h };
}

KeelIntMap keel_intmap_own_values(KeelIntMap m) {
    m.hdr->owns_values = true;
    return m;
}

void keel_intmap_release_slow(KeelIntMapHdr *h) {
    for (int64_t i = 0; i < h->cap; i++)
        if (h->entries[i].state == 1) map_value_release(h->entries[i].val);
}

static KeelIntMapHdr *intmap_ensure_unique(KeelIntMap *m) {
    KeelIntMapHdr *h = m->hdr;
    if (h->rc == 1) return h;
    KeelIntMapHdr *copy = (KeelIntMapHdr *)keel_alloc(sizeof(*copy));
    *copy = *h;
    size_t size = (size_t)h->cap * sizeof(*h->entries);
    copy->entries = (KeelIntMapEntry *)keel_alloc(size);
    memcpy(copy->entries, h->entries, size);
    copy->rc = 1;
    if (copy->owns_values) {
        for (int64_t i = 0; i < copy->cap; i++)
            if (copy->entries[i].state == 1) map_value_retain(copy->entries[i].val);
    }
    keel_intmap_release(*m);
    return m->hdr = copy;
}

static void intmap_rehash(KeelIntMapHdr *h, int64_t ncap) {
    KeelIntMapEntry *ne = (KeelIntMapEntry *)keel_alloc_zero((size_t)ncap * sizeof(KeelIntMapEntry));
    uint64_t mask = (uint64_t)(ncap - 1);
    for (int64_t i = 0; i < h->cap; i++) {
        if (h->entries[i].state == 1) {
            uint64_t slot = int64_hash(h->entries[i].key) & mask;
            while (ne[slot].state == 1) slot = (slot + 1) & mask;
            ne[slot] = h->entries[i];
        }
    }
    h->entries = ne;
    h->cap = ncap;
    h->used = h->len;
}

int64_t keel_intmap_len(KeelIntMap m) {
    return m.hdr ? m.hdr->len : 0;
}

void keel_intmap_set(KeelIntMap *m, int64_t key, int64_t val) {
    if (!m->hdr) *m = keel_intmap_new(8);
    KeelIntMapHdr *h = intmap_ensure_unique(m);
    if ((h->used + 1) * 10 >= h->cap * 7) {
        int64_t ncap = (h->len * 10 >= h->cap * 5) ? h->cap * 2 : h->cap;
        intmap_rehash(h, ncap);
    }
    uint64_t mask = (uint64_t)(h->cap - 1);
    uint64_t slot = int64_hash(key) & mask;
    int64_t first_tomb = -1;
    for (;;) {
        KeelIntMapEntry *e = &h->entries[slot];
        if (e->state == 0) {
            uint64_t dst = first_tomb >= 0 ? (uint64_t)first_tomb : slot;
            if (h->entries[dst].state == 0) h->used++;
            h->entries[dst].key = key;
            h->entries[dst].val = val;
            h->entries[dst].state = 1;
            h->len++;
            return;
        }
        if (e->state == 1 && e->key == key) {
            int64_t old = e->val;
            e->val = val;
            if (h->owns_values) map_value_release(old);
            return;
        }
        if (e->state == 2 && first_tomb < 0) first_tomb = (int64_t)slot;
        slot = (slot + 1) & mask;
    }
}

bool keel_intmap_get(KeelIntMap m, int64_t key, int64_t *out_val) {
    if (!m.hdr || m.hdr->len == 0) return false;
    KeelIntMapHdr *h = m.hdr;
    uint64_t mask = (uint64_t)(h->cap - 1);
    uint64_t slot = int64_hash(key) & mask;
    for (;;) {
        KeelIntMapEntry *e = &h->entries[slot];
        if (e->state == 0) return false;
        if (e->state == 1 && e->key == key) {
            if (out_val) *out_val = e->val;
            return true;
        }
        slot = (slot + 1) & mask;
    }
}

bool keel_intmap_has(KeelIntMap m, int64_t key) {
    return keel_intmap_get(m, key, NULL);
}

bool keel_intmap_remove(KeelIntMap *m, int64_t key) {
    if (!m->hdr || m->hdr->len == 0) return false;
    KeelIntMapHdr *h = m->hdr;
    uint64_t mask = (uint64_t)(h->cap - 1);
    uint64_t slot = int64_hash(key) & mask;
    for (;;) {
        KeelIntMapEntry *e = &h->entries[slot];
        if (e->state == 0) return false;
        if (e->state == 1 && e->key == key) {
            h = intmap_ensure_unique(m);
            int64_t old = h->entries[slot].val;
            h->entries[slot].state = 2;
            h->len--;
            if (h->owns_values) map_value_release(old);
            return true;
        }
        slot = (slot + 1) & mask;
    }
}

KeelList keel_intmap_keys(KeelIntMap m) {
    KeelList out = keel_list_new((int32_t)sizeof(int64_t), m.hdr ? m.hdr->len + 1 : 4);
    if (!m.hdr) return out;
    for (int64_t i = 0; i < m.hdr->cap; i++) {
        if (m.hdr->entries[i].state == 1) {
            keel_list_push(&out, &m.hdr->entries[i].key);
        }
    }
    return out;
}

/* =========================================================================
 * SQLite3 Native Substrate
 * ========================================================================= */

int64_t keel_sql_open(KeelStr path) {
    sqlite3 *db = NULL;
    const char *p = keel_str_to_cstr(path);
    int rc = sqlite3_open_v2(p, &db,
        SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX, NULL);
    if (rc != SQLITE_OK) {
        if (db) sqlite3_close(db);
        return 0;
    }
    sqlite3_busy_timeout(db, 5000);
    sqlite3_exec(db, "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;", NULL, NULL, NULL);
    return (int64_t)(uintptr_t)db;
}


KeelStr keel_sql_last_error(int64_t db) {
    if (!db) return KEEL_STR("database not open");
    const char *e = sqlite3_errmsg((sqlite3 *)(uintptr_t)db);
    return keel_str_from_cstr(e ? e : "unknown sql error");
}

int64_t keel_sql_exec(int64_t db, KeelStr sql) {
    if (!db) return -1;
    const char *s = keel_str_to_cstr(sql);
    int rc = sqlite3_exec((sqlite3 *)(uintptr_t)db, s, NULL, NULL, NULL);
    return rc == SQLITE_OK ? 0 : -1;
}

int64_t keel_sql_prepare(int64_t db, KeelStr sql) {
    if (!db) return 0;
    sqlite3_stmt *stmt = NULL;
    int rc = sqlite3_prepare_v2((sqlite3 *)(uintptr_t)db, sql.ptr, (int)sql.len, &stmt, NULL);
    if (rc != SQLITE_OK) return 0;
    return (int64_t)(uintptr_t)stmt;
}

void keel_sql_bind_int(int64_t stmt, int64_t idx, int64_t val) {
    if (stmt) sqlite3_bind_int64((sqlite3_stmt *)(uintptr_t)stmt, (int)idx, (sqlite3_int64)val);
}

void keel_sql_bind_float(int64_t stmt, int64_t idx, double val) {
    if (stmt) sqlite3_bind_double((sqlite3_stmt *)(uintptr_t)stmt, (int)idx, val);
}

void keel_sql_bind_text(int64_t stmt, int64_t idx, KeelStr val) {
    if (stmt) sqlite3_bind_text((sqlite3_stmt *)(uintptr_t)stmt, (int)idx, val.ptr, (int)val.len, SQLITE_TRANSIENT);
}

void keel_sql_bind_null(int64_t stmt, int64_t idx) {
    if (stmt) sqlite3_bind_null((sqlite3_stmt *)(uintptr_t)stmt, (int)idx);
}

int64_t keel_sql_step(int64_t stmt) {
    if (!stmt) return -1;
    int rc = sqlite3_step((sqlite3_stmt *)(uintptr_t)stmt);
    if (rc == SQLITE_ROW) return 1;
    if (rc == SQLITE_DONE) return 0;
    return -1;
}

int64_t keel_sql_col_count(int64_t stmt) {
    return stmt ? sqlite3_column_count((sqlite3_stmt *)(uintptr_t)stmt) : 0;
}

KeelStr keel_sql_col_name(int64_t stmt, int64_t idx) {
    if (!stmt) return KEEL_STR("");
    const char *n = sqlite3_column_name((sqlite3_stmt *)(uintptr_t)stmt, (int)idx);
    return keel_str_from_cstr(n ? n : "");
}

int64_t keel_sql_col_int(int64_t stmt, int64_t idx) {
    return stmt ? (int64_t)sqlite3_column_int64((sqlite3_stmt *)(uintptr_t)stmt, (int)idx) : 0;
}

double keel_sql_col_float(int64_t stmt, int64_t idx) {
    return stmt ? sqlite3_column_double((sqlite3_stmt *)(uintptr_t)stmt, (int)idx) : 0.0;
}

KeelStr keel_sql_col_text(int64_t stmt, int64_t idx) {
    if (!stmt) return KEEL_STR("");
    const unsigned char *t = sqlite3_column_text((sqlite3_stmt *)(uintptr_t)stmt, (int)idx);
    int n = sqlite3_column_bytes((sqlite3_stmt *)(uintptr_t)stmt, (int)idx);
    if (!t || n <= 0) return KEEL_STR("");
    char *buf = (char *)keel_alloc((size_t)n + 1);
    memcpy(buf, t, (size_t)n);
    buf[n] = '\0';
    return (KeelStr){ .ptr = buf, .len = n };
}

bool keel_sql_col_is_null(int64_t stmt, int64_t idx) {
    return !stmt || sqlite3_column_type((sqlite3_stmt *)(uintptr_t)stmt, (int)idx) == SQLITE_NULL;
}

void keel_sql_finalize(int64_t stmt) {
    if (stmt) sqlite3_finalize((sqlite3_stmt *)(uintptr_t)stmt);
}

int64_t keel_sql_changes(int64_t db) {
    return db ? sqlite3_changes((sqlite3 *)(uintptr_t)db) : 0;
}

/* =========================================================================
 * OS, Filesystem, Process, Clock, Random & IO
 * ========================================================================= */

void keel_rt_init(int argc, char **argv) {
    g_argc = argc;
    g_argv = argv;
    pthread_once(&guard_handler_once, install_guard_handler);
    signal(SIGPIPE, SIG_IGN);
    cur_task();
}

int64_t keel_argc(void) { return (int64_t)g_argc; }

KeelStr keel_argv(int64_t idx) {
    if (idx < 0 || idx >= g_argc) return KEEL_STR("");
    return keel_str_from_cstr(g_argv[idx]);
}

KeelStr keel_env_get(KeelStr name, bool *found) {
    const char *v = getenv(keel_str_to_cstr(name));
    if (!v) {
        if (found) *found = false;
        return KEEL_STR("");
    }
    if (found) *found = true;
    return keel_str_from_cstr(v);
}

void keel_print(KeelStr s) {
    if (s.len > 0) fwrite(s.ptr, 1, (size_t)s.len, stdout);
}

void keel_println(KeelStr s) {
    if (s.len > 0) fwrite(s.ptr, 1, (size_t)s.len, stdout);
    fputc('\n', stdout);
    fflush(stdout);
}

void keel_eprintln(KeelStr s) {
    if (s.len > 0) fwrite(s.ptr, 1, (size_t)s.len, stderr);
    fputc('\n', stderr);
    fflush(stderr);
}

KeelStr keel_fs_read(KeelStr path, bool *ok) {
    const char *p = keel_str_to_cstr(path);
    FILE *f = fopen(p, "rb");
    if (!f) {
        if (ok) *ok = false;
        return KEEL_STR("");
    }
    fseek(f, 0, SEEK_END);
    long sz = ftell(f);
    fseek(f, 0, SEEK_SET);
    if (sz < 0) {
        fclose(f);
        if (ok) *ok = false;
        return KEEL_STR("");
    }
    char *buf = (char *)keel_alloc((size_t)sz + 1);
    size_t n = sz > 0 ? fread(buf, 1, (size_t)sz, f) : 0;
    fclose(f);
    buf[n] = '\0';
    if (ok) *ok = true;
    return (KeelStr){ .ptr = buf, .len = (int64_t)n };
}

bool keel_fs_write(KeelStr path, KeelStr content) {
    const char *p = keel_str_to_cstr(path);
    FILE *f = fopen(p, "wb");
    if (!f) return false;
    if (content.len > 0) {
        size_t w = fwrite(content.ptr, 1, (size_t)content.len, f);
        if ((int64_t)w != content.len) {
            fclose(f);
            return false;
        }
    }
    fclose(f);
    return true;
}

static inline int keel_fd_fullsync(int fd) {
#ifdef __APPLE__
    int rc = fcntl(fd, F_FULLFSYNC);
    if (rc == -1 && (errno == ENOTSUP || errno == ENOTTY || errno == EINVAL)) {
        rc = fsync(fd);
    }
    return rc;
#else
    return fsync(fd);
#endif
}

bool keel_fs_write_sync(KeelStr path, KeelStr content) {
    const char *p = keel_str_to_cstr(path);
    size_t plen = strlen(p);
    char *tmp = (char *)malloc(plen + 16);
    if (!tmp) return false;
    memcpy(tmp, p, plen);
    memcpy(tmp + plen, ".keel_tmp", 10);

    int fd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        free(tmp);
        return false;
    }
    int64_t off = 0;
    while (off < content.len) {
        ssize_t n = write(fd, content.ptr + off, (size_t)(content.len - off));
        if (n > 0) {
            off += (int64_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            close(fd);
            unlink(tmp);
            free(tmp);
            return false;
        }
    }
    int rc = keel_fd_fullsync(fd);
    if (close(fd) != 0) rc = -1;
    if (rc != 0) {
        unlink(tmp);
        free(tmp);
        return false;
    }
    if (rename(tmp, p) != 0) {
        unlink(tmp);
        free(tmp);
        return false;
    }
    free(tmp);

    /* Sync parent directory so the renamed entry is durable across power loss */
    const char *slash = strrchr(p, '/');
    char *dir = NULL;
    const char *dir_path = ".";
    if (slash) {
        if (slash == p) {
            dir_path = "/";
        } else {
            size_t dlen = (size_t)(slash - p);
            dir = (char *)malloc(dlen + 1);
            if (!dir) return false;
            memcpy(dir, p, dlen);
            dir[dlen] = '\0';
            dir_path = dir;
        }
    }
    int dfd = open(dir_path, O_RDONLY);
    if (dir) free(dir);
    if (dfd < 0) return false;
    int drc = keel_fd_fullsync(dfd);
    if (close(dfd) != 0) drc = -1;
    return drc == 0;
}

int64_t keel_fs_open_ro(KeelStr path) {
    return (int64_t)open(keel_str_to_cstr(path), O_RDONLY);
}

int64_t keel_fs_open_wo(KeelStr path) {
    return (int64_t)open(keel_str_to_cstr(path), O_WRONLY | O_CREAT | O_TRUNC, 0644);
}

KeelStr keel_fs_read_fd(int64_t fd, int64_t max_bytes) {
    if (fd < 0 || max_bytes <= 0) return KEEL_STR("");
    char *buf = (char *)keel_alloc((size_t)max_bytes + 1);
    int64_t got = 0;
    while (got < max_bytes) {
        ssize_t n = read((int)fd, buf + got, (size_t)(max_bytes - got));
        if (n > 0) {
            got += (int64_t)n;
        } else if (n == 0) {
            break;
        } else if (errno == EINTR) {
            continue;
        } else {
            break;
        }
    }
    buf[got] = '\0';
    return (KeelStr){ .ptr = buf, .len = got };
}

bool keel_fs_write_fd(int64_t fd, KeelStr data) {
    if (fd < 0) return false;
    int64_t off = 0;
    while (off < data.len) {
        ssize_t n = write((int)fd, data.ptr + off, (size_t)(data.len - off));
        if (n > 0) {
            off += (int64_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            return false;
        }
    }
    return true;
}

void keel_fs_close_fd(int64_t fd) {
    if (fd >= 0) close((int)fd);
}

bool keel_fs_exists(KeelStr path) {
    struct stat st;
    return stat(keel_str_to_cstr(path), &st) == 0;
}

bool keel_fs_is_dir(KeelStr path) {
    struct stat st;
    if (stat(keel_str_to_cstr(path), &st) != 0) return false;
    return S_ISDIR(st.st_mode);
}

int64_t keel_fs_size(KeelStr path) {
    struct stat st;
    if (stat(keel_str_to_cstr(path), &st) != 0) return -1;
    return (int64_t)st.st_size;
}

bool keel_fs_mkdir_all(KeelStr path) {
    char *p = (char *)keel_str_to_cstr(path);
    size_t n = strlen(p);
    for (size_t i = 1; i <= n; i++) {
        if (p[i] == '/' || p[i] == '\0') {
            char saved = p[i];
            p[i] = '\0';
            if (p[0] != '\0') mkdir(p, 0755);
            p[i] = saved;
        }
    }
    return keel_fs_exists(path);
}

KeelList keel_fs_list_dir(KeelStr path, bool *ok) {
    KeelList out = keel_list_new((int32_t)sizeof(KeelStr), 16);
    DIR *d = opendir(keel_str_to_cstr(path));
    if (!d) {
        if (ok) *ok = false;
        return out;
    }
    struct dirent *ent;
    while ((ent = readdir(d)) != NULL) {
        if (strcmp(ent->d_name, ".") == 0 || strcmp(ent->d_name, "..") == 0) continue;
        KeelStr name = keel_str_from_cstr(ent->d_name);
        keel_list_push(&out, &name);
    }
    closedir(d);
    if (ok) *ok = true;
    return out;
}

bool keel_fs_remove(KeelStr path) {
    return remove(keel_str_to_cstr(path)) == 0;
}

static KeelStr read_all_fd(int fd) {
    KeelBuf *b = keel_buf_new(256);
    char tmp[4096];
    for (;;) {
        ssize_t n = read(fd, tmp, sizeof(tmp));
        if (n > 0) {
            keel_buf_push_str(b, (KeelStr){ .ptr = tmp, .len = n });
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            break;
        }
    }
    return keel_buf_finish(b);
}

KeelProcResult keel_proc_run(KeelStr cmd) {
    KeelProcResult res = { .exit_code = -1, .stdout_str = KEEL_STR(""), .stderr_str = KEEL_STR("") };
    int out_pipe[2], err_pipe[2];
    if (pipe(out_pipe) < 0) return res;
    if (pipe(err_pipe) < 0) { close(out_pipe[0]); close(out_pipe[1]); return res; }

    const char *cstr = keel_str_to_cstr(cmd);
    pid_t pid = fork();
    if (pid < 0) {
        close(out_pipe[0]); close(out_pipe[1]);
        close(err_pipe[0]); close(err_pipe[1]);
        return res;
    }
    if (pid == 0) {
        dup2(out_pipe[1], STDOUT_FILENO);
        dup2(err_pipe[1], STDERR_FILENO);
        close(out_pipe[0]); close(out_pipe[1]);
        close(err_pipe[0]); close(err_pipe[1]);
        execl("/bin/sh", "sh", "-c", cstr, (char *)NULL);
        _exit(127);
    }
    close(out_pipe[1]);
    close(err_pipe[1]);
    res.stdout_str = read_all_fd(out_pipe[0]);
    res.stderr_str = read_all_fd(err_pipe[0]);
    close(out_pipe[0]);
    close(err_pipe[0]);
    int status = 0;
    waitpid(pid, &status, 0);
    if (WIFEXITED(status)) res.exit_code = WEXITSTATUS(status);
    else if (WIFSIGNALED(status)) res.exit_code = 128 + WTERMSIG(status);
    return res;
}

int64_t keel_clock_wall_ms(void) {
    struct timeval tv;
    gettimeofday(&tv, NULL);
    return (int64_t)tv.tv_sec * 1000LL + (int64_t)(tv.tv_usec / 1000);
}

int64_t keel_clock_mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
}

void keel_sleep_ms(int64_t ms) {
    if (ms <= 0) {
        if (tls_sched) {
            sched_yield_current();
        } else {
            sched_yield();
        }
        return;
    }
    if (tls_sched) {
        sched_add_timer(tls_sched, tls_sched->current, keel_clock_mono_ns() + ms * 1000000LL);
        sched_yield_current();
        return;
    }
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000LL;
    nanosleep(&ts, NULL);
}

KeelStr keel_rand_hex(int64_t num_bytes) {
    if (num_bytes <= 0) return KEEL_STR("");
    static const char hex[] = "0123456789abcdef";
    uint8_t *raw = (uint8_t *)keel_alloc((size_t)num_bytes);
    arc4random_buf(raw, (size_t)num_bytes);
    char *out = (char *)keel_alloc((size_t)num_bytes * 2 + 1);
    for (int64_t i = 0; i < num_bytes; i++) {
        out[i * 2] = hex[(raw[i] >> 4) & 0xF];
        out[i * 2 + 1] = hex[raw[i] & 0xF];
    }
    out[num_bytes * 2] = '\0';
    return (KeelStr){ .ptr = out, .len = num_bytes * 2 };
}

uint64_t keel_rand_u64(void) {
    uint64_t v = 0;
    arc4random_buf(&v, sizeof(v));
    return v;
}

int64_t keel_cpu_count(void) {
    long n = sysconf(_SC_NPROCESSORS_ONLN);
    return n > 0 ? (int64_t)n : 1;
}

int64_t keel_rss_bytes(void) {
    struct mach_task_basic_info info;
    mach_msg_type_number_t count = MACH_TASK_BASIC_INFO_COUNT;
    if (task_info(mach_task_self(), MACH_TASK_BASIC_INFO,
                  (task_info_t)&info, &count) == KERN_SUCCESS) {
        return (int64_t)info.resident_size;
    }
    return 0;
}

static void net_serve_fn_bridge(int fd, void *ctx) {
    KeelClosure *cl = (KeelClosure *)ctx;
    if (cl && cl->fn) {
        KeelNetConnFn fn = (KeelNetConnFn)cl->fn;
        fn(cl->env, (int64_t)fd);
    }
}

int64_t keel_net_serve_fn(KeelStr host, int64_t port, int64_t workers, KeelClosure handler) {
    KeelClosure cl = handler;
    return keel_net_serve(host, port, workers, net_serve_fn_bridge, (void *)&cl);
}

KeelStr keel_env_get_or(KeelStr name, KeelStr fallback) {
    bool found = false;
    KeelStr v = keel_env_get(name, &found);
    return found ? v : fallback;
}

void keel_exit(int64_t code) {
    exit((int)code);
}

KeelStr keel_fs_read_or_empty(KeelStr path) {
    bool ok = false;
    return keel_fs_read(path, &ok);
}

KeelList keel_fs_list_dir_simple(KeelStr path) {
    bool ok = false;
    return keel_fs_list_dir(path, &ok);
}

static _Thread_local KeelStr tls_last_proc_stderr = { "", 0 };

int64_t keel_proc_exec(KeelStr cmd) {
    KeelProcResult r = keel_proc_run(cmd);
    tls_last_proc_stderr = r.stderr_str;
    return r.exit_code;
}

int64_t keel_proc_passthrough(KeelStr cmd) {
    char *c_cmd = (char *)malloc((size_t)cmd.len + 1);
    if (!c_cmd) return 1;
    if (cmd.len > 0) memcpy(c_cmd, cmd.ptr, (size_t)cmd.len);
    c_cmd[cmd.len] = '\0';
    fflush(stdout);
    fflush(stderr);
    int st = system(c_cmd);
    free(c_cmd);
    if (st == -1) return 1;
    if (WIFEXITED(st)) return (int64_t)WEXITSTATUS(st);
    return 1;
}

KeelStr keel_proc_capture(KeelStr cmd) {
    KeelProcResult r = keel_proc_run(cmd);
    tls_last_proc_stderr = r.stderr_str;
    return r.stdout_str;
}

KeelStr keel_proc_last_stderr(void) {
    return tls_last_proc_stderr;
}

int64_t keel_worker_id(void) {
    return tls_worker_id;
}

void keel_arena_reset_current(void) {
    KeelTask *t = cur_task();
    keel_arena_reset(&t->arena);
}

void keel_arena_set_limit(int64_t max_bytes) {
    KeelTask *t = cur_task();
    t->arena.max_bytes = max_bytes > 0 ? (size_t)max_bytes : 0;
}

void keel_arena_save(void) {
    KeelArena *a = &cur_task()->arena;
    if (a->mark_depth >= KEEL_ARENA_MAX_MARKS) {
        keel_trap("arena mark stack overflow");
    }
    KeelArenaMark *m = &a->marks[a->mark_depth++];
    m->slab = a->cur;
    m->used = a->cur ? a->cur->used : 0;
    m->total_allocated = a->total_allocated;
}

// Share one reusable request slab per worker across keep-alive connections.
static void release_scratch_slab(KeelSlab *s) {
    if (tls_sched && s->cap > KEEL_INITIAL_SLAB_SIZE && s->cap <= KEEL_MAX_SLAB_SIZE &&
        (!tls_scratch_slab || s->cap > tls_scratch_slab->cap)) {
        free(tls_scratch_slab);
        tls_scratch_slab = s;
    } else {
        slab_release(s);
    }
}

void keel_arena_restore(void) {
    KeelArena *a = &cur_task()->arena;
    if (a->mark_depth <= 0) return;
    KeelArenaMark m = a->marks[--a->mark_depth];
    if (!m.slab) {
        KeelSlab *s = a->head;
        while (s) {
            KeelSlab *next = s->next;
            release_scratch_slab(s);
            s = next;
        }
        a->head = NULL;
        a->cur = NULL;
        a->total_allocated = 0;
        return;
    }
    KeelSlab *s = m.slab->next;
    while (s) {
        KeelSlab *next = s->next;
        release_scratch_slab(s);
        s = next;
    }
    m.slab->next = NULL;
    m.slab->used = m.used;
    a->cur = m.slab;
    a->total_allocated = m.total_allocated;
}

int64_t keel_arena_used(void) {
    return (int64_t)cur_task()->arena.total_allocated;
}

bool keel_fs_append(KeelStr path, KeelStr data) {
    const char *p = keel_str_to_cstr(path);
    FILE *f = fopen(p, "ab");
    if (!f) return false;
    if (data.len > 0) {
        size_t w = fwrite(data.ptr, 1, (size_t)data.len, f);
        if ((int64_t)w != data.len) {
            fclose(f);
            return false;
        }
    }
    fflush(f);
    fclose(f);
    return true;
}

static _Thread_local time_t tls_http_date_sec = 0;
static _Thread_local char   tls_http_date_buf[64];
static _Thread_local int64_t tls_http_date_len = 0;

KeelStr keel_http_date(void) {
    time_t now = time(NULL);
    if (now != tls_http_date_sec || tls_http_date_len == 0) {
        struct tm gmt;
        gmtime_r(&now, &gmt);
        size_t n = strftime(tls_http_date_buf, sizeof(tls_http_date_buf),
                            "%a, %d %b %Y %H:%M:%S GMT", &gmt);
        tls_http_date_sec = now;
        tls_http_date_len = (int64_t)n;
    }
    return (KeelStr){ .ptr = tls_http_date_buf, .len = tls_http_date_len };
}

KeelStr keel_time_iso8601_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    struct tm gmt;
    gmtime_r(&ts.tv_sec, &gmt);
    char buf[40];
    int n = snprintf(buf, sizeof(buf), "%04d-%02d-%02dT%02d:%02d:%02d.%06ldZ",
                     gmt.tm_year + 1900, gmt.tm_mon + 1, gmt.tm_mday,
                     gmt.tm_hour, gmt.tm_min, gmt.tm_sec, ts.tv_nsec / 1000L);
    return keel_str_copy((KeelStr){ .ptr = buf, .len = n });
}

static _Thread_local uint64_t tls_rng_state = 0;

int64_t keel_fast_rand_range(int64_t lo, int64_t hi) {
    if (hi <= lo) return lo;
    uint64_t x = tls_rng_state;
    if (x == 0) {
        x = keel_rand_u64() ^ ((uint64_t)(uintptr_t)&tls_rng_state * 0x9e3779b97f4a7c15ULL);
        if (x == 0) x = 0xdeadbeefcafebabeULL;
    }
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    tls_rng_state = x;
    uint64_t r = x * 0x2545F4914F6CDD1DULL;
    uint64_t span = (uint64_t)(hi - lo) + 1ULL;
    return lo + (int64_t)(r % span);
}

int64_t keel_sql_open_worker(KeelStr path) {
    sqlite3 *db = NULL;
    const char *p = keel_str_to_cstr(path);
    int rc = sqlite3_open_v2(p, &db,
        SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_NOMUTEX, NULL);
    if (rc != SQLITE_OK) {
        if (db) sqlite3_close(db);
        return 0;
    }
    sqlite3_busy_timeout(db, 5000);
    sqlite3_exec(db,
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000; PRAGMA mmap_size=67108864;",
        NULL, NULL, NULL);
    return (int64_t)(uintptr_t)db;
}

typedef struct {
    int64_t db;
    const char *sql_ptr;
    int64_t sql_len;
    sqlite3_stmt *stmt;
} KeelStmtCacheEntry;

#define KEEL_STMT_CACHE_SIZE 32
static _Thread_local KeelStmtCacheEntry tls_stmt_cache[KEEL_STMT_CACHE_SIZE];
static _Thread_local int tls_stmt_cache_next = 0;

void keel_sql_close(int64_t db) {
    if (!db) return;
    for (int i = 0; i < KEEL_STMT_CACHE_SIZE; i++) {
        KeelStmtCacheEntry *e = &tls_stmt_cache[i];
        if (e->db == db) {
            sqlite3_finalize(e->stmt);
            free((void *)e->sql_ptr);
            *e = (KeelStmtCacheEntry){0};
        }
    }
    sqlite3_close_v2((sqlite3 *)(uintptr_t)db);
}

int64_t keel_sql_prepare_cached(int64_t db, KeelStr sql) {
    if (!db) return 0;
    sqlite3_stmt *stmt = NULL;
    for (int i = 0; i < KEEL_STMT_CACHE_SIZE; i++) {
        KeelStmtCacheEntry *e = &tls_stmt_cache[i];
        if (e->stmt && e->db == db && e->sql_len == sql.len &&
            (e->sql_ptr == sql.ptr || memcmp(e->sql_ptr, sql.ptr, (size_t)sql.len) == 0)) {
            stmt = e->stmt;
            sqlite3_reset(stmt);
            sqlite3_clear_bindings(stmt);
            break;
        }
    }
    if (!stmt) {
        int rc = sqlite3_prepare_v2((sqlite3 *)(uintptr_t)db, sql.ptr, (int)sql.len, &stmt, NULL);
        if (rc != SQLITE_OK || !stmt) return 0;
        int slot = tls_stmt_cache_next;
        tls_stmt_cache_next = (tls_stmt_cache_next + 1) % KEEL_STMT_CACHE_SIZE;
        if (tls_stmt_cache[slot].stmt) {
            sqlite3_finalize(tls_stmt_cache[slot].stmt);
            free((void *)tls_stmt_cache[slot].sql_ptr);
        }
        char *sql_dup = (char *)malloc((size_t)sql.len + 1);
        memcpy(sql_dup, sql.ptr, (size_t)sql.len);
        sql_dup[sql.len] = '\0';
        tls_stmt_cache[slot].db = db;
        tls_stmt_cache[slot].sql_ptr = sql_dup;
        tls_stmt_cache[slot].sql_len = sql.len;
        tls_stmt_cache[slot].stmt = stmt;
    }
    return (int64_t)(uintptr_t)stmt;
}

void keel_sql_reset(int64_t stmt) {
    if (stmt) sqlite3_reset((sqlite3_stmt *)(uintptr_t)stmt);
}

static _Thread_local char    tls_db_path[512];

int64_t keel_sql_thread_db(KeelStr path) {
    size_t n = (size_t)path.len < sizeof(tls_db_path) - 1 ? (size_t)path.len : sizeof(tls_db_path) - 1;
    if (tls_db_handle != 0 && tls_db_path[n] == '\0' && memcmp(tls_db_path, path.ptr, n) == 0) {
        return tls_db_handle;
    }
    if (tls_db_handle != 0) {
        keel_sql_close(tls_db_handle);
        tls_db_handle = 0;
    }
    int64_t h = keel_sql_open_worker(path);
    if (h != 0) {
        memcpy(tls_db_path, path.ptr, n);
        tls_db_path[n] = '\0';
        tls_db_handle = h;
    }
    return h;
}

/* Process-local SQLite WAL write mutex eliminates 100ms SQLITE_BUSY backoff sleeps */
static pthread_mutex_t g_sql_write_mu = PTHREAD_MUTEX_INITIALIZER;

int64_t keel_sql_tx_begin(int64_t db) {
    if (!db) return -1;
    pthread_mutex_lock(&g_sql_write_mu);
    int rc = sqlite3_exec((sqlite3 *)(uintptr_t)db, "BEGIN IMMEDIATE", NULL, NULL, NULL);
    if (rc != SQLITE_OK) {
        pthread_mutex_unlock(&g_sql_write_mu);
        return (int64_t)rc;
    }
    return 0;
}

int64_t keel_sql_tx_commit(int64_t db) {
    int rc = db ? sqlite3_exec((sqlite3 *)(uintptr_t)db, "COMMIT", NULL, NULL, NULL) : -1;
    pthread_mutex_unlock(&g_sql_write_mu);
    return (int64_t)rc;
}

void keel_sql_tx_rollback(int64_t db) {
    if (db) {
        sqlite3_exec((sqlite3 *)(uintptr_t)db, "ROLLBACK", NULL, NULL, NULL);
    }
    pthread_mutex_unlock(&g_sql_write_mu);
}

KeelStr keel_sql_col_text_fast(int64_t stmt, int64_t idx) {
    if (!stmt) return KEEL_STR("");
    sqlite3_stmt *s = (sqlite3_stmt *)(uintptr_t)stmt;
    int t = sqlite3_column_type(s, (int)idx);
    if (t != SQLITE_TEXT && t != SQLITE_BLOB) {
        return KEEL_STR("");
    }
    const unsigned char *txt = sqlite3_column_text(s, (int)idx);
    int n = sqlite3_column_bytes(s, (int)idx);
    if (!txt || n <= 0) return KEEL_STR("");
    char *copy = (char *)keel_alloc((size_t)n + 1);
    memcpy(copy, txt, (size_t)n);
    copy[n] = '\0';
    return (KeelStr){ .ptr = copy, .len = (int64_t)n };
}

/* =========================================================================
 * Thread-Safe Synchronization & Persistent Shared Collections (std.sync)
 * ========================================================================= */

int64_t keel_mutex_new(void) {
    pthread_mutex_t *m = (pthread_mutex_t *)malloc(sizeof(pthread_mutex_t));
    if (!m) keel_trap("out of memory");
    pthread_mutex_init(m, NULL);
    return (int64_t)(uintptr_t)m;
}

static inline void task_track_lock(int64_t h, uint8_t kind) {
    KeelTask *t = cur_task();
    if (t->held_lock_count < KEEL_MAX_HELD_LOCKS) {
        t->held_locks[t->held_lock_count].handle = h;
        t->held_locks[t->held_lock_count].kind = kind;
        t->held_lock_count++;
    }
}

static inline void task_untrack_lock(int64_t h, uint8_t kind) {
    KeelTask *t = cur_task();
    for (int32_t i = t->held_lock_count - 1; i >= 0; i--) {
        if (t->held_locks[i].handle == h && t->held_locks[i].kind == kind) {
            t->held_lock_count--;
            if (i < t->held_lock_count) {
                memmove(&t->held_locks[i], &t->held_locks[i + 1], (size_t)(t->held_lock_count - i) * sizeof(t->held_locks[0]));
            }
            return;
        }
    }
}

struct KeelProtect {
    union {
        pthread_mutex_t mutex;
        pthread_rwlock_t rwlock;
    } lock;
    bool rw;
    void (*drop)(void *);
    _Alignas(max_align_t) unsigned char data[];
};

static void protect_drop(void *raw) {
    KeelProtect *p = raw;
    if (p->rw) pthread_rwlock_destroy(&p->lock.rwlock);
    else pthread_mutex_destroy(&p->lock.mutex);
    p->drop(p->data);
}

KeelProtect *keel_protect_new(bool rw, size_t size, void (*drop)(void *)) {
    if (size > SIZE_MAX - sizeof(KeelProtect)) abort();
    KeelProtect *p = keel_shared_alloc_drop(sizeof(*p) + size, protect_drop);
    p->rw = rw;
    p->drop = drop;
    int rc = rw ? pthread_rwlock_init(&p->lock.rwlock, NULL) : pthread_mutex_init(&p->lock.mutex, NULL);
    if (rc) abort();
    return p;
}

void *keel_protect_value(KeelProtect *p) { return p->data; }

KeelProtect *keel_protect_lock(KeelProtect *p, bool write) {
    if (cur_task()->held_lock_count == KEEL_MAX_HELD_LOCKS) keel_trap("too many held locks");
    int rc = p->rw ? (write ? pthread_rwlock_wrlock(&p->lock.rwlock) : pthread_rwlock_rdlock(&p->lock.rwlock)) : pthread_mutex_lock(&p->lock.mutex);
    if (rc) keel_trap("lock acquisition failed");
    keel_shared_retain(p);
    task_track_lock((int64_t)(uintptr_t)p, 2);
    return p;
}

void keel_protect_unlock(KeelProtect *p) {
    if (!p) return;
    task_untrack_lock((int64_t)(uintptr_t)p, 2);
    if (p->rw) pthread_rwlock_unlock(&p->lock.rwlock);
    else pthread_mutex_unlock(&p->lock.mutex);
    keel_shared_release(p);
}

void keel_mutex_lock(int64_t h) {
    if (h) {
        pthread_mutex_lock((pthread_mutex_t *)(uintptr_t)h);
        task_track_lock(h, 0);
    }
}

void keel_mutex_unlock(int64_t h) {
    if (h) {
        task_untrack_lock(h, 0);
        pthread_mutex_unlock((pthread_mutex_t *)(uintptr_t)h);
    }
}

int64_t keel_rwlock_new(void) {
    pthread_rwlock_t *rw = (pthread_rwlock_t *)malloc(sizeof(pthread_rwlock_t));
    if (!rw) keel_trap("out of memory");
    pthread_rwlock_init(rw, NULL);
    return (int64_t)(uintptr_t)rw;
}

void keel_rwlock_rlock(int64_t h) {
    if (h) {
        pthread_rwlock_rdlock((pthread_rwlock_t *)(uintptr_t)h);
        task_track_lock(h, 1);
    }
}

void keel_rwlock_runlock(int64_t h) {
    if (h) {
        task_untrack_lock(h, 1);
        pthread_rwlock_unlock((pthread_rwlock_t *)(uintptr_t)h);
    }
}

void keel_rwlock_wlock(int64_t h) {
    if (h) {
        pthread_rwlock_wrlock((pthread_rwlock_t *)(uintptr_t)h);
        task_track_lock(h, 1);
    }
}

void keel_rwlock_wunlock(int64_t h) {
    if (h) {
        task_untrack_lock(h, 1);
        pthread_rwlock_unlock((pthread_rwlock_t *)(uintptr_t)h);
    }
}

int64_t keel_atomic_new(int64_t init) {
    int64_t *a = (int64_t *)malloc(sizeof(int64_t));
    if (!a) keel_trap("out of memory");
    __atomic_store_n(a, init, __ATOMIC_RELAXED);
    return (int64_t)(uintptr_t)a;
}

int64_t keel_intvec_track(int64_t h, void (*drop_elem)(int64_t)) {
    ((KeelIntVec *)(uintptr_t)h)->drop_elem = drop_elem;
    return h;
}

int64_t keel_intvec_new(void) {
    KeelIntVec *v = (KeelIntVec *)calloc(1, sizeof(KeelIntVec));
    if (!v) keel_trap("out of memory");
    return (int64_t)(uintptr_t)v;
}

int64_t keel_intvec_new_cap(int64_t cap) {
    KeelIntVec *v = (KeelIntVec *)calloc(1, sizeof(KeelIntVec));
    if (!v) keel_trap("out of memory");
    if (cap > 0) {
        v->data = (int64_t *)malloc((size_t)cap * sizeof(int64_t));
        if (!v->data) keel_trap("out of memory");
        v->cap = cap;
    }
    return (int64_t)(uintptr_t)v;
}

int64_t keel_intvec_filled(int64_t count, int64_t val) {
    KeelIntVec *v = (KeelIntVec *)calloc(1, sizeof(KeelIntVec));
    if (!v) keel_trap("out of memory");
    if (count > 0) {
        if (val == 0) {
            v->data = (int64_t *)calloc((size_t)count, sizeof(int64_t));
            if (!v->data) keel_trap("out of memory");
        } else {
            v->data = (int64_t *)malloc((size_t)count * sizeof(int64_t));
            if (!v->data) keel_trap("out of memory");
            for (int64_t i = 0; i < count; i++) v->data[i] = val;
        }
        v->len = count;
        v->cap = count;
    }
    return (int64_t)(uintptr_t)v;
}

void keel_intvec_push_slow(KeelIntVec *v, int64_t val) {
    int64_t ncap = v->cap ? v->cap * 2 : 8;
    int64_t *nd = (int64_t *)realloc(v->data, (size_t)ncap * sizeof(int64_t));
    if (!nd) {
        if (v->drop_elem) v->drop_elem(val);
        keel_trap("out of memory");
    }
    v->data = nd;
    v->cap = ncap;
    v->data[v->len++] = val;
}

void keel_intvec_remove_swap(int64_t h, int64_t idx) {
    if (!h) return;
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    keel_bounds_check(idx, v->len);
    int64_t old = v->data[idx];
    v->len--;
    if (idx < v->len) v->data[idx] = v->data[v->len];
    if (v->drop_elem) v->drop_elem(old);
}

void keel_intvec_clear(int64_t h) {
    if (!h) return;
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    if (v->drop_elem && v->len) {
        KeelIntVec old = *v;
        *v = (KeelIntVec){ .drop_elem = old.drop_elem };
        KeelCleanupStack *s = keel_dispose_begin();
        for (int64_t i = 0; i < old.len; i++) old.drop_elem(old.data[i]);
        free(old.data);
        keel_dispose_end(s);
    } else {
        v->len = 0;
    }
}

void keel_intvec_free(int64_t h) {
    if (!h) return;
    KeelIntVec *v = (KeelIntVec *)(uintptr_t)h;
    KeelCleanupStack *s = v->drop_elem ? keel_dispose_begin() : NULL;
    keel_intvec_clear(h);
    free(v->data);
    free(v);
    if (s) keel_dispose_end(s);
}

static KeelOwnedStr owned_str_dup(KeelStr s) {
    char *p = (char *)malloc((size_t)s.len + 1);
    if (!p) keel_trap("out of memory");
    if (s.len > 0) memcpy(p, s.ptr, (size_t)s.len);
    p[s.len] = '\0';
    return (KeelOwnedStr){ .ptr = p, .len = s.len };
}

int64_t keel_strvec_new(void) {
    KeelStrVec *v = (KeelStrVec *)calloc(1, sizeof(KeelStrVec));
    if (!v) keel_trap("out of memory");
    return (int64_t)(uintptr_t)v;
}

int64_t keel_strvec_new_cap(int64_t cap) {
    KeelStrVec *v = (KeelStrVec *)calloc(1, sizeof(KeelStrVec));
    if (!v) keel_trap("out of memory");
    if (cap > 0) {
        v->data = (KeelOwnedStr *)calloc((size_t)cap, sizeof(KeelOwnedStr));
        if (!v->data) keel_trap("out of memory");
        v->cap = cap;
    }
    return (int64_t)(uintptr_t)v;
}

int64_t keel_strvec_filled(int64_t count, KeelStr val) {
    KeelStrVec *v = (KeelStrVec *)calloc(1, sizeof(KeelStrVec));
    if (!v) keel_trap("out of memory");
    if (count > 0) {
        v->data = (KeelOwnedStr *)calloc((size_t)count, sizeof(KeelOwnedStr));
        if (!v->data) keel_trap("out of memory");
        if (val.len > 0) {
            for (int64_t i = 0; i < count; i++) v->data[i] = owned_str_dup(val);
        }
        v->len = count;
        v->cap = count;
    }
    return (int64_t)(uintptr_t)v;
}

void keel_strvec_push(int64_t h, KeelStr val) {
    if (!h) return;
    KeelStrVec *v = (KeelStrVec *)(uintptr_t)h;
    if (v->len >= v->cap) {
        int64_t ncap = v->cap ? v->cap * 2 : 8;
        KeelOwnedStr *nd = (KeelOwnedStr *)realloc(v->data, (size_t)ncap * sizeof(KeelOwnedStr));
        if (!nd) keel_trap("out of memory");
        v->data = nd;
        v->cap = ncap;
    }
    v->data[v->len++] = owned_str_dup(val);
}

KeelStr keel_strvec_get_copy(int64_t h, int64_t idx) {
    if (!h) return KEEL_STR("");
    KeelStrVec *v = (KeelStrVec *)(uintptr_t)h;
    keel_bounds_check(idx, v->len);
    KeelOwnedStr s = v->data[idx];
    return keel_str_copy((KeelStr){ .ptr = s.ptr ? s.ptr : "", .len = s.len });
}

void keel_strvec_set(int64_t h, int64_t idx, KeelStr val) {
    if (!h) return;
    KeelStrVec *v = (KeelStrVec *)(uintptr_t)h;
    keel_bounds_check(idx, v->len);
    KeelOwnedStr copy = owned_str_dup(val);
    free(v->data[idx].ptr);
    v->data[idx] = copy;
}

void keel_strvec_remove_swap(int64_t h, int64_t idx) {
    if (!h) return;
    KeelStrVec *v = (KeelStrVec *)(uintptr_t)h;
    keel_bounds_check(idx, v->len);
    free(v->data[idx].ptr);
    v->len--;
    if (idx < v->len) v->data[idx] = v->data[v->len];
}

void keel_strvec_clear(int64_t h) {
    if (!h) return;
    KeelStrVec *v = (KeelStrVec *)(uintptr_t)h;
    for (int64_t i = 0; i < v->len; i++) free(v->data[i].ptr);
    v->len = 0;
}

void keel_strvec_free(int64_t h) {
    if (!h) return;
    KeelStrVec *v = (KeelStrVec *)(uintptr_t)h;
    for (int64_t i = 0; i < v->len; i++) free(v->data[i].ptr);
    free(v->data);
    free(v);
}

typedef struct {
    char *key_ptr;
    int64_t key_len;
    int64_t val;
    uint64_t hash;
    uint8_t state; /* 0 = empty, 1 = occupied, 2 = tombstone */
} KeelStrMapEntry;

typedef struct {
    KeelStrMapEntry *entries;
    int64_t len;
    int64_t used;
    int64_t cap;
    void (*drop_elem)(int64_t);
} KeelStrMap;

static void strmap_rehash(KeelStrMap *m, int64_t ncap) {
    KeelStrMapEntry *ne = (KeelStrMapEntry *)calloc((size_t)ncap, sizeof(KeelStrMapEntry));
    if (!ne) keel_trap("out of memory");
    uint64_t mask = (uint64_t)(ncap - 1);
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->entries[i].state == 1) {
            uint64_t slot = m->entries[i].hash & mask;
            while (ne[slot].state == 1) slot = (slot + 1) & mask;
            ne[slot] = m->entries[i];
        }
    }
    free(m->entries);
    m->entries = ne;
    m->cap = ncap;
    m->used = m->len;
}

int64_t keel_strmap_track(int64_t h, void (*drop_elem)(int64_t)) {
    ((KeelStrMap *)(uintptr_t)h)->drop_elem = drop_elem;
    return h;
}

int64_t keel_strmap_new(void) {
    KeelStrMap *m = (KeelStrMap *)calloc(1, sizeof(KeelStrMap));
    if (!m) keel_trap("out of memory");
    m->cap = 16;
    m->entries = (KeelStrMapEntry *)calloc((size_t)m->cap, sizeof(KeelStrMapEntry));
    if (!m->entries) keel_trap("out of memory");
    return (int64_t)(uintptr_t)m;
}

void keel_strmap_set(int64_t h, KeelStr key, int64_t val) {
    if (!h) return;
    KeelStrMap *m = (KeelStrMap *)(uintptr_t)h;
    if ((m->used + 1) * 10 >= m->cap * 7) {
        int64_t ncap = (m->len * 10 >= m->cap * 5) ? m->cap * 2 : m->cap;
        strmap_rehash(m, ncap);
    }
    uint64_t hash = fnv1a(key);
    uint64_t mask = (uint64_t)(m->cap - 1);
    uint64_t slot = hash & mask;
    int64_t first_tomb = -1;
    for (;;) {
        KeelStrMapEntry *e = &m->entries[slot];
        if (e->state == 0) {
            uint64_t dst = first_tomb >= 0 ? (uint64_t)first_tomb : slot;
            KeelOwnedStr dup = owned_str_dup(key);
            if (m->entries[dst].state == 0) m->used++;
            m->entries[dst].key_ptr = dup.ptr;
            m->entries[dst].key_len = dup.len;
            m->entries[dst].val = val;
            m->entries[dst].hash = hash;
            m->entries[dst].state = 1;
            m->len++;
            return;
        }
        if (e->state == 1 && e->hash == hash && e->key_len == key.len &&
            (key.len == 0 || memcmp(e->key_ptr, key.ptr, (size_t)key.len) == 0)) {
            int64_t old = e->val;
            e->val = val;
            if (m->drop_elem) m->drop_elem(old);
            return;
        }
        if (e->state == 2 && first_tomb < 0) first_tomb = (int64_t)slot;
        slot = (slot + 1) & mask;
    }
}

int64_t keel_strmap_get(int64_t h, KeelStr key, int64_t fallback) {
    if (!h) return fallback;
    KeelStrMap *m = (KeelStrMap *)(uintptr_t)h;
    if (m->len == 0) return fallback;
    uint64_t hash = fnv1a(key);
    uint64_t mask = (uint64_t)(m->cap - 1);
    uint64_t slot = hash & mask;
    for (;;) {
        KeelStrMapEntry *e = &m->entries[slot];
        if (e->state == 0) return fallback;
        if (e->state == 1 && e->hash == hash && e->key_len == key.len &&
            (key.len == 0 || memcmp(e->key_ptr, key.ptr, (size_t)key.len) == 0)) {
            return e->val;
        }
        slot = (slot + 1) & mask;
    }
}

bool keel_strmap_has(int64_t h, KeelStr key) {
    if (!h) return false;
    KeelStrMap *m = (KeelStrMap *)(uintptr_t)h;
    if (m->len == 0) return false;
    uint64_t hash = fnv1a(key);
    uint64_t mask = (uint64_t)(m->cap - 1);
    uint64_t slot = hash & mask;
    for (;;) {
        KeelStrMapEntry *e = &m->entries[slot];
        if (e->state == 0) return false;
        if (e->state == 1 && e->hash == hash && e->key_len == key.len &&
            (key.len == 0 || memcmp(e->key_ptr, key.ptr, (size_t)key.len) == 0)) {
            return true;
        }
        slot = (slot + 1) & mask;
    }
}

bool keel_strmap_del(int64_t h, KeelStr key) {
    if (!h) return false;
    KeelStrMap *m = (KeelStrMap *)(uintptr_t)h;
    if (m->len == 0) return false;
    uint64_t hash = fnv1a(key);
    uint64_t mask = (uint64_t)(m->cap - 1);
    uint64_t slot = hash & mask;
    for (;;) {
        KeelStrMapEntry *e = &m->entries[slot];
        if (e->state == 0) return false;
        if (e->state == 1 && e->hash == hash && e->key_len == key.len &&
            (key.len == 0 || memcmp(e->key_ptr, key.ptr, (size_t)key.len) == 0)) {
            free(e->key_ptr);
            e->key_ptr = NULL;
            e->key_len = 0;
            int64_t old = e->val;
            e->state = 2;
            m->len--;
            if (m->drop_elem) m->drop_elem(old);
            return true;
        }
        slot = (slot + 1) & mask;
    }
}

int64_t keel_strmap_len(int64_t h) {
    if (!h) return 0;
    return ((KeelStrMap *)(uintptr_t)h)->len;
}

KeelList keel_strmap_keys(int64_t h) {
    KeelStrMap *m = (KeelStrMap *)(uintptr_t)h;
    KeelList out = keel_list_new((int32_t)sizeof(KeelStr), m ? m->len + 1 : 4);
    if (!m) return out;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->entries[i].state == 1) {
            KeelStr k = keel_str_copy((KeelStr){ .ptr = m->entries[i].key_ptr, .len = m->entries[i].key_len });
            keel_list_push(&out, &k);
        }
    }
    return out;
}

static void strmap_drop_entries(KeelStrMap *m) {
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->entries[i].state == 1) {
            if (m->drop_elem) m->drop_elem(m->entries[i].val);
            free(m->entries[i].key_ptr);
        }
    }
}

void keel_strmap_clear(int64_t h) {
    if (!h) return;
    KeelStrMap *m = (KeelStrMap *)(uintptr_t)h;
    if (m->drop_elem && m->len) {
        KeelStrMap old = *m;
        KeelStrMapEntry *entries = calloc(16, sizeof(*entries));
        if (!entries) keel_trap("out of memory");
        *m = (KeelStrMap){ .entries = entries, .cap = 16, .drop_elem = old.drop_elem };
        strmap_drop_entries(&old);
        free(old.entries);
        return;
    }
    strmap_drop_entries(m);
    memset(m->entries, 0, (size_t)m->cap * sizeof(KeelStrMapEntry));
    m->len = 0;
    m->used = 0;
}

void keel_strmap_free(int64_t h) {
    if (!h) return;
    KeelStrMap *m = (KeelStrMap *)(uintptr_t)h;
    strmap_drop_entries(m);
    free(m->entries);
    free(m);
}

typedef struct {
    KeelIntMapEntry *entries;
    int64_t len;
    int64_t used;
    int64_t cap;
    void (*drop_elem)(int64_t);
} KeelHIntMap;

static void hintmap_rehash(KeelHIntMap *m, int64_t ncap) {
    KeelIntMapEntry *ne = (KeelIntMapEntry *)calloc((size_t)ncap, sizeof(KeelIntMapEntry));
    if (!ne) keel_trap("out of memory");
    uint64_t mask = (uint64_t)(ncap - 1);
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->entries[i].state == 1) {
            uint64_t slot = int64_hash(m->entries[i].key) & mask;
            while (ne[slot].state == 1) slot = (slot + 1) & mask;
            ne[slot] = m->entries[i];
        }
    }
    free(m->entries);
    m->entries = ne;
    m->cap = ncap;
    m->used = m->len;
}

int64_t keel_hintmap_track(int64_t h, void (*drop_elem)(int64_t)) {
    ((KeelHIntMap *)(uintptr_t)h)->drop_elem = drop_elem;
    return h;
}

int64_t keel_hintmap_new(void) {
    KeelHIntMap *m = (KeelHIntMap *)calloc(1, sizeof(KeelHIntMap));
    if (!m) keel_trap("out of memory");
    m->cap = 16;
    m->entries = (KeelIntMapEntry *)calloc((size_t)m->cap, sizeof(KeelIntMapEntry));
    if (!m->entries) keel_trap("out of memory");
    return (int64_t)(uintptr_t)m;
}

void keel_hintmap_set(int64_t h, int64_t key, int64_t val) {
    if (!h) return;
    KeelHIntMap *m = (KeelHIntMap *)(uintptr_t)h;
    if ((m->used + 1) * 10 >= m->cap * 7) {
        int64_t ncap = (m->len * 10 >= m->cap * 5) ? m->cap * 2 : m->cap;
        hintmap_rehash(m, ncap);
    }
    uint64_t mask = (uint64_t)(m->cap - 1);
    uint64_t slot = int64_hash(key) & mask;
    int64_t first_tomb = -1;
    for (;;) {
        KeelIntMapEntry *e = &m->entries[slot];
        if (e->state == 0) {
            uint64_t dst = first_tomb >= 0 ? (uint64_t)first_tomb : slot;
            if (m->entries[dst].state == 0) m->used++;
            m->entries[dst].key = key;
            m->entries[dst].val = val;
            m->entries[dst].state = 1;
            m->len++;
            return;
        }
        if (e->state == 1 && e->key == key) {
            int64_t old = e->val;
            e->val = val;
            if (m->drop_elem) m->drop_elem(old);
            return;
        }
        if (e->state == 2 && first_tomb < 0) first_tomb = (int64_t)slot;
        slot = (slot + 1) & mask;
    }
}

int64_t keel_hintmap_get(int64_t h, int64_t key, int64_t fallback) {
    if (!h) return fallback;
    KeelHIntMap *m = (KeelHIntMap *)(uintptr_t)h;
    if (m->len == 0) return fallback;
    uint64_t mask = (uint64_t)(m->cap - 1);
    uint64_t slot = int64_hash(key) & mask;
    for (;;) {
        KeelIntMapEntry *e = &m->entries[slot];
        if (e->state == 0) return fallback;
        if (e->state == 1 && e->key == key) return e->val;
        slot = (slot + 1) & mask;
    }
}

bool keel_hintmap_has(int64_t h, int64_t key) {
    if (!h) return false;
    KeelHIntMap *m = (KeelHIntMap *)(uintptr_t)h;
    if (m->len == 0) return false;
    uint64_t mask = (uint64_t)(m->cap - 1);
    uint64_t slot = int64_hash(key) & mask;
    for (;;) {
        KeelIntMapEntry *e = &m->entries[slot];
        if (e->state == 0) return false;
        if (e->state == 1 && e->key == key) return true;
        slot = (slot + 1) & mask;
    }
}

bool keel_hintmap_del(int64_t h, int64_t key) {
    if (!h) return false;
    KeelHIntMap *m = (KeelHIntMap *)(uintptr_t)h;
    if (m->len == 0) return false;
    uint64_t mask = (uint64_t)(m->cap - 1);
    uint64_t slot = int64_hash(key) & mask;
    for (;;) {
        KeelIntMapEntry *e = &m->entries[slot];
        if (e->state == 0) return false;
        if (e->state == 1 && e->key == key) {
            int64_t old = e->val;
            e->state = 2;
            m->len--;
            if (m->drop_elem) m->drop_elem(old);
            return true;
        }
        slot = (slot + 1) & mask;
    }
}

int64_t keel_hintmap_len(int64_t h) {
    if (!h) return 0;
    return ((KeelHIntMap *)(uintptr_t)h)->len;
}

KeelList keel_hintmap_keys(int64_t h) {
    KeelHIntMap *m = (KeelHIntMap *)(uintptr_t)h;
    KeelList out = keel_list_new((int32_t)sizeof(int64_t), m ? m->len + 1 : 4);
    if (!m) return out;
    for (int64_t i = 0; i < m->cap; i++) {
        if (m->entries[i].state == 1) {
            keel_list_push(&out, &m->entries[i].key);
        }
    }
    return out;
}

static void hintmap_drop_values(KeelHIntMap *m) {
    if (m->drop_elem)
        for (int64_t i = 0; i < m->cap; i++)
            if (m->entries[i].state == 1) m->drop_elem(m->entries[i].val);
}

void keel_hintmap_clear(int64_t h) {
    if (!h) return;
    KeelHIntMap *m = (KeelHIntMap *)(uintptr_t)h;
    if (m->drop_elem && m->len) {
        KeelHIntMap old = *m;
        KeelIntMapEntry *entries = calloc(16, sizeof(*entries));
        if (!entries) keel_trap("out of memory");
        *m = (KeelHIntMap){ .entries = entries, .cap = 16, .drop_elem = old.drop_elem };
        hintmap_drop_values(&old);
        free(old.entries);
        return;
    }
    memset(m->entries, 0, (size_t)m->cap * sizeof(KeelIntMapEntry));
    m->len = 0;
    m->used = 0;
}

void keel_hintmap_free(int64_t h) {
    if (!h) return;
    KeelHIntMap *m = (KeelHIntMap *)(uintptr_t)h;
    hintmap_drop_values(m);
    free(m->entries);
    free(m);
}

// The owning map stores a single allocation per String or Bytes value.
typedef struct {
    int64_t len;
    char bytes[];
} HeapMapString;

static int64_t heapmap_string_new(KeelStr s) {
    HeapMapString *value = malloc(sizeof(*value) + (size_t)s.len);
    if (!value) keel_trap("out of memory");
    value->len = s.len;
    if (s.len) memcpy(value->bytes, s.ptr, (size_t)s.len);
    return (int64_t)(uintptr_t)value;
}

static KeelStr heapmap_string_copy(int64_t ptr, KeelStr fallback) {
    if (!ptr) return keel_str_copy(fallback);
    HeapMapString *value = (HeapMapString *)(uintptr_t)ptr;
    return keel_str_copy((KeelStr){ .ptr = value->bytes, .len = value->len });
}

void keel_strmap_set_str(int64_t h, KeelStr key, KeelStr value) {
    if (!h) return;
    int64_t old = keel_strmap_get(h, key, 0);
    keel_strmap_set(h, key, heapmap_string_new(value));
    free((void *)(uintptr_t)old);
}

KeelStr keel_strmap_get_str(int64_t h, KeelStr key, KeelStr fallback) {
    return heapmap_string_copy(keel_strmap_get(h, key, 0), fallback);
}

void keel_strmap_del_str(int64_t h, KeelStr key) {
    int64_t old = keel_strmap_get(h, key, 0);
    keel_strmap_del(h, key);
    free((void *)(uintptr_t)old);
}

void keel_strmap_clear_str(int64_t h) {
    KeelStrMap *map = (KeelStrMap *)(uintptr_t)h;
    if (map) {
        for (int64_t i = 0; i < map->cap; i++) {
            if (map->entries[i].state == 1) free((void *)(uintptr_t)map->entries[i].val);
        }
        keel_strmap_clear(h);
    }
}

void keel_strmap_free_str(int64_t h) {
    KeelStrMap *map = (KeelStrMap *)(uintptr_t)h;
    if (map) {
        for (int64_t i = 0; i < map->cap; i++) {
            if (map->entries[i].state == 1) free((void *)(uintptr_t)map->entries[i].val);
        }
        keel_strmap_free(h);
    }
}

void keel_hintmap_set_str(int64_t h, int64_t key, KeelStr value) {
    if (!h) return;
    int64_t old = keel_hintmap_get(h, key, 0);
    keel_hintmap_set(h, key, heapmap_string_new(value));
    free((void *)(uintptr_t)old);
}

KeelStr keel_hintmap_get_str(int64_t h, int64_t key, KeelStr fallback) {
    return heapmap_string_copy(keel_hintmap_get(h, key, 0), fallback);
}

void keel_hintmap_del_str(int64_t h, int64_t key) {
    int64_t old = keel_hintmap_get(h, key, 0);
    keel_hintmap_del(h, key);
    free((void *)(uintptr_t)old);
}

void keel_hintmap_clear_str(int64_t h) {
    KeelHIntMap *map = (KeelHIntMap *)(uintptr_t)h;
    if (map) {
        for (int64_t i = 0; i < map->cap; i++) {
            if (map->entries[i].state == 1) free((void *)(uintptr_t)map->entries[i].val);
        }
        keel_hintmap_clear(h);
    }
}

void keel_hintmap_free_str(int64_t h) {
    KeelHIntMap *map = (KeelHIntMap *)(uintptr_t)h;
    if (map) {
        for (int64_t i = 0; i < map->cap; i++) {
            if (map->entries[i].state == 1) free((void *)(uintptr_t)map->entries[i].val);
        }
        keel_hintmap_free(h);
    }
}

/* =========================================================================
 * Thread-Safe Coalescing Async-Drain Socket Writer (std.net.OutBuf)
 * ========================================================================= */

#define KEEL_OUTBUF_SLOTS            65536
#define KEEL_DRAIN_SHARDS            4
#define KEEL_OUTBUF_WRITE_DEADLINE_NS (10LL * 1000000000LL)
#define KEEL_OUTBUF_SMALL_CAP        8192u
#define KEEL_OUTBUF_MED_CAP          65536u
#define KEEL_OUTBUF_MMAP_CHUNK       (128u * 1024u)
#define KEEL_OUTBUF_POOL_MAX         32
#define KEEL_OUTBUF_PACE_HIGH        (1024u * 1024u)
#define KEEL_OUTBUF_ACTIVE_WINDOW_NS (25LL * 1000000LL)
#define KEEL_OUTBUF_PACE_WAIT_NS     (500000LL)

typedef struct KeelOutChunk {
    struct KeelOutChunk *next;
    size_t head;
    size_t tail;
    size_t cap;
    size_t alloc_sz;
    bool is_mmap;
    char data[];
} KeelOutChunk;

typedef struct {
    _Atomic bool mu_init;
    pthread_mutex_t mu;
    pthread_cond_t close_cv;
    uint32_t gen;
    _Atomic uint32_t gen_atomic;
    _Atomic size_t len_atomic;
    _Atomic bool closed_atomic;
    _Atomic bool armed;
    _Atomic bool in_use;
    int fd;
    KeelOutChunk *q_head;
    KeelOutChunk *q_tail;
    KeelOutChunk *spare;
    KeelFiber *pace_head;
    KeelFiber *pace_tail;
    size_t len;
    size_t max_pending;
    uint64_t total_sent;
    int64_t stall_since_ns;
    int close_waiters;
    bool draining;
    bool closed;
} KeelOutBuf;

static KeelOutBuf g_outbufs[KEEL_OUTBUF_SLOTS];
static pthread_mutex_t g_outbuf_alloc_mu = PTHREAD_MUTEX_INITIALIZER;
static uint32_t g_outbuf_next = 0;
static _Atomic uint32_t g_outbuf_hi_water = 0;
static pthread_once_t g_drain_once = PTHREAD_ONCE_INIT;
static int g_drain_kqs[KEEL_DRAIN_SHARDS] = { -1, -1, -1, -1 };
static bool g_drain_ready = false;

static pthread_mutex_t g_chunk_pool_mu = PTHREAD_MUTEX_INITIALIZER;
static KeelOutChunk *g_chunk_pool_head = NULL;
static int g_chunk_pool_count = 0;

static inline size_t outbuf_std_mmap_alloc_sz(void) {
    size_t raw_sz = sizeof(KeelOutChunk) + KEEL_OUTBUF_MMAP_CHUNK;
    return (raw_sz + (size_t)KEEL_PAGE_SIZE - 1u) & ~((size_t)KEEL_PAGE_SIZE - 1u);
}

static inline size_t outbuf_pace_high(const KeelOutBuf *ob) {
    size_t ph = (ob->max_pending * 3u) / 4u;
    if (ph > KEEL_OUTBUF_PACE_HIGH) ph = KEEL_OUTBUF_PACE_HIGH;
    return ph;
}

typedef struct {
    int kqs[64];
    int count;
} KeelWakeList;

static inline void wake_list_add(KeelWakeList *wl, int kq) {
    if (kq < 0) return;
    for (int i = 0; i < wl->count; i++) {
        if (wl->kqs[i] == kq) return;
    }
    if (wl->count < 64) {
        wl->kqs[wl->count++] = kq;
    }
}

static inline void outbuf_trigger_wake_list(const KeelWakeList *wl) {
    for (int i = 0; i < wl->count; i++) {
        struct kevent uev;
        EV_SET(&uev, 1, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
        kevent(wl->kqs[i], &uev, 1, NULL, 0, NULL);
    }
}

/* Lock order: ALWAYS ob->mu -> ws->wake_mu. Populates wl to trigger AFTER unlocking ob->mu. */
static void outbuf_wake_pacers_locked(KeelOutBuf *ob, KeelWakeList *wl) {
    KeelFiber *wf = ob->pace_head;
    if (!wf) return;
    ob->pace_head = NULL;
    ob->pace_tail = NULL;
    while (wf) {
        KeelFiber *next = wf->next_pace;
        wf->next_pace = NULL;
        KeelSched *ws = wf->pace_sched;
        if (ws) {
            pthread_mutex_lock(&ws->wake_mu);
            if (wf->pace_waiting) {
                wf->pace_waiting = false;
                wf->next_wake = NULL;
                if (!ws->wake_tail) {
                    ws->wake_head = ws->wake_tail = wf;
                } else {
                    ws->wake_tail->next_wake = wf;
                    ws->wake_tail = wf;
                }
                atomic_store_explicit(&ws->wake_pending, true, memory_order_release);
                wake_list_add(wl, ws->kq);
            }
            pthread_mutex_unlock(&ws->wake_mu);
        }
        wf = next;
    }
}

static void outbuf_unlink_pacer_locked(KeelOutBuf *ob, KeelFiber *f) {
    KeelFiber *prev = NULL;
    KeelFiber *cur = ob->pace_head;
    while (cur) {
        if (cur == f) {
            if (prev) prev->next_pace = cur->next_pace;
            else ob->pace_head = cur->next_pace;
            if (ob->pace_tail == cur) ob->pace_tail = prev;
            cur->next_pace = NULL;
            return;
        }
        prev = cur;
        cur = cur->next_pace;
    }
}

static void outbuf_detach_sched(KeelSched *s) {
    uint32_t hi = atomic_load_explicit(&g_outbuf_hi_water, memory_order_acquire);
    for (uint32_t idx = 0; idx < hi; idx++) {
        KeelOutBuf *ob = &g_outbufs[idx];
        if (!atomic_load_explicit(&ob->mu_init, memory_order_acquire)) continue;
        pthread_mutex_lock(&ob->mu);
        KeelFiber *prev = NULL;
        KeelFiber *cur = ob->pace_head;
        while (cur) {
            KeelFiber *next = cur->next_pace;
            if (cur->pace_sched == s) {
                if (prev) prev->next_pace = next;
                else ob->pace_head = next;
                if (ob->pace_tail == cur) ob->pace_tail = prev;
                cur->next_pace = NULL;
            } else {
                prev = cur;
            }
            cur = next;
        }
        pthread_mutex_unlock(&ob->mu);
    }
}

static inline int outbuf_kq_for_fd(int fd) {
    if (fd < 0) return -1;
    int kq = g_drain_kqs[fd & (KEEL_DRAIN_SHARDS - 1)];
    if (kq >= 0) return kq;
    for (int i = 0; i < KEEL_DRAIN_SHARDS; i++) {
        if (g_drain_kqs[i] >= 0) return g_drain_kqs[i];
    }
    return -1;
}

static KeelOutBuf *outbuf_lock(int64_t h) {
    if (h <= 0) return NULL;
    uint32_t idx = (uint32_t)((uint64_t)h & 0xFFFFu);
    uint32_t gen = (uint32_t)((uint64_t)h >> 16);
    KeelOutBuf *ob = &g_outbufs[idx];
    if (!atomic_load_explicit(&ob->mu_init, memory_order_acquire)) return NULL;
    pthread_mutex_lock(&ob->mu);
    if (!atomic_load_explicit(&ob->in_use, memory_order_relaxed) || ob->gen != gen) {
        pthread_mutex_unlock(&ob->mu);
        return NULL;
    }
    return ob;
}

static void outbuf_clear_queue_locked(KeelOutBuf *ob, bool allow_spare);

static void outbuf_mark_closed_locked(KeelOutBuf *ob) {
    ob->closed = true;
    atomic_store_explicit(&ob->closed_atomic, true, memory_order_relaxed);
    outbuf_clear_queue_locked(ob, false);
    if (ob->fd >= 0) shutdown(ob->fd, SHUT_RD);
}

static void outbuf_arm_locked(KeelOutBuf *ob, int64_t h) {
    if (ob->len > 0 && ob->stall_since_ns == 0) {
        ob->stall_since_ns = keel_clock_mono_ns();
    }
    int kq = outbuf_kq_for_fd(ob->fd);
    if (!atomic_load_explicit(&ob->armed, memory_order_relaxed) && !ob->closed && ob->fd >= 0 && kq >= 0) {
        struct kevent ev;
        EV_SET(&ev, (uintptr_t)ob->fd, EVFILT_WRITE, EV_ADD | EV_ENABLE | EV_ONESHOT, 0, 0, (void *)(intptr_t)h);
        if (kevent(kq, &ev, 1, NULL, 0, NULL) == 0) {
            atomic_store_explicit(&ob->armed, true, memory_order_release);
        } else if (errno == EBADF || errno == ENOENT || errno == EPIPE) {
            outbuf_mark_closed_locked(ob);
        }
    }
}

static KeelOutChunk *outbuf_chunk_alloc(KeelOutBuf *ob, size_t min_bytes) {
    if (ob->spare && ob->spare->cap >= min_bytes) {
        KeelOutChunk *c = ob->spare;
        ob->spare = NULL;
        c->next = NULL;
        c->head = 0;
        c->tail = 0;
        return c;
    }
    /* First buffered chunk uses small/medium malloc (below macOS MALLOC_LARGE threshold). */
    if (!ob->q_head && min_bytes <= KEEL_OUTBUF_MED_CAP) {
        size_t cap = (min_bytes <= KEEL_OUTBUF_SMALL_CAP) ? KEEL_OUTBUF_SMALL_CAP : KEEL_OUTBUF_MED_CAP;
        KeelOutChunk *c = (KeelOutChunk *)malloc(sizeof(KeelOutChunk) + cap);
        if (!c) return NULL;
        c->next = NULL;
        c->head = 0;
        c->tail = 0;
        c->cap = cap;
        c->alloc_sz = 0;
        c->is_mmap = false;
        return c;
    }
    /* Overflow chunks reuse a bounded 128KB pool (zero mmap/munmap & page-fault churn);
       bursts above pool capacity use mmap/munmap so excess pages return immediately to the OS. */
    size_t want = min_bytes > KEEL_OUTBUF_MMAP_CHUNK ? min_bytes : KEEL_OUTBUF_MMAP_CHUNK;
    if (want == KEEL_OUTBUF_MMAP_CHUNK) {
        pthread_mutex_lock(&g_chunk_pool_mu);
        KeelOutChunk *c = g_chunk_pool_head;
        if (c) {
            g_chunk_pool_head = c->next;
            g_chunk_pool_count--;
            pthread_mutex_unlock(&g_chunk_pool_mu);
            c->next = NULL;
            c->head = 0;
            c->tail = 0;
            return c;
        }
        pthread_mutex_unlock(&g_chunk_pool_mu);
    }
    size_t raw_sz = sizeof(KeelOutChunk) + want;
    size_t alloc_sz = (raw_sz + (size_t)KEEL_PAGE_SIZE - 1u) & ~((size_t)KEEL_PAGE_SIZE - 1u);
    void *mem = mmap(NULL, alloc_sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
    if (mem == MAP_FAILED) return NULL;
    KeelOutChunk *c = (KeelOutChunk *)mem;
    c->next = NULL;
    c->head = 0;
    c->tail = 0;
    c->cap = alloc_sz - sizeof(KeelOutChunk);
    c->alloc_sz = alloc_sz;
    c->is_mmap = true;
    return c;
}

static void outbuf_chunk_free_unlocked(KeelOutChunk *c) {
    if (!c) return;
    if (c->is_mmap) {
        if (c->alloc_sz == outbuf_std_mmap_alloc_sz()) {
            pthread_mutex_lock(&g_chunk_pool_mu);
            if (g_chunk_pool_count < KEEL_OUTBUF_POOL_MAX) {
                c->next = g_chunk_pool_head;
                g_chunk_pool_head = c;
                g_chunk_pool_count++;
                pthread_mutex_unlock(&g_chunk_pool_mu);
                return;
            }
            pthread_mutex_unlock(&g_chunk_pool_mu);
        }
        munmap(c, c->alloc_sz);
        return;
    }
    free(c);
}

static void outbuf_chunk_free(KeelOutBuf *ob, KeelOutChunk *c, bool allow_spare) {
    if (!c) return;
    if (!c->is_mmap && allow_spare && !ob->spare && c->cap <= KEEL_OUTBUF_MED_CAP) {
        c->next = NULL;
        c->head = 0;
        c->tail = 0;
        ob->spare = c;
        return;
    }
    outbuf_chunk_free_unlocked(c);
}

static void outbuf_clear_queue_locked(KeelOutBuf *ob, bool allow_spare) {
    KeelOutChunk *c = ob->q_head;
    while (c) {
        KeelOutChunk *next = c->next;
        outbuf_chunk_free(ob, c, allow_spare);
        c = next;
    }
    ob->q_head = NULL;
    ob->q_tail = NULL;
    if (!ob->draining) {
        ob->len = 0;
        atomic_store_explicit(&ob->len_atomic, 0, memory_order_relaxed);
    }
}

static bool outbuf_queue_append_locked(KeelOutBuf *ob, const char *p, size_t n) {
    while (n > 0) {
        if (ob->q_tail && ob->q_tail->tail < ob->q_tail->cap) {
            size_t avail = ob->q_tail->cap - ob->q_tail->tail;
            size_t take = n < avail ? n : avail;
            memcpy(ob->q_tail->data + ob->q_tail->tail, p, take);
            ob->q_tail->tail += take;
            ob->len += take;
            p += take;
            n -= take;
        } else {
            KeelOutChunk *c = outbuf_chunk_alloc(ob, n);
            if (!c) return false;
            if (!ob->q_head) {
                ob->q_head = c;
                ob->q_tail = c;
            } else {
                ob->q_tail->next = c;
                ob->q_tail = c;
            }
        }
    }
    atomic_store_explicit(&ob->len_atomic, ob->len, memory_order_relaxed);
    return true;
}

static void outbuf_consume_locked(KeelOutBuf *ob, size_t sent) {
    while (sent > 0 && ob->q_head) {
        KeelOutChunk *c = ob->q_head;
        size_t avail = c->tail - c->head;
        if (sent >= avail) {
            sent -= avail;
            ob->len -= avail;
            ob->q_head = c->next;
            if (!ob->q_head) ob->q_tail = NULL;
            outbuf_chunk_free(ob, c, true);
        } else {
            c->head += sent;
            ob->len -= sent;
            sent = 0;
        }
    }
    atomic_store_explicit(&ob->len_atomic, ob->len, memory_order_relaxed);
}

static void outbuf_drain_locked(KeelOutBuf *ob, int64_t h) {
    if (ob->draining) return;
    while (ob->len > 0 && !ob->closed && ob->q_head) {
        ssize_t n;
        if (!ob->q_head->next) {
            KeelOutChunk *c = ob->q_head;
            n = send(ob->fd, c->data + c->head, c->tail - c->head, MSG_DONTWAIT);
        } else {
            struct iovec iov[16];
            int iovcnt = 0;
            for (KeelOutChunk *c = ob->q_head; c && iovcnt < 16; c = c->next) {
                size_t clen = c->tail - c->head;
                if (clen > 0) {
                    iov[iovcnt].iov_base = c->data + c->head;
                    iov[iovcnt].iov_len = clen;
                    iovcnt++;
                }
            }
            struct msghdr msg;
            memset(&msg, 0, sizeof(msg));
            msg.msg_iov = iov;
            msg.msg_iovlen = iovcnt;
            n = sendmsg(ob->fd, &msg, MSG_DONTWAIT);
        }
        if (n > 0) {
            ob->total_sent += (uint64_t)n;
            ob->stall_since_ns = 0;
            outbuf_consume_locked(ob, (size_t)n);
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            if (ob->stall_since_ns == 0) {
                ob->stall_since_ns = keel_clock_mono_ns();
            }
            outbuf_arm_locked(ob, h);
            break;
        } else {
            outbuf_mark_closed_locked(ob);
            break;
        }
    }
}

static void outbuf_sweep_deadlines(int shard_id) {
    uint32_t hi = atomic_load_explicit(&g_outbuf_hi_water, memory_order_acquire);
    if (hi == 0) return;
    int64_t now = keel_clock_mono_ns();
    for (uint32_t idx = (uint32_t)shard_id; idx < hi; idx += KEEL_DRAIN_SHARDS) {
        KeelOutBuf *ob = &g_outbufs[idx];
        if (!atomic_load_explicit(&ob->mu_init, memory_order_acquire)) continue;
        if (!atomic_load_explicit(&ob->in_use, memory_order_acquire) ||
            atomic_load_explicit(&ob->closed_atomic, memory_order_relaxed) ||
            atomic_load_explicit(&ob->len_atomic, memory_order_relaxed) == 0) {
            continue;
        }
        KeelWakeList wl = { .count = 0 };
        pthread_mutex_lock(&ob->mu);
        if (atomic_load_explicit(&ob->in_use, memory_order_relaxed) && !ob->closed && ob->len > 0) {
            if (ob->stall_since_ns == 0) {
                ob->stall_since_ns = now;
            } else if ((now - ob->stall_since_ns) >= KEEL_OUTBUF_WRITE_DEADLINE_NS) {
                outbuf_mark_closed_locked(ob);
                outbuf_wake_pacers_locked(ob, &wl);
            } else if (!ob->draining && !atomic_load_explicit(&ob->armed, memory_order_relaxed)) {
                int64_t h = (((int64_t)ob->gen) << 16) | (int64_t)idx;
                outbuf_drain_locked(ob, h);
                if (ob->closed || ob->len <= outbuf_pace_high(ob) / 2u) {
                    outbuf_wake_pacers_locked(ob, &wl);
                }
            }
        }
        pthread_mutex_unlock(&ob->mu);
        outbuf_trigger_wake_list(&wl);
    }
}

static void outbuf_drain_handle_lockfree(int64_t h, bool is_eof) {
    for (int round = 0; round < 8; round++) {
        KeelOutBuf *ob = outbuf_lock(h);
        if (!ob) return;
        if (round == 0) {
            atomic_store_explicit(&ob->armed, false, memory_order_release);
            if (is_eof && ob->len == 0) {
                KeelWakeList wl = { .count = 0 };
                outbuf_mark_closed_locked(ob);
                outbuf_wake_pacers_locked(ob, &wl);
                pthread_mutex_unlock(&ob->mu);
                outbuf_trigger_wake_list(&wl);
                return;
            }
        }
        if (ob->closed || ob->draining || !ob->q_head) {
            KeelWakeList wl = { .count = 0 };
            if (ob->closed || ob->len <= outbuf_pace_high(ob) / 2u) {
                outbuf_wake_pacers_locked(ob, &wl);
            }
            pthread_mutex_unlock(&ob->mu);
            outbuf_trigger_wake_list(&wl);
            return;
        }
        /* Detach pending chain and perform non-blocking send/sendmsg WITHOUT holding ob->mu
           so publishers can append the next batch concurrently in parallel! */
        KeelOutChunk *head = ob->q_head;
        KeelOutChunk *tail = ob->q_tail;
        ob->q_head = NULL;
        ob->q_tail = NULL;
        ob->draining = true;
        int fd = ob->fd;
        pthread_mutex_unlock(&ob->mu);

        size_t total_written = 0;
        bool hit_eagain = false;
        bool fatal_err = false;
        KeelOutChunk *freed_head = NULL;
        KeelOutChunk *freed_tail = NULL;

        while (head) {
            ssize_t n;
            if (!head->next) {
                n = send(fd, head->data + head->head, head->tail - head->head, MSG_DONTWAIT);
            } else {
                struct iovec iov[16];
                int iovcnt = 0;
                for (KeelOutChunk *c = head; c && iovcnt < 16; c = c->next) {
                    size_t clen = c->tail - c->head;
                    if (clen > 0) {
                        iov[iovcnt].iov_base = c->data + c->head;
                        iov[iovcnt].iov_len = clen;
                        iovcnt++;
                    }
                }
                struct msghdr msg;
                memset(&msg, 0, sizeof(msg));
                msg.msg_iov = iov;
                msg.msg_iovlen = iovcnt;
                n = sendmsg(fd, &msg, MSG_DONTWAIT);
            }
            if (n > 0) {
                size_t sent = (size_t)n;
                total_written += sent;
                while (sent > 0 && head) {
                    size_t avail = head->tail - head->head;
                    if (sent >= avail) {
                        sent -= avail;
                        KeelOutChunk *done = head;
                        head = head->next;
                        if (!head) tail = NULL;
                        done->next = NULL;
                        if (!freed_tail) {
                            freed_head = freed_tail = done;
                        } else {
                            freed_tail->next = done;
                            freed_tail = done;
                        }
                    } else {
                        head->head += sent;
                        sent = 0;
                    }
                }
            } else if (n < 0 && errno == EINTR) {
                continue;
            } else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                hit_eagain = true;
                break;
            } else {
                fatal_err = true;
                break;
            }
        }

        /* Re-acquire ob->mu to commit sent bytes, prepend unsent remainder in FIFO order, and wake pacers */
        ob = outbuf_lock(h);
        if (!ob) {
            while (head) { KeelOutChunk *nx = head->next; outbuf_chunk_free_unlocked(head); head = nx; }
            while (freed_head) { KeelOutChunk *nx = freed_head->next; outbuf_chunk_free_unlocked(freed_head); freed_head = nx; }
            return;
        }
        ob->draining = false;
        if (total_written > 0) {
            ob->total_sent += (uint64_t)total_written;
            if (ob->len >= total_written) ob->len -= total_written; else ob->len = 0;
            atomic_store_explicit(&ob->len_atomic, ob->len, memory_order_relaxed);
            ob->stall_since_ns = 0;
        }
        /* Reclaim at most one medium malloc chunk into ob->spare while holding ob->mu */
        KeelOutChunk *to_free = NULL;
        while (freed_head) {
            KeelOutChunk *c = freed_head;
            freed_head = c->next;
            if (!c->is_mmap && !ob->closed && !ob->spare && c->cap <= KEEL_OUTBUF_MED_CAP) {
                c->next = NULL;
                c->head = 0;
                c->tail = 0;
                ob->spare = c;
            } else {
                c->next = to_free;
                to_free = c;
            }
        }
        if (head) {
            if (ob->closed || fatal_err) {
                tail->next = to_free;
                to_free = head;
                ob->len = 0;
                atomic_store_explicit(&ob->len_atomic, 0, memory_order_relaxed);
            } else {
                tail->next = ob->q_head;
                ob->q_head = head;
                if (!ob->q_tail) ob->q_tail = tail;
            }
        }
        if (fatal_err) {
            outbuf_mark_closed_locked(ob);
        } else if (ob->closed) {
            outbuf_clear_queue_locked(ob, false);
        } else if (hit_eagain) {
            if (ob->stall_since_ns == 0) ob->stall_since_ns = keel_clock_mono_ns();
            outbuf_arm_locked(ob, h);
        }
        bool keep_going = (!ob->closed && !hit_eagain && ob->q_head != NULL && round < 7);
        if (!keep_going && !ob->closed && ob->q_head != NULL && !hit_eagain) {
            outbuf_arm_locked(ob, h);
        }
        KeelWakeList wl = { .count = 0 };
        if (ob->closed || ob->len <= outbuf_pace_high(ob) / 2u) {
            outbuf_wake_pacers_locked(ob, &wl);
        }
        if (ob->close_waiters > 0) {
            pthread_cond_broadcast(&ob->close_cv);
        }
        pthread_mutex_unlock(&ob->mu);

        outbuf_trigger_wake_list(&wl);
        while (to_free) {
            KeelOutChunk *nx = to_free->next;
            outbuf_chunk_free_unlocked(to_free);
            to_free = nx;
        }
        if (!keep_going) break;
    }
}

static void *outbuf_drain_thread(void *arg) {
    int shard_id = (int)(intptr_t)arg;
    int kq = g_drain_kqs[shard_id];
    struct kevent evs[64];
    struct timespec ts = { .tv_sec = 1, .tv_nsec = 0 };
    int64_t last_sweep = keel_clock_mono_ns();
    for (;;) {
        int n = kevent(kq, NULL, 0, evs, 64, &ts);
        if (n > 0) {
            for (int i = 0; i < n; i++) {
                int64_t h = (int64_t)(intptr_t)evs[i].udata;
                outbuf_drain_handle_lockfree(h, (evs[i].flags & EV_EOF) != 0);
            }
        } else if (n < 0 && errno != EINTR) {
            struct timespec sl = { .tv_sec = 0, .tv_nsec = 1000000 };
            nanosleep(&sl, NULL);
        }
        int64_t now = keel_clock_mono_ns();
        if (now - last_sweep >= 1000000000LL) {
            last_sweep = now;
            outbuf_sweep_deadlines(shard_id);
        }
    }
    return NULL;
}

static void outbuf_drain_start(void) {
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    int started = 0;
    for (int i = 0; i < KEEL_DRAIN_SHARDS; i++) {
        int kq = kqueue();
        if (kq >= 0) {
            g_drain_kqs[i] = kq;
            pthread_t th;
            if (pthread_create(&th, &attr, outbuf_drain_thread, (void *)(intptr_t)i) == 0) {
                started++;
            } else {
                close(kq);
                g_drain_kqs[i] = -1;
            }
        }
    }
    g_drain_ready = (started > 0);
    pthread_attr_destroy(&attr);
}

int64_t keel_net_outbuf_new(int64_t fd, int64_t max_pending) {
    pthread_once(&g_drain_once, outbuf_drain_start);
    if (!g_drain_ready) return 0;
    pthread_mutex_lock(&g_outbuf_alloc_mu);
    int64_t handle = 0;
    for (uint32_t tries = 0; tries < KEEL_OUTBUF_SLOTS; tries++) {
        uint32_t idx = (g_outbuf_next + tries) & (KEEL_OUTBUF_SLOTS - 1);
        KeelOutBuf *ob = &g_outbufs[idx];
        if (!atomic_load_explicit(&ob->mu_init, memory_order_relaxed)) {
            pthread_mutex_init(&ob->mu, NULL);
            pthread_cond_init(&ob->close_cv, NULL);
            atomic_store_explicit(&ob->mu_init, true, memory_order_release);
        }
        pthread_mutex_lock(&ob->mu);
        if (!atomic_load_explicit(&ob->in_use, memory_order_relaxed)) {
            g_outbuf_next = (idx + 1) & (KEEL_OUTBUF_SLOTS - 1);
            uint32_t hi = atomic_load_explicit(&g_outbuf_hi_water, memory_order_relaxed);
            if (idx + 1 > hi) {
                atomic_store_explicit(&g_outbuf_hi_water, idx + 1, memory_order_release);
            }
            ob->gen++;
            if (ob->gen == 0) ob->gen = 1;
            ob->fd = (int)fd;
            ob->q_head = NULL;
            ob->q_tail = NULL;
            ob->pace_head = NULL;
            ob->pace_tail = NULL;
            ob->len = 0;
            ob->max_pending = max_pending > 0 ? (size_t)max_pending : (64u * 1024u * 1024u);
            ob->total_sent = 0;
            ob->stall_since_ns = 0;
            ob->close_waiters = 0;
            ob->draining = false;
            ob->closed = false;
            atomic_store_explicit(&ob->armed, false, memory_order_relaxed);
            atomic_store_explicit(&ob->len_atomic, 0, memory_order_relaxed);
            atomic_store_explicit(&ob->closed_atomic, false, memory_order_relaxed);
            atomic_store_explicit(&ob->gen_atomic, ob->gen, memory_order_release);
            atomic_store_explicit(&ob->in_use, true, memory_order_release);
            handle = (((int64_t)ob->gen) << 16) | (int64_t)idx;
            pthread_mutex_unlock(&ob->mu);
            break;
        }
        pthread_mutex_unlock(&ob->mu);
    }
    pthread_mutex_unlock(&g_outbuf_alloc_mu);
    return handle;
}

static bool outbuf_append_parts(int64_t h,
                                const char *p1, int64_t n1,
                                const char *p2, int64_t n2,
                                const char *p3, int64_t n3,
                                bool flush_now) {
    KeelOutBuf *ob = outbuf_lock(h);
    if (!ob) return false;
    if (ob->closed) {
        pthread_mutex_unlock(&ob->mu);
        return false;
    }
    size_t s1 = n1 > 0 ? (size_t)n1 : 0;
    size_t s2 = n2 > 0 ? (size_t)n2 : 0;
    size_t s3 = n3 > 0 ? (size_t)n3 : 0;
    size_t total = s1 + s2 + s3;
    if (total == 0) {
        KeelWakeList wl = { .count = 0 };
        if (flush_now && !ob->draining && ob->len > 0) {
            outbuf_drain_locked(ob, h);
            if (ob->closed || ob->len <= outbuf_pace_high(ob) / 2u) {
                outbuf_wake_pacers_locked(ob, &wl);
            }
        }
        bool ok = !ob->closed;
        pthread_mutex_unlock(&ob->mu);
        outbuf_trigger_wake_list(&wl);
        return ok;
    }

    /* Zero-copy direct send / scatter-gather sendmsg for batched writes (>= 16KB) or immediate flush */
    bool tried_send = false;
    bool hit_eagain = false;
    if (!ob->draining && !atomic_load_explicit(&ob->armed, memory_order_relaxed) && (flush_now || total >= 16384u)) {
        struct iovec iov[16];
        int iovcnt = 0;
        bool queue_fits = true;
        for (KeelOutChunk *c = ob->q_head; c; c = c->next) {
            size_t clen = c->tail - c->head;
            if (clen > 0) {
                if (iovcnt >= 13) {
                    queue_fits = false;
                    break;
                }
                iov[iovcnt].iov_base = c->data + c->head;
                iov[iovcnt].iov_len = clen;
                iovcnt++;
            }
        }
        if (queue_fits) {
            tried_send = true;
            if (s1 > 0) { iov[iovcnt].iov_base = (void *)p1; iov[iovcnt].iov_len = s1; iovcnt++; }
            if (s2 > 0) { iov[iovcnt].iov_base = (void *)p2; iov[iovcnt].iov_len = s2; iovcnt++; }
            if (s3 > 0) { iov[iovcnt].iov_base = (void *)p3; iov[iovcnt].iov_len = s3; iovcnt++; }
            ssize_t n;
            if (iovcnt == 1) {
                n = send(ob->fd, iov[0].iov_base, iov[0].iov_len, MSG_DONTWAIT);
            } else {
                struct msghdr msg;
                memset(&msg, 0, sizeof(msg));
                msg.msg_iov = iov;
                msg.msg_iovlen = iovcnt;
                n = sendmsg(ob->fd, &msg, MSG_DONTWAIT);
            }
            if (n > 0) {
                ob->total_sent += (uint64_t)n;
                ob->stall_since_ns = 0;
                size_t sent = (size_t)n;
                if (ob->len > 0) {
                    size_t from_q = sent < ob->len ? sent : ob->len;
                    outbuf_consume_locked(ob, from_q);
                    sent -= from_q;
                }
                if (sent >= s1) { sent -= s1; s1 = 0; } else { p1 += sent; s1 -= sent; sent = 0; }
                if (sent >= s2) { sent -= s2; s2 = 0; } else { p2 += sent; s2 -= sent; sent = 0; }
                if (sent >= s3) { s3 = 0; } else { p3 += sent; s3 -= sent; }
                total = s1 + s2 + s3;
                if (total == 0 && ob->len == 0) {
                    KeelWakeList wl = { .count = 0 };
                    outbuf_wake_pacers_locked(ob, &wl);
                    pthread_mutex_unlock(&ob->mu);
                    outbuf_trigger_wake_list(&wl);
                    return true;
                }
            } else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                hit_eagain = true;
                if (ob->stall_since_ns == 0) {
                    ob->stall_since_ns = keel_clock_mono_ns();
                }
                outbuf_arm_locked(ob, h);
            } else if (n < 0 && errno != EINTR) {
                KeelWakeList wl = { .count = 0 };
                outbuf_mark_closed_locked(ob);
                outbuf_wake_pacers_locked(ob, &wl);
                pthread_mutex_unlock(&ob->mu);
                outbuf_trigger_wake_list(&wl);
                return false;
            }
        }
    }

    if (ob->len + total > ob->max_pending) {
        if (!ob->draining && !hit_eagain && ob->len > 0) {
            outbuf_drain_locked(ob, h);
        }
        if (ob->closed || ob->len + total > ob->max_pending) {
            KeelWakeList wl = { .count = 0 };
            outbuf_mark_closed_locked(ob);
            outbuf_wake_pacers_locked(ob, &wl);
            pthread_mutex_unlock(&ob->mu);
            outbuf_trigger_wake_list(&wl);
            return false;
        }
    }
    if (total > 0) {
        if ((s1 > 0 && !outbuf_queue_append_locked(ob, p1, s1)) ||
            (s2 > 0 && !outbuf_queue_append_locked(ob, p2, s2)) ||
            (s3 > 0 && !outbuf_queue_append_locked(ob, p3, s3))) {
            KeelWakeList wl = { .count = 0 };
            outbuf_mark_closed_locked(ob);
            outbuf_wake_pacers_locked(ob, &wl);
            pthread_mutex_unlock(&ob->mu);
            outbuf_trigger_wake_list(&wl);
            return false;
        }
    }
    KeelWakeList wl = { .count = 0 };
    if (!ob->draining && ob->len > 0 && !atomic_load_explicit(&ob->armed, memory_order_relaxed)) {
        if (!hit_eagain && (flush_now || (!tried_send && ob->len >= 65536u))) {
            outbuf_drain_locked(ob, h);
            if (ob->closed || ob->len <= outbuf_pace_high(ob) / 2u) {
                outbuf_wake_pacers_locked(ob, &wl);
            }
        } else if (hit_eagain || flush_now || tried_send) {
            /* Partial direct send or EAGAIN: ensure write deadline clock starts before arming */
            if (ob->stall_since_ns == 0) {
                ob->stall_since_ns = keel_clock_mono_ns();
            }
            outbuf_arm_locked(ob, h);
        }
    }
    bool ok = !ob->closed;
    pthread_mutex_unlock(&ob->mu);
    outbuf_trigger_wake_list(&wl);
    return ok;
}

bool keel_net_outbuf_append(int64_t h, KeelStr data) {
    return outbuf_append_parts(h, data.ptr, data.len, NULL, 0, NULL, 0, false);
}

bool keel_net_outbuf_append2(int64_t h, KeelStr a, KeelStr b) {
    return outbuf_append_parts(h, a.ptr, a.len, b.ptr, b.len, NULL, 0, false);
}

bool keel_net_outbuf_append3(int64_t h, KeelStr a, KeelStr b, KeelStr c) {
    return outbuf_append_parts(h, a.ptr, a.len, b.ptr, b.len, c.ptr, c.len, false);
}

bool keel_net_outbuf_write_now(int64_t h, KeelStr data) {
    return outbuf_append_parts(h, data.ptr, data.len, NULL, 0, NULL, 0, true);
}

bool keel_net_outbuf_flush(int64_t h) {
    KeelSched *s = tls_sched;
    KeelFiber *f = s ? s->current : NULL;
    for (int iter = 0; iter < 4; iter++) {
        KeelOutBuf *ob = outbuf_lock(h);
        if (!ob) return false;
        KeelWakeList wl = { .count = 0 };
        if (!ob->closed && !ob->draining && ob->len > 0 &&
            !atomic_load_explicit(&ob->armed, memory_order_relaxed)) {
            outbuf_drain_locked(ob, h);
            if (ob->closed || ob->len <= outbuf_pace_high(ob) / 2u) {
                outbuf_wake_pacers_locked(ob, &wl);
            }
        }
        /* Event-driven fiber-cooperative soft backpressure:
           Never blocks the worker pthread; yields only the publishing fiber until
           outbuf_drain_thread drains below pace_high/2 and triggers EVFILT_USER (~3us wakeup),
           bounded by a 500us safety timer. Skips stalled/dead slow consumers after ACTIVE_WINDOW_NS. */
        bool should_wait = false;
        int64_t pace_deadline = 0;
        size_t pace_high = outbuf_pace_high(ob);
        size_t thresh = (iter == 0) ? pace_high : (pace_high * 2u);
        if (!ob->closed && pace_high > 0 && ob->len >= thresh &&
            (ob->draining || atomic_load_explicit(&ob->armed, memory_order_relaxed))) {
            int64_t now = keel_clock_mono_ns();
            if (ob->stall_since_ns == 0 || (now - ob->stall_since_ns) < KEEL_OUTBUF_ACTIVE_WINDOW_NS) {
                if (f && !atomic_load_explicit(&g_server_stop, memory_order_relaxed)) {
                    f->next_pace = NULL;
                    f->pace_sched = s;
                    if (!ob->pace_tail) {
                        ob->pace_head = ob->pace_tail = f;
                    } else {
                        ob->pace_tail->next_pace = f;
                        ob->pace_tail = f;
                    }
                    pthread_mutex_lock(&s->wake_mu);
                    f->pace_waiting = true;
                    pthread_mutex_unlock(&s->wake_mu);
                    pace_deadline = now + KEEL_OUTBUF_PACE_WAIT_NS;
                    should_wait = true;
                }
            }
        }
        bool ok = !ob->closed;
        pthread_mutex_unlock(&ob->mu);
        outbuf_trigger_wake_list(&wl);
        if (!should_wait) return ok;

        f->consec_reads = 0;
        f->pace_claimed_by_timer = false;
        sched_add_timer(s, f, pace_deadline);
        f->state = FIBER_WAITING_PACE;
        sched_yield_current();
        if (f->pace_claimed_by_timer) {
            KeelOutBuf *ob2 = outbuf_lock(h);
            if (ob2) {
                outbuf_unlink_pacer_locked(ob2, f);
                bool retry = (!ob2->closed && ob2->len >= outbuf_pace_high(ob2) * 2u &&
                              (ob2->draining || atomic_load_explicit(&ob2->armed, memory_order_relaxed)));
                pthread_mutex_unlock(&ob2->mu);
                if (retry) continue;
            }
        }
        return !keel_net_outbuf_is_closed(h);
    }
    return !keel_net_outbuf_is_closed(h);
}

int64_t keel_net_outbuf_pending_if_open(int64_t h) {
    if (h <= 0) return -1;
    uint32_t idx = (uint32_t)((uint64_t)h & 0xFFFFu);
    uint32_t gen = (uint32_t)((uint64_t)h >> 16);
    KeelOutBuf *ob = &g_outbufs[idx];
    if (atomic_load_explicit(&ob->gen_atomic, memory_order_acquire) != gen ||
        atomic_load_explicit(&ob->closed_atomic, memory_order_relaxed)) return -1;
    return (int64_t)atomic_load_explicit(&ob->len_atomic, memory_order_relaxed);
}

int64_t keel_net_outbuf_pending(int64_t h) {
    if (h <= 0) return 0;
    uint32_t idx = (uint32_t)((uint64_t)h & 0xFFFFu);
    uint32_t gen = (uint32_t)((uint64_t)h >> 16);
    KeelOutBuf *ob = &g_outbufs[idx];
    if (atomic_load_explicit(&ob->gen_atomic, memory_order_acquire) != gen) return 0;
    return (int64_t)atomic_load_explicit(&ob->len_atomic, memory_order_relaxed);
}

bool keel_net_outbuf_is_closed(int64_t h) {
    if (h <= 0) return true;
    uint32_t idx = (uint32_t)((uint64_t)h & 0xFFFFu);
    uint32_t gen = (uint32_t)((uint64_t)h >> 16);
    KeelOutBuf *ob = &g_outbufs[idx];
    if (atomic_load_explicit(&ob->gen_atomic, memory_order_acquire) != gen) return true;
    return atomic_load_explicit(&ob->closed_atomic, memory_order_relaxed);
}

void keel_net_outbuf_close(int64_t h) {
    KeelOutBuf *ob = outbuf_lock(h);
    if (!ob) return;
    int kq = outbuf_kq_for_fd(ob->fd);
    if (atomic_load_explicit(&ob->armed, memory_order_relaxed) && ob->fd >= 0 && kq >= 0) {
        struct kevent ev;
        EV_SET(&ev, (uintptr_t)ob->fd, EVFILT_WRITE, EV_DELETE, 0, 0, NULL);
        kevent(kq, &ev, 1, NULL, 0, NULL);
        atomic_store_explicit(&ob->armed, false, memory_order_release);
    }
    ob->closed = true;
    atomic_store_explicit(&ob->closed_atomic, true, memory_order_relaxed);
    if (ob->fd >= 0) shutdown(ob->fd, SHUT_RD);
    KeelWakeList wl = { .count = 0 };
    outbuf_wake_pacers_locked(ob, &wl);
    /* Wait briefly if drain thread is mid-nonblocking-sendmsg on this fd so fd is never closed under it */
    while (ob->draining) {
        ob->close_waiters++;
        pthread_cond_wait(&ob->close_cv, &ob->mu);
        ob->close_waiters--;
    }
    atomic_store_explicit(&ob->in_use, false, memory_order_release);
    ob->fd = -1;
    ob->stall_since_ns = 0;
    outbuf_clear_queue_locked(ob, false);
    if (ob->spare) {
        free(ob->spare);
        ob->spare = NULL;
    }
    ob->gen++;
    if (ob->gen == 0) ob->gen = 1;
    atomic_store_explicit(&ob->gen_atomic, ob->gen, memory_order_release);
    pthread_mutex_unlock(&ob->mu);
    outbuf_trigger_wake_list(&wl);
}

void keel_net_shutdown_read(int64_t fd) {
    if (fd >= 0) shutdown((int)fd, SHUT_RD);
}

/* =========================================================================
 * General IEEE-754 bitcast, Unix nanosecond clock & recursive rm
 * ========================================================================= */

int64_t keel_float_to_bits(double v) {
    int64_t bits = 0;
    memcpy(&bits, &v, sizeof(bits));
    return bits;
}

double keel_bits_to_float(int64_t bits) {
    double v = 0.0;
    memcpy(&v, &bits, sizeof(v));
    return v;
}

int64_t keel_clock_unix_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
}

static bool keel_rm_rf_cstr(const char *path) {
    struct stat st;
    if (lstat(path, &st) != 0) return false;
    if (!S_ISDIR(st.st_mode)) {
        return unlink(path) == 0;
    }
    DIR *dir = opendir(path);
    if (!dir) return false;
    struct dirent *ent;
    while ((ent = readdir(dir)) != NULL) {
        if (strcmp(ent->d_name, ".") == 0 || strcmp(ent->d_name, "..") == 0) continue;
        size_t plen = strlen(path);
        size_t nlen = strlen(ent->d_name);
        char *sub = (char *)malloc(plen + nlen + 2);
        if (!sub) continue;
        memcpy(sub, path, plen);
        sub[plen] = '/';
        memcpy(sub + plen + 1, ent->d_name, nlen + 1);
        keel_rm_rf_cstr(sub);
        free(sub);
    }
    closedir(dir);
    return rmdir(path) == 0;
}

bool keel_fs_remove_all(KeelStr path) {
    if (path.len <= 0) return false;
    const char *p = keel_str_to_cstr(path);
    return keel_rm_rf_cstr(p);
}

/* =========================================================================
 * General-purpose LMDB 0.9.x bindings (std.lmdb)
 * Full ACID durability (no MDB_NOSYNC / MDB_NOMETASYNC), MDB_NOTLS for fibers
 * ========================================================================= */

#include "lmdb/lmdb.h"

typedef struct KeelLmdbCursor {
    struct KeelLmdbCursor *next, **prev;
    MDB_txn *txn;
    uint64_t revision;
    MDB_cursor *cur;
    MDB_val k;
    MDB_val v;
    bool valid;
    bool pooled;
} KeelLmdbCursor;

#define KEEL_LMDB_CUR_POOL 64
static _Thread_local KeelLmdbCursor tls_lmdb_cur_pool[KEEL_LMDB_CUR_POOL];
static _Thread_local uint64_t       tls_lmdb_cur_used = 0;

static _Thread_local KeelLmdbCursor *tls_lmdb_cursors;
static _Thread_local uint64_t tls_lmdb_revision;

static void detach_lmdb_cursor(KeelLmdbCursor *c) {
    *c->prev = c->next;
    if (c->next) c->next->prev = c->prev;
    mdb_cursor_close(c->cur);
    c->cur = NULL;
    c->valid = false;
}

static void close_txn_cursors(MDB_txn *txn) {
    for (KeelLmdbCursor *c = tls_lmdb_cursors, *next; c; c = next) {
        next = c->next;
        if (c->txn == txn) detach_lmdb_cursor(c);
    }
}

// Writes may relocate data behind the last position returned by LMDB.
static bool lmdb_cursor_has_value(KeelLmdbCursor *c) {
    if (c->valid && c->revision != tls_lmdb_revision) {
        c->valid = mdb_cursor_get(c->cur, &c->k, &c->v, MDB_GET_CURRENT) == 0;
        c->revision = tls_lmdb_revision;
    }
    return c->valid;
}

int64_t keel_lmdb_env_open(KeelStr path, int64_t max_dbs, int64_t map_size) {
    if (path.len <= 0) return 0;
    keel_fs_mkdir_all(path);
    const char *p = keel_str_to_cstr(path);
    MDB_env *env = NULL;
    if (mdb_env_create(&env) != 0 || !env) return 0;
    if (max_dbs > 0) mdb_env_set_maxdbs(env, (MDB_dbi)max_dbs);
    mdb_env_set_maxreaders(env, 1024);
    if (map_size > 0) mdb_env_set_mapsize(env, (size_t)map_size);
    /* MDB_NOTLS allows fiber migration & concurrent RO txns across workers; full ACID sync kept ON */
    int rc = mdb_env_open(env, p, MDB_NOTLS, 0644);
    if (rc != 0) {
        mdb_env_close(env);
        return 0;
    }
    return (int64_t)(uintptr_t)env;
}

void keel_lmdb_env_close(int64_t env) {
    if (env) mdb_env_close((MDB_env *)(uintptr_t)env);
}

int64_t keel_lmdb_env_set_mapsize(int64_t env, int64_t map_size) {
    if (!env || map_size <= 0) return -1;
    return (int64_t)mdb_env_set_mapsize((MDB_env *)(uintptr_t)env, (size_t)map_size);
}

int64_t keel_lmdb_txn_begin(int64_t env, bool readonly) {
    if (!env) return 0;
    MDB_txn *txn = NULL;
    int rc = mdb_txn_begin((MDB_env *)(uintptr_t)env, NULL, readonly ? MDB_RDONLY : 0, &txn);
    if (rc != 0 || !txn) return 0;
    return (int64_t)(uintptr_t)txn;
}

int64_t keel_lmdb_txn_commit(int64_t txn) {
    if (!txn) return -1;
    close_txn_cursors((MDB_txn *)(uintptr_t)txn);
    return (int64_t)mdb_txn_commit((MDB_txn *)(uintptr_t)txn);
}

void keel_lmdb_txn_abort(int64_t txn) {
    if (!txn) return;
    close_txn_cursors((MDB_txn *)(uintptr_t)txn);
    mdb_txn_abort((MDB_txn *)(uintptr_t)txn);
}

int64_t keel_lmdb_dbi_open(int64_t txn, KeelStr name, bool create) {
    if (!txn) return -1;
    const char *nm = (name.len > 0) ? keel_str_to_cstr(name) : NULL;
    MDB_dbi dbi = 0;
    if (create) tls_lmdb_revision++;
    int rc = mdb_dbi_open((MDB_txn *)(uintptr_t)txn, nm, create ? MDB_CREATE : 0, &dbi);
    if (rc != 0) return -1;
    return (int64_t)dbi;
}

bool keel_lmdb_get(int64_t txn, int64_t dbi, KeelStr key, KeelStr *out) {
    if (!txn || dbi < 0) return false;
    MDB_val k = { .mv_size = (size_t)key.len, .mv_data = (void *)key.ptr };
    MDB_val v = { 0, NULL };
    int rc = mdb_get((MDB_txn *)(uintptr_t)txn, (MDB_dbi)dbi, &k, &v);
    if (rc != 0) return false;
    *out = (KeelStr){ .ptr = (const char *)v.mv_data, .len = (int64_t)v.mv_size };
    return true;
}

int64_t keel_lmdb_put(int64_t txn, int64_t dbi, KeelStr key, KeelStr val, bool append) {
    if (!txn || dbi < 0) return -1;
    MDB_val k = { .mv_size = (size_t)key.len, .mv_data = (void *)key.ptr };
    MDB_val v = { .mv_size = (size_t)val.len, .mv_data = (void *)val.ptr };
    tls_lmdb_revision++;
    return (int64_t)mdb_put((MDB_txn *)(uintptr_t)txn, (MDB_dbi)dbi, &k, &v, append ? MDB_APPEND : 0);
}

int64_t keel_lmdb_del(int64_t txn, int64_t dbi, KeelStr key) {
    if (!txn || dbi < 0) return -1;
    MDB_val k = { .mv_size = (size_t)key.len, .mv_data = (void *)key.ptr };
    tls_lmdb_revision++;
    return (int64_t)mdb_del((MDB_txn *)(uintptr_t)txn, (MDB_dbi)dbi, &k, NULL);
}

int64_t keel_lmdb_drop(int64_t txn, int64_t dbi, bool delete_db) {
    if (!txn || dbi < 0) return -1;
    tls_lmdb_revision++;
    return (int64_t)mdb_drop((MDB_txn *)(uintptr_t)txn, (MDB_dbi)dbi, delete_db ? 1 : 0);
}

int64_t keel_lmdb_stat_entries(int64_t txn, int64_t dbi) {
    if (!txn || dbi < 0) return 0;
    MDB_stat st;
    if (mdb_stat((MDB_txn *)(uintptr_t)txn, (MDB_dbi)dbi, &st) != 0) return 0;
    return (int64_t)st.ms_entries;
}

int64_t keel_lmdb_stat_bytes(int64_t txn, int64_t dbi) {
    if (!txn || dbi < 0) return 0;
    MDB_stat st;
    if (mdb_stat((MDB_txn *)(uintptr_t)txn, (MDB_dbi)dbi, &st) != 0) return 0;
    return (int64_t)((st.ms_branch_pages + st.ms_leaf_pages + st.ms_overflow_pages) * (size_t)st.ms_psize);
}

int64_t keel_lmdb_cursor_open(int64_t txn, int64_t dbi) {
    if (!txn || dbi < 0) return 0;
    MDB_cursor *mc = NULL;
    if (mdb_cursor_open((MDB_txn *)(uintptr_t)txn, (MDB_dbi)dbi, &mc) != 0 || !mc) return 0;
    KeelLmdbCursor *c = NULL;
    if (tls_lmdb_cur_used != ~0ULL) {
        int slot = __builtin_ctzll(~tls_lmdb_cur_used);
        tls_lmdb_cur_used |= (1ULL << slot);
        c = &tls_lmdb_cur_pool[slot];
        c->pooled = true;
    } else {
        c = (KeelLmdbCursor *)malloc(sizeof(KeelLmdbCursor));
        if (!c) { mdb_cursor_close(mc); return 0; }
        c->pooled = false;
    }
    c->txn = (MDB_txn *)(uintptr_t)txn;
    c->next = tls_lmdb_cursors;
    c->prev = &tls_lmdb_cursors;
    if (c->next) c->next->prev = &c->next;
    tls_lmdb_cursors = c;
    c->cur = mc;
    c->k.mv_size = 0; c->k.mv_data = NULL;
    c->v.mv_size = 0; c->v.mv_data = NULL;
    c->valid = false;
    return (int64_t)(uintptr_t)c;
}

void keel_lmdb_cursor_close(int64_t cur) {
    if (!cur) return;
    KeelLmdbCursor *c = (KeelLmdbCursor *)(uintptr_t)cur;
    if (c->cur) detach_lmdb_cursor(c);
    if (c->pooled) {
        ptrdiff_t slot = c - tls_lmdb_cur_pool;
        if (slot >= 0 && slot < KEEL_LMDB_CUR_POOL) {
            tls_lmdb_cur_used &= ~(1ULL << slot);
        }
    } else {
        free(c);
    }
}

bool keel_lmdb_cursor_op(int64_t cur, int64_t op, KeelStr key) {
    if (!cur) return false;
    KeelLmdbCursor *c = (KeelLmdbCursor *)(uintptr_t)cur;
    if (!c->cur) return false;
    MDB_cursor_op mop = MDB_NEXT;
    if (op == 0) mop = MDB_FIRST;
    else if (op == 1) mop = MDB_LAST;
    else if (op == 2) mop = MDB_NEXT;
    else if (op == 3) mop = MDB_PREV;
    else if (op == 4) { mop = MDB_SET_RANGE; c->k.mv_size = (size_t)key.len; c->k.mv_data = (void *)key.ptr; }
    else if (op == 5) { mop = MDB_SET; c->k.mv_size = (size_t)key.len; c->k.mv_data = (void *)key.ptr; }
    int rc = mdb_cursor_get(c->cur, &c->k, &c->v, mop);
    c->revision = tls_lmdb_revision;
    c->valid = (rc == 0);
    return c->valid;
}

KeelStr keel_lmdb_cursor_key(int64_t cur) {
    if (!cur) return KEEL_STR("");
    KeelLmdbCursor *c = (KeelLmdbCursor *)(uintptr_t)cur;
    if (!lmdb_cursor_has_value(c)) return KEEL_STR("");
    return (KeelStr){ .ptr = (const char *)c->k.mv_data, .len = (int64_t)c->k.mv_size };
}

KeelStr keel_lmdb_cursor_val(int64_t cur) {
    if (!cur) return KEEL_STR("");
    KeelLmdbCursor *c = (KeelLmdbCursor *)(uintptr_t)cur;
    if (!lmdb_cursor_has_value(c)) return KEEL_STR("");
    return (KeelStr){ .ptr = (const char *)c->v.mv_data, .len = (int64_t)c->v.mv_size };
}

/* =========================================================================
 * Hardware-Accelerated AEGIS-128L-128 MAC/Checksum (zero key, zero nonce)
 * ========================================================================= */

#if defined(__aarch64__)
static inline uint8x16_t aegis_aes_round(uint8x16_t state, uint8x16_t rk) {
    return veorq_u8(vaesmcq_u8(vaeseq_u8(state, vdupq_n_u8(0))), rk);
}

static inline void aegis_update_8(uint8x16_t s[8], uint8x16_t d1, uint8x16_t d2) {
    uint8x16_t tmp = s[7];
    s[7] = aegis_aes_round(s[6], s[7]);
    s[6] = aegis_aes_round(s[5], s[6]);
    s[5] = aegis_aes_round(s[4], s[5]);
    s[4] = veorq_u8(aegis_aes_round(s[3], s[4]), d2);
    s[3] = aegis_aes_round(s[2], s[3]);
    s[2] = aegis_aes_round(s[1], s[2]);
    s[1] = aegis_aes_round(s[0], s[1]);
    s[0] = veorq_u8(aegis_aes_round(tmp, s[0]), d1);
}

static pthread_once_t g_aegis_once = PTHREAD_ONCE_INIT;
static uint8x16_t g_aegis_seed[8];

static void aegis_init_seed(void) {
    static const uint8_t c1_bytes[16] = {
        0xdb, 0x3d, 0x18, 0x55, 0x6d, 0xc2, 0x2f, 0xf1,
        0x20, 0x11, 0x31, 0x42, 0x73, 0xb5, 0x28, 0xdd,
    };
    static const uint8_t c2_bytes[16] = {
        0x00, 0x01, 0x01, 0x02, 0x03, 0x05, 0x08, 0x0d,
        0x15, 0x22, 0x37, 0x59, 0x90, 0xe9, 0x79, 0x62,
    };
    uint8x16_t zero = vdupq_n_u8(0);
    uint8x16_t c1 = vld1q_u8(c1_bytes);
    uint8x16_t c2 = vld1q_u8(c2_bytes);
    uint8x16_t s[8] = { zero, c1, c2, c1, zero, c2, c1, c2 };
    for (int i = 0; i < 10; i++) {
        aegis_update_8(s, zero, zero);
    }
    for (int i = 0; i < 8; i++) g_aegis_seed[i] = s[i];
}

int64_t keel_crypto_aegis128l(KeelStr data, int64_t *out_hi) {
    pthread_once(&g_aegis_once, aegis_init_seed);
    uint8x16_t s[8];
    for (int i = 0; i < 8; i++) s[i] = g_aegis_seed[i];

    const uint8_t *p = (const uint8_t *)data.ptr;
    size_t len = data.len > 0 ? (size_t)data.len : 0;
    size_t i = 0;
    size_t end = len & ~(size_t)31;
    while (i < end) {
        uint8x16_t m0 = vld1q_u8(p + i);
        uint8x16_t m1 = vld1q_u8(p + i + 16);
        aegis_update_8(s, m0, m1);
        i += 32;
    }
    if (i < len) {
        uint8_t tail[32];
        memset(tail, 0, sizeof(tail));
        memcpy(tail, p + i, len - i);
        aegis_update_8(s, vld1q_u8(tail), vld1q_u8(tail + 16));
    }

    uint64_t sizes[2] = { (uint64_t)len * 8ULL, 0ULL };
    uint8x16_t tmp = veorq_u8(vld1q_u8((const uint8_t *)sizes), s[2]);
    for (int r = 0; r < 7; r++) {
        aegis_update_8(s, tmp, tmp);
    }

    uint8x16_t tag = veorq_u8(
        veorq_u8(veorq_u8(s[0], s[1]), veorq_u8(s[2], s[3])),
        veorq_u8(veorq_u8(s[4], s[5]), s[6])
    );
    uint64_t out[2];
    vst1q_u8((uint8_t *)out, tag);
    if (out_hi) *out_hi = (int64_t)out[1];
    return (int64_t)out[0];
}
#else
int64_t keel_crypto_aegis128l(KeelStr data, int64_t *out_hi) {
    (void)data;
    if (out_hi) *out_hi = 0;
    keel_trap("AEGIS-128L requires ARM64 hardware AES");
}
#endif

/* =========================================================================
 * 4 KiB-Aligned Mutable Byte Slab (std.bytes.ByteSlab)
 * ========================================================================= */

int64_t keel_slab_new(int64_t cap) {
    if (cap < 4096) cap = 4096;
    size_t aligned_cap = (((size_t)cap + 4095ULL) & ~4095ULL);
    KeelByteSlab *s = (KeelByteSlab *)malloc(sizeof(KeelByteSlab));
    if (!s) keel_trap("out of memory");
    void *ptr = NULL;
    if (posix_memalign(&ptr, 4096, aligned_cap) != 0 || !ptr) {
        free(s);
        keel_trap("out of memory");
    }
    memset(ptr, 0, aligned_cap);
    s->ptr = (uint8_t *)ptr;
    s->len = 0;
    s->cap = (int64_t)aligned_cap;
    s->refcount = 1;
    return (int64_t)(uintptr_t)s;
}

static void keel_slab_retain(int64_t h) {
    if (!h) return;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    __atomic_add_fetch(&s->refcount, 1, __ATOMIC_RELAXED);
}

void keel_slab_free(int64_t h) {
    if (!h) return;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (__atomic_sub_fetch(&s->refcount, 1, __ATOMIC_ACQ_REL) == 0) {
        free(s->ptr);
        free(s);
    }
}

void keel_slab_zero(int64_t h, int64_t off, int64_t len) {
    if (!h || len <= 0) return;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (off < 0 || off + len > s->cap) keel_bounds_trap();
    memset(s->ptr + off, 0, (size_t)len);
}

void keel_slab_copy_from(int64_t h, int64_t dst_off, KeelStr src) {
    if (!h || src.len <= 0) return;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (dst_off < 0 || dst_off + src.len > s->cap) keel_bounds_trap();
    memcpy(s->ptr + dst_off, src.ptr, (size_t)src.len);
}

void keel_slab_copy_slab(int64_t dst_h, int64_t dst_off, int64_t src_h, int64_t src_off, int64_t len) {
    if (!dst_h || !src_h || len <= 0) return;
    KeelByteSlab *d = (KeelByteSlab *)(uintptr_t)dst_h;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)src_h;
    if (dst_off < 0 || dst_off + len > d->cap) keel_bounds_trap();
    if (src_off < 0 || src_off + len > s->cap) keel_bounds_trap();
    memmove(d->ptr + dst_off, s->ptr + src_off, (size_t)len);
}

static bool pwrite_all_fd(int fd, const uint8_t *buf, size_t len, off_t file_off) {
    size_t written = 0;
    while (written < len) {
        ssize_t n = pwrite(fd, buf + written, len - written, file_off + (off_t)written);
        if (n > 0) {
            written += (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            return false;
        }
    }
    return true;
}

static bool pread_all_fd(int fd, uint8_t *buf, size_t len, off_t file_off) {
    size_t got = 0;
    while (got < len) {
        ssize_t n = pread(fd, buf + got, len - got, file_off + (off_t)got);
        if (n > 0) {
            got += (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            return false;
        }
    }
    return true;
}

bool keel_slab_pwrite_fd(int64_t h, int64_t fd, int64_t file_off, int64_t off, int64_t len) {
    if (!h || fd < 0 || len < 0 || file_off < 0) return false;
    if (len == 0) return true;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (off < 0 || off + len > s->cap) keel_bounds_trap();
    return pwrite_all_fd((int)fd, s->ptr + off, (size_t)len, (off_t)file_off);
}

bool keel_slab_pread_fd(int64_t h, int64_t fd, int64_t file_off, int64_t off, int64_t len) {
    if (!h || fd < 0 || len < 0 || file_off < 0) return false;
    if (len == 0) return true;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (off < 0 || off + len > s->cap) keel_bounds_trap();
    return pread_all_fd((int)fd, s->ptr + off, (size_t)len, (off_t)file_off);
}

/* =========================================================================
 * Direct Positioned Block File I/O (F_NOCACHE, F_FULLFSYNC, flock, F_PREALLOCATE)
 * ========================================================================= */

static bool darwin_full_fsync(int fd) {
#ifdef F_FULLFSYNC
    if (fcntl(fd, F_FULLFSYNC, 1) == 0) return true;
    if (errno == ENOTSUP || errno == EINVAL) {
        return fsync(fd) == 0;
    }
    return false;
#else
    return fsync(fd) == 0;
#endif
}

int64_t keel_fs_direct_open(KeelStr path, bool create, int64_t size_min, bool direct_io) {
    if (path.len <= 0 || size_min < 0) return -1;
    const char *full = keel_str_to_cstr(path);
    const char *slash = strrchr(full, '/');
    char dir_buf[PATH_MAX];
    const char *base = full;
    if (slash) {
        size_t dlen = (size_t)(slash - full);
        if (dlen == 0) {
            dir_buf[0] = '/';
            dir_buf[1] = '\0';
        } else {
            if (dlen >= sizeof(dir_buf)) return -1;
            memcpy(dir_buf, full, dlen);
            dir_buf[dlen] = '\0';
        }
        base = slash + 1;
    } else {
        dir_buf[0] = '.';
        dir_buf[1] = '\0';
    }
    if (*base == '\0') return -1;

    int dir_fd = open(dir_buf, O_RDONLY | O_CLOEXEC);
    if (dir_fd < 0) return -1;

    int flags = O_RDWR | O_CLOEXEC;
    mode_t mode = 0;
    if (create) {
        flags |= O_CREAT | O_EXCL;
        mode = 0600;
    }
    int fd = openat(dir_fd, base, flags, mode);
    if (fd < 0) {
        close(dir_fd);
        return -1;
    }

#ifdef F_NOCACHE
    if (direct_io) {
        if (fcntl(fd, F_NOCACHE, 1) != 0) {
            close(fd);
            close(dir_fd);
            return -1;
        }
    }
#else
    (void)direct_io;
#endif

    if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
        close(fd);
        close(dir_fd);
        return -1;
    }

    if (create && size_min > 0) {
#ifdef F_PREALLOCATE
        fstore_t store;
        store.fst_flags = F_ALLOCATECONTIG | F_ALLOCATEALL;
        store.fst_posmode = F_PEOFPOSMODE;
        store.fst_offset = 0;
        store.fst_length = (off_t)size_min;
        store.fst_bytesalloc = 0;
        if (fcntl(fd, F_PREALLOCATE, &store) != 0) {
            store.fst_flags = F_ALLOCATEALL;
            if (fcntl(fd, F_PREALLOCATE, &store) != 0 &&
                errno != ENOTSUP && errno != EINVAL) {
                close(fd);
                close(dir_fd);
                return -1;
            }
        }
#endif
        if (ftruncate(fd, (off_t)size_min) != 0) {
            close(fd);
            close(dir_fd);
            return -1;
        }
    }

    if (!darwin_full_fsync(fd) || !darwin_full_fsync(dir_fd)) {
        close(fd);
        close(dir_fd);
        return -1;
    }
    close(dir_fd);

    struct stat st;
    if (fstat(fd, &st) != 0 || (int64_t)st.st_size < size_min) {
        close(fd);
        return -1;
    }
    return (int64_t)fd;
}

bool keel_fs_direct_pwrite_zeros(int64_t fd, int64_t offset, int64_t len) {
    if (fd < 0 || offset < 0 || len < 0) return false;
    if (len == 0) return true;
    static _Alignas(4096) uint8_t zero_chunk[524288];
    int64_t rem = len;
    int64_t pos = offset;
    while (rem > 0) {
        size_t chunk = (size_t)(rem > (int64_t)sizeof(zero_chunk) ? (int64_t)sizeof(zero_chunk) : rem);
        if (!pwrite_all_fd((int)fd, zero_chunk, chunk, (off_t)pos)) return false;
        pos += (int64_t)chunk;
        rem -= (int64_t)chunk;
    }
    return true;
}

bool keel_fs_direct_full_fsync(int64_t fd) {
    if (fd < 0) return false;
    return darwin_full_fsync((int)fd);
}

int64_t keel_fs_direct_fsize(int64_t fd) {
    if (fd < 0) return -1;
    struct stat st;
    if (fstat((int)fd, &st) != 0) return -1;
    return (int64_t)st.st_size;
}

bool keel_fs_direct_ftruncate(int64_t fd, int64_t size) {
    if (fd < 0 || size < 0) return false;
    return ftruncate((int)fd, (off_t)size) == 0;
}

void keel_fs_direct_close(int64_t fd) {
    if (fd >= 0) close((int)fd);
}

static _Thread_local uint8_t *tls_io_bounce = NULL;
static _Thread_local size_t tls_io_bounce_cap = 0;

static uint8_t *ensure_io_bounce(size_t need) {
    size_t aligned = (need + 4095ULL) & ~4095ULL;
    if (aligned < 4096) aligned = 4096;
    if (tls_io_bounce_cap < aligned) {
        void *p = NULL;
        if (posix_memalign(&p, 4096, aligned) != 0 || !p) keel_trap("out of memory");
        free(tls_io_bounce);
        tls_io_bounce = (uint8_t *)p;
        tls_io_bounce_cap = aligned;
    }
    return tls_io_bounce;
}

KeelStr keel_fs_direct_pread_str(int64_t fd, int64_t offset, int64_t len) {
    if (fd < 0 || offset < 0 || len <= 0) return KEEL_STR("");
    uint8_t *tmp = ensure_io_bounce((size_t)len);
    size_t read_len = ((size_t)len + 4095ULL) & ~4095ULL;
    if (!pread_all_fd((int)fd, tmp, read_len, (off_t)offset)) {
        if (!pread_all_fd((int)fd, tmp, (size_t)len, (off_t)offset)) return KEEL_STR("");
    }
    char *out = (char *)keel_alloc((size_t)len + 1);
    memcpy(out, tmp, (size_t)len);
    out[len] = '\0';
    return (KeelStr){ .ptr = out, .len = len };
}

bool keel_fs_direct_pwrite_str(int64_t fd, int64_t offset, KeelStr data) {
    if (fd < 0 || offset < 0 || data.len < 0) return false;
    if (data.len == 0) return true;
    if (((uintptr_t)data.ptr & 4095ULL) == 0 && (data.len & 4095LL) == 0) {
        return pwrite_all_fd((int)fd, (const uint8_t *)data.ptr, (size_t)data.len, (off_t)offset);
    }
    size_t aligned = ((size_t)data.len + 4095ULL) & ~4095ULL;
    uint8_t *tmp = ensure_io_bounce(aligned);
    memcpy(tmp, data.ptr, (size_t)data.len);
    if (aligned > (size_t)data.len) {
        memset(tmp + data.len, 0, aligned - (size_t)data.len);
    }
    return pwrite_all_fd((int)fd, tmp, aligned, (off_t)offset);
}

/* =========================================================================
 * Bound-Port Fiber Server, Timed Connect, OS Thread Spawn, Stdout Flush
 * ========================================================================= */

void keel_net_set_sockbuf(int64_t fd, int64_t bytes) {
    if (fd < 0) return;
    int sz = (int)bytes;
    int one = 1;
    setsockopt((int)fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
#ifdef SO_NOSIGPIPE
    setsockopt((int)fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
#endif
    if (sz > 0) {
        setsockopt((int)fd, SOL_SOCKET, SO_RCVBUF, &sz, sizeof(sz));
        setsockopt((int)fd, SOL_SOCKET, SO_SNDBUF, &sz, sizeof(sz));
    }
}

int64_t keel_net_connect_timeout(KeelStr host, int64_t port, int64_t timeout_ms) {
    const char *h = keel_str_to_cstr(host);
    char port_str[32];
    snprintf(port_str, sizeof(port_str), "%lld", (long long)port);
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(h, port_str, &hints, &res) != 0 || !res) return -1;
    int fd = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
    if (fd < 0) { freeaddrinfo(res); return -1; }
    set_nonblocking(fd);
    keel_net_set_sockbuf(fd, 4 * 1024 * 1024);
    int rc = connect(fd, res->ai_addr, res->ai_addrlen);
    freeaddrinfo(res);
    if (rc < 0) {
        if (errno != EINPROGRESS) { close(fd); return -1; }
        struct pollfd pfd = { .fd = fd, .events = POLLOUT };
        int pr = poll(&pfd, 1, (int)(timeout_ms > 0 ? timeout_ms : 1000));
        if (pr <= 0) { close(fd); return -1; }
        int so_err = 0;
        socklen_t slen = sizeof(so_err);
        getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_err, &slen);
        if (so_err != 0) { close(fd); return -1; }
    }
    return (int64_t)fd;
}

int64_t keel_net_serve_bound(KeelStr host, int64_t port, int64_t workers,
                             KeelClosure on_ready, KeelClosure handler, bool watch_stdin) {
    pthread_once(&guard_handler_once, install_guard_handler);
    signal(SIGPIPE, SIG_IGN);
    atomic_store(&g_server_stop, false);

    if (workers <= 0) workers = keel_perf_cpu_count();
    if (workers < 1) workers = 1;
    if (workers > 64) workers = 64;

    char host_buf[128];
    size_t hlen = (size_t)host.len < sizeof(host_buf) - 1 ? (size_t)host.len : sizeof(host_buf) - 1;
    if (hlen > 0) memcpy(host_buf, host.ptr, hlen);
    host_buf[hlen] = '\0';

    int lfd = make_listen_socket(host_buf, (int)port);
    if (lfd < 0) {
        fprintf(stderr, "keel net: failed to bind %s:%lld: %s\n",
                host_buf, (long long)port, strerror(errno));
        return -1;
    }

    struct sockaddr_in bound_sin;
    socklen_t bound_len = sizeof(bound_sin);
    int bound_port = (int)port;
    if (getsockname(lfd, (struct sockaddr *)&bound_sin, &bound_len) == 0) {
        bound_port = (int)ntohs(bound_sin.sin_port);
    }

    KeelClosure cl = handler;
    pthread_t *threads = (pthread_t *)calloc((size_t)workers, sizeof(pthread_t));
    WorkerArgs *args = (WorkerArgs *)calloc((size_t)workers, sizeof(WorkerArgs));

    for (int64_t i = 0; i < workers; i++) {
        int pfd[2];
        if (pipe(pfd) != 0) {
            close(lfd);
            free(threads);
            free(args);
            return -1;
        }
        set_nonblocking(pfd[0]);
        args[i].notify_r = pfd[0];
        args[i].notify_w = pfd[1];
        args[i].handler = net_serve_fn_bridge;
        args[i].user_ctx = (void *)&cl;
        args[i].worker_id = (int)i;
        pthread_create(&threads[i], NULL, worker_thread_main, &args[i]);
    }

    if (on_ready.fn) {
        KeelNetConnFn rfn = (KeelNetConnFn)on_ready.fn;
        rfn(on_ready.env, (int64_t)bound_port);
        fflush(stdout);
    }

    int akq = kqueue();
    struct kevent aevs[2];
    int naev = 0;
    EV_SET(&aevs[naev++], (uintptr_t)lfd, EVFILT_READ, EV_ADD, 0, 0, NULL);
    if (watch_stdin) {
        set_nonblocking(STDIN_FILENO);
        EV_SET(&aevs[naev++], (uintptr_t)STDIN_FILENO, EVFILT_READ, EV_ADD, 0, 0, NULL);
    }
    kevent(akq, aevs, naev, NULL, 0, NULL);

    struct kevent out_ev[4];
    struct timespec ats = { .tv_sec = 0, .tv_nsec = 50 * 1000000LL };
    uint64_t rr = 0;

    while (!atomic_load(&g_server_stop)) {
        int nev = kevent(akq, NULL, 0, out_ev, 4, &ats);
        if (nev <= 0) continue;
        for (int e = 0; e < nev; e++) {
            if (watch_stdin && (int)out_ev[e].ident == STDIN_FILENO) {
                char buf[64];
                ssize_t nr = read(STDIN_FILENO, buf, sizeof(buf));
                if (nr == 0 || (out_ev[e].flags & EV_EOF)) {
                    atomic_store(&g_server_stop, true);
                    break;
                }
                continue;
            }
            for (;;) {
                struct sockaddr_storage addr;
                socklen_t alen = sizeof(addr);
                int cfd = accept(lfd, (struct sockaddr *)&addr, &alen);
                if (cfd < 0) {
                    if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                    if (errno == EINTR) continue;
                    break;
                }
                set_nonblocking(cfd);
                keel_net_set_sockbuf(cfd, 4 * 1024 * 1024);
                int target = (int)(rr++ % (uint64_t)workers);
                if (write(args[target].notify_w, &cfd, sizeof(int)) != (ssize_t)sizeof(int)) {
                    close(cfd);
                }
            }
        }
    }

    close(akq);
    close(lfd);
    for (int64_t i = 0; i < workers; i++) close(args[i].notify_w);
    for (int64_t i = 0; i < workers; i++) pthread_join(threads[i], NULL);
    free(threads);
    free(args);
    return 0;
}

typedef struct {
    KeelClosure cl;
    int64_t arg;
} KeelThreadArgs;

static void *keel_bg_thread_main(void *vp) {
    KeelThreadArgs *ta = (KeelThreadArgs *)vp;
    KeelClosure cl = ta->cl;
    int64_t arg = ta->arg;
    free(ta);

    KeelCleanupStack cs;
    memset(&cs, 0, sizeof(cs));
    keel_active_cleanups = &cs;

    if (cl.fn) {
        KeelNetConnFn fn = (KeelNetConnFn)cl.fn;
        fn(cl.env, arg);
    }

    keel_cleanup_unwind_to(0);
    keel_closure_release(cl);
    if (tls_root_inited) {
        keel_arena_destroy(&tls_root_task.arena);
        tls_root_inited = false;
        tls_task = NULL;
    }
    if (tls_io_bounce) {
        free(tls_io_bounce);
        tls_io_bounce = NULL;
        tls_io_bounce_cap = 0;
    }
    keel_active_cleanups = NULL;
    return NULL;
}

void keel_os_spawn_thread(KeelClosure fn, int64_t arg) {
    KeelThreadArgs *ta = (KeelThreadArgs *)malloc(sizeof(KeelThreadArgs));
    if (!ta) keel_trap("out of memory");
    keel_closure_retain(fn);
    ta->cl = fn;
    ta->arg = arg;
    pthread_t th;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    if (pthread_create(&th, &attr, keel_bg_thread_main, ta) != 0) {
        keel_closure_release(fn);
        free(ta);
    }
    pthread_attr_destroy(&attr);
}

void keel_stdout_flush(void) {
    fflush(stdout);
}

/* =========================================================================
 * Native U128 String Formatting
 * ========================================================================= */

KeelStr keel_str_from_u128(KeelU128 v) {
    char tmp[48];
    int pos = 47;
    tmp[pos] = '\0';
    if (v == 0) {
        tmp[--pos] = '0';
    } else {
        while (v > 0) {
            tmp[--pos] = (char)('0' + (int)(v % 10));
            v /= 10;
        }
    }
    int len = 47 - pos;
    char *out = (char *)keel_alloc((size_t)len + 1);
    memcpy(out, tmp + pos, (size_t)len + 1);
    return (KeelStr){ .ptr = out, .len = (int64_t)len };
}

/* =========================================================================
 * Fiber-Integrated Non-Blocking Async Direct I/O & Concurrent IoBatch Pool
 * ========================================================================= */

enum {
    KEEL_AIO_PREAD = 1,
    KEEL_AIO_PWRITE = 2,
    KEEL_AIO_FSYNC = 3
};

typedef struct KeelAsyncWaiter {
    _Atomic int32_t remaining;
    _Atomic bool all_ok;
    KeelSched *sched;
    KeelFiber *fiber;
    pthread_mutex_t mu;
    pthread_cond_t cv;
    bool use_cond;
    bool signaled;
} KeelAsyncWaiter;

typedef struct KeelAsyncOp {
    int kind;
    int fd;
    uint8_t *buf;
    size_t len;
    off_t file_off;
    int64_t slab_h;
    bool ok;
    KeelAsyncWaiter *waiter;
    struct KeelAsyncOp *next;
} KeelAsyncOp;

#define KEEL_AIO_WORKERS 4
static pthread_once_t g_aio_once = PTHREAD_ONCE_INIT;
static _Atomic int32_t g_aio_workers_started = 0;
static pthread_mutex_t g_aio_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_aio_cv = PTHREAD_COND_INITIALIZER;
static KeelAsyncOp *g_aio_head = NULL;
static KeelAsyncOp *g_aio_tail = NULL;

static void sched_wake_async_fiber(KeelSched *s, KeelFiber *f) {
    pthread_mutex_lock(&s->wake_mu);
    f->next_wake = NULL;
    if (s->wake_tail) s->wake_tail->next_wake = f;
    else s->wake_head = f;
    s->wake_tail = f;
    atomic_store_explicit(&s->wake_pending, true, memory_order_release);
    pthread_mutex_unlock(&s->wake_mu);
    if (s->kq >= 0) {
        struct kevent uev;
        EV_SET(&uev, 1, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
        kevent(s->kq, &uev, 1, NULL, 0, NULL);
    }
}

static bool keel_aio_exec_one(const KeelAsyncOp *op) {
    if (op->kind == KEEL_AIO_PREAD) {
        return pread_all_fd(op->fd, op->buf, op->len, op->file_off);
    } else if (op->kind == KEEL_AIO_PWRITE) {
        return pwrite_all_fd(op->fd, op->buf, op->len, op->file_off);
    } else if (op->kind == KEEL_AIO_FSYNC) {
        return darwin_full_fsync(op->fd);
    }
    return false;
}

static void *keel_aio_worker_main(void *arg) {
    (void)arg;
    for (;;) {
        pthread_mutex_lock(&g_aio_mu);
        while (!g_aio_head) {
            pthread_cond_wait(&g_aio_cv, &g_aio_mu);
        }
        KeelAsyncOp *op = g_aio_head;
        g_aio_head = op->next;
        if (!g_aio_head) g_aio_tail = NULL;
        pthread_mutex_unlock(&g_aio_mu);

        bool ok = keel_aio_exec_one(op);
        op->ok = ok;
        if (op->slab_h) {
            keel_slab_free(op->slab_h);
            op->slab_h = 0;
        }
        KeelAsyncWaiter *w = op->waiter;
        if (!ok) {
            atomic_store_explicit(&w->all_ok, false, memory_order_release);
        }
        if (atomic_fetch_sub_explicit(&w->remaining, 1, memory_order_acq_rel) == 1) {
            if (w->sched && w->fiber) {
                KeelSched *ws = w->sched;
                sched_wake_async_fiber(ws, w->fiber);
                atomic_fetch_sub_explicit(&ws->aio_pending, 1, memory_order_acq_rel);
            } else if (w->use_cond) {
                pthread_mutex_lock(&w->mu);
                w->signaled = true;
                pthread_cond_signal(&w->cv);
                pthread_mutex_unlock(&w->mu);
            }
        }
    }
    return NULL;
}

static void keel_aio_init_once(void) {
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    int started = 0;
    for (int i = 0; i < KEEL_AIO_WORKERS; i++) {
        pthread_t th;
        if (pthread_create(&th, &attr, keel_aio_worker_main, NULL) == 0) {
            started++;
        }
    }
    pthread_attr_destroy(&attr);
    atomic_store_explicit(&g_aio_workers_started, started, memory_order_release);
}

static bool keel_aio_exec_inline_all(KeelAsyncOp *ops, int count) {
    bool all_ok = true;
    for (int i = 0; i < count; i++) {
        ops[i].ok = keel_aio_exec_one(&ops[i]);
        if (ops[i].slab_h) {
            keel_slab_free(ops[i].slab_h);
            ops[i].slab_h = 0;
        }
        if (!ops[i].ok) all_ok = false;
    }
    return all_ok;
}

static bool keel_aio_submit_and_wait(KeelAsyncOp *ops, int count) {
    if (count <= 0) return true;
    KeelSched *s = tls_sched;
    /* Force synchronous execution once the scheduler is stopping so shutdown
     * destructors/defers can never enqueue async I/O after the shutdown drain. */
    if (s && s->stopping) {
        return keel_aio_exec_inline_all(ops, count);
    }
    KeelTask *ct = cur_task();
    /* Never yield a fiber to sibling fibers on the same OS thread while holding
     * a pthread mutex/rwlock (`held_lock_count > 0`), which could deadlock if a
     * sibling fiber attempts to lock the same non-recursive mutex. Multi-op
     * IoBatches still execute concurrently across the async worker pool via condvar. */
    KeelFiber *f = (s && s->current && (!ct || ct->held_lock_count == 0)) ? s->current : NULL;

    /* Fast path: single op on a non-fiber OS thread avoids pthread wakeup overhead */
    if (!f && count == 1) {
        return keel_aio_exec_inline_all(ops, 1);
    }

    pthread_once(&g_aio_once, keel_aio_init_once);
    /* Fallback: if no async worker threads could be created, execute inline instead of hanging */
    if (atomic_load_explicit(&g_aio_workers_started, memory_order_acquire) <= 0) {
        return keel_aio_exec_inline_all(ops, count);
    }

    KeelAsyncWaiter waiter;
    atomic_init(&waiter.remaining, count);
    atomic_init(&waiter.all_ok, true);
    waiter.sched = f ? s : NULL;
    waiter.fiber = f;
    waiter.use_cond = (f == NULL);
    waiter.signaled = false;
    if (waiter.use_cond) {
        pthread_mutex_init(&waiter.mu, NULL);
        pthread_cond_init(&waiter.cv, NULL);
    }

    for (int i = 0; i < count; i++) {
        ops[i].ok = false;
        ops[i].waiter = &waiter;
        ops[i].next = (i + 1 < count) ? &ops[i + 1] : NULL;
    }

    if (f) {
        f->consec_reads = 0;
        f->state = FIBER_WAITING_ASYNC_IO;
        atomic_fetch_add_explicit(&s->aio_pending, 1, memory_order_acq_rel);
    }

    pthread_mutex_lock(&g_aio_mu);
    if (g_aio_tail) g_aio_tail->next = &ops[0];
    else g_aio_head = &ops[0];
    g_aio_tail = &ops[count - 1];
    if (count == 1) pthread_cond_signal(&g_aio_cv);
    else pthread_cond_broadcast(&g_aio_cv);
    pthread_mutex_unlock(&g_aio_mu);

    if (f) {
        sched_yield_current();
    } else {
        pthread_mutex_lock(&waiter.mu);
        while (!waiter.signaled) {
            pthread_cond_wait(&waiter.cv, &waiter.mu);
        }
        pthread_mutex_unlock(&waiter.mu);
        pthread_cond_destroy(&waiter.cv);
        pthread_mutex_destroy(&waiter.mu);
    }

    return atomic_load_explicit(&waiter.all_ok, memory_order_acquire);
}

bool keel_slab_pread_async(int64_t h, int64_t fd, int64_t file_off, int64_t off, int64_t len) {
    if (!h || fd < 0 || len < 0 || file_off < 0) return false;
    if (len == 0) return true;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (off < 0 || off + len > s->cap) keel_bounds_trap();
    keel_slab_retain(h);
    KeelAsyncOp op = {
        .kind = KEEL_AIO_PREAD,
        .fd = (int)fd,
        .buf = s->ptr + off,
        .len = (size_t)len,
        .file_off = (off_t)file_off,
        .slab_h = h,
        .ok = false,
        .waiter = NULL,
        .next = NULL
    };
    return keel_aio_submit_and_wait(&op, 1);
}

bool keel_slab_pwrite_async(int64_t h, int64_t fd, int64_t file_off, int64_t off, int64_t len) {
    if (!h || fd < 0 || len < 0 || file_off < 0) return false;
    if (len == 0) return true;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)h;
    if (off < 0 || off + len > s->cap) keel_bounds_trap();
    keel_slab_retain(h);
    KeelAsyncOp op = {
        .kind = KEEL_AIO_PWRITE,
        .fd = (int)fd,
        .buf = s->ptr + off,
        .len = (size_t)len,
        .file_off = (off_t)file_off,
        .slab_h = h,
        .ok = false,
        .waiter = NULL,
        .next = NULL
    };
    return keel_aio_submit_and_wait(&op, 1);
}

bool keel_fs_direct_full_fsync_async(int64_t fd) {
    if (fd < 0) return false;
    KeelAsyncOp op = {
        .kind = KEEL_AIO_FSYNC,
        .fd = (int)fd,
        .buf = NULL,
        .len = 0,
        .file_off = 0,
        .slab_h = 0,
        .ok = false,
        .waiter = NULL,
        .next = NULL
    };
    return keel_aio_submit_and_wait(&op, 1);
}

typedef struct KeelIoBatch {
    KeelAsyncOp *ops;
    bool *results;
    int cap;
    int len;
    int last_count;
    bool invalid;
} KeelIoBatch;

static void keel_iobatch_release_slabs(KeelIoBatch *b, int count) {
    for (int i = 0; i < count; i++) {
        if (b->ops[i].slab_h) {
            keel_slab_free(b->ops[i].slab_h);
            b->ops[i].slab_h = 0;
        }
    }
}

int64_t keel_iobatch_new(int64_t cap) {
    if (cap < 4) cap = 4;
    KeelIoBatch *b = (KeelIoBatch *)malloc(sizeof(KeelIoBatch));
    if (!b) keel_trap("out of memory");
    b->ops = (KeelAsyncOp *)malloc((size_t)cap * sizeof(KeelAsyncOp));
    b->results = (bool *)calloc((size_t)cap, sizeof(bool));
    if (!b->ops || !b->results) { free(b->ops); free(b->results); free(b); keel_trap("out of memory"); }
    b->cap = (int)cap;
    b->len = 0;
    b->last_count = 0;
    b->invalid = false;
    return (int64_t)(uintptr_t)b;
}

void keel_iobatch_reset(int64_t bh) {
    if (!bh) return;
    KeelIoBatch *b = (KeelIoBatch *)(uintptr_t)bh;
    keel_iobatch_release_slabs(b, b->len);
    b->len = 0;
    b->last_count = 0;
    b->invalid = false;
}

static void keel_iobatch_push(KeelIoBatch *b, KeelAsyncOp op) {
    if (b->len >= b->cap) {
        int nc = b->cap * 2;
        KeelAsyncOp *no = (KeelAsyncOp *)realloc(b->ops, (size_t)nc * sizeof(KeelAsyncOp));
        if (!no) keel_trap("out of memory");
        b->ops = no;
        bool *nr = (bool *)realloc(b->results, (size_t)nc * sizeof(bool));
        if (!nr) keel_trap("out of memory");
        b->results = nr;
        b->cap = nc;
    }
    b->ops[b->len++] = op;
}

void keel_iobatch_add_pread(int64_t bh, int64_t slab_h, int64_t fd, int64_t file_off, int64_t off, int64_t len) {
    if (!bh) return;
    KeelIoBatch *b = (KeelIoBatch *)(uintptr_t)bh;
    if (!slab_h || fd < 0 || len < 0 || file_off < 0) { b->invalid = true; return; }
    if (len == 0) return;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)slab_h;
    if (off < 0 || off + len > s->cap) keel_bounds_trap();
    keel_slab_retain(slab_h);
    KeelAsyncOp op = { KEEL_AIO_PREAD, (int)fd, s->ptr + off, (size_t)len, (off_t)file_off, slab_h, false, NULL, NULL };
    keel_iobatch_push(b, op);
}

void keel_iobatch_add_pwrite(int64_t bh, int64_t slab_h, int64_t fd, int64_t file_off, int64_t off, int64_t len) {
    if (!bh) return;
    KeelIoBatch *b = (KeelIoBatch *)(uintptr_t)bh;
    if (!slab_h || fd < 0 || len < 0 || file_off < 0) { b->invalid = true; return; }
    if (len == 0) return;
    KeelByteSlab *s = (KeelByteSlab *)(uintptr_t)slab_h;
    if (off < 0 || off + len > s->cap) keel_bounds_trap();
    keel_slab_retain(slab_h);
    KeelAsyncOp op = { KEEL_AIO_PWRITE, (int)fd, s->ptr + off, (size_t)len, (off_t)file_off, slab_h, false, NULL, NULL };
    keel_iobatch_push(b, op);
}

void keel_iobatch_add_fsync(int64_t bh, int64_t fd) {
    if (!bh) return;
    KeelIoBatch *b = (KeelIoBatch *)(uintptr_t)bh;
    if (fd < 0) { b->invalid = true; return; }
    KeelAsyncOp op = { KEEL_AIO_FSYNC, (int)fd, NULL, 0, 0, 0, false, NULL, NULL };
    keel_iobatch_push(b, op);
}

bool keel_iobatch_submit_wait(int64_t bh) {
    if (!bh) return false;
    KeelIoBatch *b = (KeelIoBatch *)(uintptr_t)bh;
    bool inv = b->invalid;
    int n = b->len;
    b->invalid = false;
    if (inv) {
        b->len = 0;
        b->last_count = 0;
        keel_iobatch_release_slabs(b, n);
        return false;
    }
    bool all_ok = keel_aio_submit_and_wait(b->ops, n);
    b->len = 0;
    b->last_count = n;
    for (int i = 0; i < n; i++) {
        b->results[i] = b->ops[i].ok;
    }
    keel_iobatch_release_slabs(b, n);
    return all_ok;
}

bool keel_iobatch_op_ok(int64_t bh, int64_t idx) {
    if (!bh) return false;
    KeelIoBatch *b = (KeelIoBatch *)(uintptr_t)bh;
    return idx >= 0 && idx < b->last_count && b->results[idx];
}

void keel_iobatch_free(int64_t bh) {
    if (!bh) return;
    KeelIoBatch *b = (KeelIoBatch *)(uintptr_t)bh;
    keel_iobatch_release_slabs(b, b->len);
    free(b->results);
    free(b->ops);
    free(b);
}




