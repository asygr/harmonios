#pragma once
#include <stdint.h>

// Minimal IPC message exchanged between virtual processes via M:N scheduler.
typedef struct {
    uint64_t from_pid;
    uint64_t seq;
    uint64_t payload;
    uint64_t tag;
} GuestIpcMsg;

// Virtual syscall table provided by the host VPM runtime at process entry.
// Every blocking call (yield / ipc_send / ipc_recv) parks the current virtual
// thread on the M:N scheduler without blocking the underlying OS worker thread.
typedef struct {
    void (*vthread_yield)(void);
    int (*ipc_send)(uint64_t target_pid, const GuestIpcMsg *msg);
    int (*ipc_recv)(GuestIpcMsg *out_msg);
    uint64_t (*get_pid)(void);
    int (*spawn_vthread)(void (*fn)(uint64_t arg), uint64_t arg);
    void (*report_done)(uint64_t proc_id, uint64_t checksum, uint64_t ok);
} HostSyscallTable;

// Entry point signature exported by each guest Mach-O image.
typedef void (*GuestEntryFn)(const HostSyscallTable *sys,
                             uint64_t proc_id,
                             uint64_t peer_id,
                             uint64_t rounds);
