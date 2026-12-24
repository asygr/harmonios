// Cross-platform ARM64 cooperative M:N virtual thread context switch
// Supports both Apple Silicon (macOS Mach-O) and HarmonyOS/Linux (ELF).
//
// Struct layout (HmVThreadContext, 16-byte aligned):
//   0x00: x19, x20
//   0x10: x21, x22
//   0x20: x23, x24
//   0x30: x25, x26
//   0x40: x27, x28
//   0x50: x29 (fp), x30 (lr)
//   0x60: sp, reserved
//   0x70: d8, d9
//   0x80: d10, d11
//   0x90: d12, d13
//   0xA0: d14, d15

#if defined(__aarch64__)

#if defined(__APPLE__)
#define HM_ASM_SYM(name) _##name
#define HM_ASM_FUNC_TYPE(name)
#else
#define HM_ASM_SYM(name) name
#define HM_ASM_FUNC_TYPE(name) .type name, %function
#endif

.text
.align 4
.globl HM_ASM_SYM(hm_vthread_switch)
HM_ASM_FUNC_TYPE(hm_vthread_switch)
HM_ASM_SYM(hm_vthread_switch):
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

.align 4
.globl HM_ASM_SYM(hm_vthread_trampoline)
HM_ASM_FUNC_TYPE(hm_vthread_trampoline)
HM_ASM_SYM(hm_vthread_trampoline):
    mov x0, x19
    bl  HM_ASM_SYM(hm_vthread_fiber_entry)
    brk #1

#endif // defined(__aarch64__)
