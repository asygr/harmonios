#include "guest_abi.h"

// Real __DATA,__data & __DATA,__bss mutable global state.
// If two virtual processes ever shared __DATA, these globals would immediately
// corrupt each other and fail strict checksum & identity verification.
static const HostSyscallTable *g_sys = 0;

typedef struct {
    uint64_t magic;
    uint64_t pid;
    uint64_t peer;
    uint64_t handled;
    uint64_t acc;
    uint64_t helper_ticks;
    uint64_t helper_done;
} ServerState;

static ServerState g_state = {
    0x53525631ULL, // "SRV1"
    0, 0, 0, 0, 0, 0
};

static uint64_t g_ring[256]; // __DATA,__bss

// Function pointer table in __DATA,__data (tests __DATA -> __TEXT relocation)
// and pointer to global state (tests __DATA -> __DATA relocation).
static uint64_t op_mix_a(uint64_t a, uint64_t b) {
    return (a * 6364136223846793005ULL + 1442695040888963407ULL) ^ (b + 0x9e3779b97f4a7c15ULL);
}
static uint64_t op_mix_b(uint64_t a, uint64_t b) {
    return ((a << 7) | (a >> 57)) + (b * 0x100000001b3ULL);
}

typedef uint64_t (*MixOp)(uint64_t, uint64_t);
static MixOp g_ops[2] = { op_mix_a, op_mix_b };
static ServerState *g_state_ptr = &g_state;

// Read-only data in __TEXT,__const / __TEXT,__cstring (stays shared, zero copy)
static const char g_service_banner[] = "com.harmonios.poc.server";

__attribute__((noinline))
static uint64_t banner_salt(void) {
    uint64_t h = 0xcbf29ce484222325ULL;
    for (int i = 0; g_service_banner[i] != 0; ++i) {
        h ^= (uint64_t)(uint8_t)g_service_banner[i];
        h *= 0x100000001b3ULL;
    }
    return h;
}

// Secondary virtual thread spawned inside the SAME virtual process.
// Must see the same private __DATA (`g_state`) as the main virtual thread.
static void helper_vthread(uint64_t rounds) {
    for (uint64_t i = 0; i < rounds; ++i) {
        g_state_ptr->helper_ticks += (i + 1);
        g_sys->vthread_yield();
    }
    g_state_ptr->helper_done = 1;
}

__attribute__((visibility("default")))
void guest_entry(const HostSyscallTable *sys,
                 uint64_t proc_id,
                 uint64_t peer_id,
                 uint64_t rounds) {
    g_sys = sys;
    uint64_t ok = 1;
    if (g_state_ptr != &g_state || g_state.magic != 0x53525631ULL) {
        ok = 0;
    }
    g_state.pid = proc_id;
    g_state.peer = peer_id;
    g_state.handled = 0;
    g_state.acc = banner_salt() ^ proc_id;
    g_state.helper_ticks = 0;
    g_state.helper_done = 0;

    // Spawn a second virtual thread inside this same virtual process.
    if (rounds > 0) {
        g_sys->spawn_vthread(helper_vthread, rounds);
    }

    for (uint64_t r = 0; r < rounds; ++r) {
        GuestIpcMsg req;
        if (g_sys->ipc_recv(&req) != 0) {
            ok = 0;
            break;
        }
        if (req.from_pid != peer_id || req.seq != r) {
            ok = 0;
        }
        uint64_t mixed = g_ops[r & 1](g_state.acc, req.payload ^ proc_id);
        g_ring[r & 255] = mixed;
        g_state.acc = mixed;
        g_state.handled += 1;

        // Verify our private global pid was never clobbered by another vproc.
        if (g_state.pid != proc_id || g_sys->get_pid() != proc_id) {
            ok = 0;
        }

        GuestIpcMsg rep;
        rep.from_pid = proc_id;
        rep.seq = r;
        rep.payload = mixed;
        rep.tag = g_state.handled;
        if (g_sys->ipc_send(peer_id, &rep) != 0) {
            ok = 0;
            break;
        }
        g_sys->vthread_yield();
    }

    // Wait for our intra-process helper virtual thread to finish.
    while (rounds > 0 && g_state.helper_done == 0) {
        g_sys->vthread_yield();
    }
    uint64_t expected_ticks = rounds * (rounds + 1) / 2;
    if (g_state.helper_ticks != expected_ticks || g_state.handled != rounds) {
        ok = 0;
    }

    g_sys->report_done(proc_id, g_state.acc ^ g_ring[0] ^ g_state.helper_ticks, ok);
}
