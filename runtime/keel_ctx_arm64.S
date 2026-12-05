/*
 * Keel ARM64 (Apple Silicon / AAPCS64) fiber context switch.
 *
 * struct KeelCtx {
 *     uint64_t x19, x20;   // 0, 8
 *     uint64_t x21, x22;   // 16, 24
 *     uint64_t x23, x24;   // 32, 40
 *     uint64_t x25, x26;   // 48, 56
 *     uint64_t x27, x28;   // 64, 72
 *     uint64_t x29, x30;   // 80, 88 (fp, lr)
 *     uint64_t sp, _pad;   // 96, 104
 *     uint64_t d8, d9;     // 112, 120
 *     uint64_t d10, d11;   // 128, 136
 *     uint64_t d12, d13;   // 144, 152
 *     uint64_t d14, d15;   // 160, 168
 * }; // 176 bytes
 */

.text
.align 4

#if defined(__APPLE__)
#define SYM(name) _##name
#else
#define SYM(name) name
#endif

.globl SYM(keel_ctx_switch)
SYM(keel_ctx_switch):
    /* Save callee-saved registers into *from (x0) */
    stp x19, x20, [x0, #0]
    stp x21, x22, [x0, #16]
    stp x23, x24, [x0, #32]
    stp x25, x26, [x0, #48]
    stp x27, x28, [x0, #64]
    stp x29, x30, [x0, #80]
    mov x9, sp
    str x9, [x0, #96]
    stp d8, d9, [x0, #112]
    stp d10, d11, [x0, #128]
    stp d12, d13, [x0, #144]
    stp d14, d15, [x0, #160]

    /* Restore callee-saved registers from *to (x1) */
    ldp x19, x20, [x1, #0]
    ldp x21, x22, [x1, #16]
    ldp x23, x24, [x1, #32]
    ldp x25, x26, [x1, #48]
    ldp x27, x28, [x1, #64]
    ldp x29, x30, [x1, #80]
    ldr x9, [x1, #96]
    mov sp, x9
    ldp d8, d9, [x1, #112]
    ldp d10, d11, [x1, #128]
    ldp d12, d13, [x1, #144]
    ldp d14, d15, [x1, #160]

    ret

.globl SYM(keel_fiber_trampoline)
SYM(keel_fiber_trampoline):
    /* x19 = entry function, x20 = arg */
    mov x0, x20
    blr x19
    bl SYM(keel_fiber_finish)
    /* unreachable */
    brk #1
