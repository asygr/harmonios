#include "guest_abi.h"

// Client virtual process with its own __DATA globals and __DATA_CONST / __TEXT constants.
static const HostSyscallTable *g_sys = 0;

typedef struct {
    uint64_t magic;
    uint64_t pid;
    uint64_t server_pid;
    uint64_t sent;
    uint64_t recv_ok;
    uint64_t acc;
} ClientState;

static ClientState g_client = {
    0x434C4E32ULL, // "CLN2"
    0, 0, 0, 0, 0
};

static uint64_t g_history[512]; // __DATA,__bss

static uint64_t compute_payload(uint64_t pid, uint64_t round) {
    return (pid * 0x517cc1b727220a95ULL) ^ (round * 0x9e3779b97f4a7c15ULL + 0xdeadbeefULL);
}

typedef uint64_t (*PayloadFn)(uint64_t, uint64_t);
static PayloadFn g_payload_fn = compute_payload;
static ClientState *g_client_ptr = &g_client;

static const char g_client_name[] = "com.harmonios.poc.client";

__attribute__((noinline))
static uint64_t client_salt(void) {
    uint64_t h = 0x14650fb0739d0383ULL;
    for (int i = 0; g_client_name[i] != 0; ++i) {
        h = (h * 33) ^ (uint64_t)(uint8_t)g_client_name[i];
    }
    return h;
}

__attribute__((visibility("default")))
void guest_entry(const HostSyscallTable *sys,
                 uint64_t proc_id,
                 uint64_t peer_id,
                 uint64_t rounds) {
    g_sys = sys;
    uint64_t ok = 1;
    if (g_client_ptr != &g_client || g_client.magic != 0x434C4E32ULL) {
        ok = 0;
    }
    g_client.pid = proc_id;
    g_client.server_pid = peer_id;
    g_client.sent = 0;
    g_client.recv_ok = 0;
    g_client.acc = client_salt() ^ proc_id;

    for (uint64_t r = 0; r < rounds; ++r) {
        GuestIpcMsg req;
        req.from_pid = proc_id;
        req.seq = r;
        req.payload = g_payload_fn(proc_id, r);
        req.tag = 1;

        if (g_sys->ipc_send(peer_id, &req) != 0) {
            ok = 0;
            break;
        }
        g_client.sent += 1;

        // Deliberately yield before receiving to maximize interleaving across
        // thousands of concurrent virtual processes.
        g_sys->vthread_yield();

        GuestIpcMsg rep;
        if (g_sys->ipc_recv(&rep) != 0) {
            ok = 0;
            break;
        }
        if (rep.from_pid != peer_id || rep.seq != r || rep.tag != r + 1) {
            ok = 0;
        }
        g_history[r & 511] = rep.payload;
        g_client.acc ^= rep.payload;
        g_client.recv_ok += 1;

        if (g_client.pid != proc_id || g_sys->get_pid() != proc_id) {
            ok = 0;
        }
    }

    if (g_client.sent != rounds || g_client.recv_ok != rounds) {
        ok = 0;
    }
    g_sys->report_done(proc_id, g_client.acc ^ g_history[(rounds ? rounds - 1 : 0) & 511], ok);
}
