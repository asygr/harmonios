// ARM64 cooperative M:N virtual thread context switch (macOS ABI)
// Struct layout (VThreadCtx):
//   0x00: x19, x20
//   0x10: x21, x22
//   0x20: x23, x24
//   0x30: x25, x26
//   0x40: x27, x28
//   0x50: x29 (fp), x30 (lr)
//   0x60: sp
//   0x70: d8, d9
//   0x80: d10, d11
//   0x90: d12, d13
//   0xA0: d14, d15

.text
.align 4
.globl _vthread_switch
_vthread_switch:
    stp x19, x20, [x0, #0x00]
    stp x21, x22, [x0, #0x10]
    stp x23, x24, [x0, #0x20]
    stp x25, x26, [x0, #0x30]
    stp x27, x28, [x0, #0x40]
    stp x29, x30, [x0, #0x50]
    mov x9, sp
    str x9, [x0, #0x60]
    stp d8,  d9,  [x0, #0x70]
    stp d10, d11, [x0, #0x80]
    stp d12, d13, [x0, #0x90]
    stp d14, d15, [x0, #0xA0]

    ldp x19, x20, [x1, #0x00]
    ldp x21, x22, [x1, #0x10]
    ldp x23, x24, [x1, #0x20]
    ldp x25, x26, [x1, #0x30]
    ldp x27, x28, [x1, #0x40]
    ldp x29, x30, [x1, #0x50]
    ldr x9, [x1, #0x60]
    mov sp, x9
    ldp d8,  d9,  [x1, #0x70]
    ldp d10, d11, [x1, #0x80]
    ldp d12, d13, [x1, #0x90]
    ldp d14, d15, [x1, #0xA0]
    ret

// Trampoline for newly created virtual threads.
// x19 holds VThread* pointer; calls C++ _vthread_bootstrap(VThread*).
.align 4
.globl _vthread_trampoline
_vthread_trampoline:
    mov x0, x19
    bl  _vthread_bootstrap
    // Should never return
    brk #1
