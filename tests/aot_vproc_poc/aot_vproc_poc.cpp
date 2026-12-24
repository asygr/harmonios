#include "guest_abi.h"

#include <libkern/OSCacheControl.h>
#include <mach-o/loader.h>
#include <mach-o/nlist.h>
#include <mach/mach.h>
#include <mach/mach_vm.h>
#include <pthread.h>
#include <sys/mman.h>
#include <unistd.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <fstream>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_set>
#include <vector>

// ============================================================================
// 1. ARM64 Cooperative Virtual Thread Context
// ============================================================================
struct alignas(16) VThreadCtx {
    uint64_t x19, x20;
    uint64_t x21, x22;
    uint64_t x23, x24;
    uint64_t x25, x26;
    uint64_t x27, x28;
    uint64_t x29, x30;
    uint64_t sp;
    uint64_t pad;
    double d8, d9;
    double d10, d11;
    double d12, d13;
    double d14, d15;
};

extern "C" void vthread_switch(VThreadCtx *from, VThreadCtx *to);
extern "C" void vthread_trampoline(void);

// ============================================================================
// 2. Offline AOT Mach-O Rewriter (Shared __TEXT + Per-VProc Private __DATA)
// ============================================================================
static pthread_key_t g_data_delta_key;

static uint64_t ReadUleb128(const uint8_t *&p, const uint8_t *end) {
    uint64_t result = 0;
    int shift = 0;
    while (p < end) {
        uint8_t byte = *p++;
        result |= static_cast<uint64_t>(byte & 0x7f) << shift;
        if ((byte & 0x80) == 0) break;
        shift += 7;
    }
    return result;
}

static uint32_t EncodeAdrp(uint32_t rd, uint64_t pc, uint64_t target_page) {
    int64_t delta_pages = (static_cast<int64_t>(target_page) - static_cast<int64_t>(pc & ~0xFFFULL)) >> 12;
    uint32_t immlo = static_cast<uint32_t>(delta_pages & 0x3);
    uint32_t immhi = static_cast<uint32_t>((delta_pages >> 2) & 0x7FFFF);
    return 0x90000000U | (immlo << 29) | (immhi << 5) | (rd & 0x1F);
}

static uint32_t EncodeBranch(uint64_t pc, uint64_t target) {
    int64_t delta = (static_cast<int64_t>(target) - static_cast<int64_t>(pc)) >> 2;
    return 0x14000000U | (static_cast<uint32_t>(delta) & 0x03FFFFFFU);
}

struct RebaseSite {
    uint64_t offset_in_data; // offset relative to data_vm_start
    uint64_t raw_target;     // original unslid vmaddr in Mach-O
};

struct AotImage {
    std::string name;
    void *jit_region = MAP_FAILED;
    size_t jit_size = 0;

    uint64_t text_vm_start = 0;
    uint64_t text_vm_size = 0;
    uint64_t data_vm_start = 0;
    uint64_t data_vm_end = 0;
    uint64_t entry_offset = 0;

    // Template bytes for [data_vm_start, data_vm_end)
    std::vector<uint8_t> data_template;
    std::vector<RebaseSite> rebases;

    // AOT rewrite statistics
    size_t total_insns = 0;
    size_t adrp_text_kept = 0;
    size_t adrp_data_rewritten = 0;
    size_t stub_bytes = 0;

    ~AotImage() {
        if (jit_region != MAP_FAILED && jit_size > 0) {
            munmap(jit_region, jit_size);
        }
    }

    bool LoadAndRewrite(const std::string &path, uint32_t tls_key) {
        name = path;
        std::ifstream ifs(path, std::ios::binary | std::ios::ate);
        if (!ifs) {
            std::fprintf(stderr, "Failed to open %s\n", path.c_str());
            return false;
        }
        size_t fsize = static_cast<size_t>(ifs.tellg());
        std::vector<uint8_t> raw(fsize);
        ifs.seekg(0);
        ifs.read(reinterpret_cast<char *>(raw.data()), static_cast<std::streamsize>(fsize));

        const auto *hdr = reinterpret_cast<const mach_header_64 *>(raw.data());
        if (hdr->magic != MH_MAGIC_64 || hdr->cputype != CPU_TYPE_ARM64) {
            std::fprintf(stderr, "Not an arm64 Mach-O: %s\n", path.c_str());
            return false;
        }

        struct SegInfo {
            std::string segname;
            uint64_t vmaddr, vmsize, fileoff, filesize;
        };
        std::vector<SegInfo> segs;
        uint64_t text_sec_addr = 0, text_sec_size = 0;
        uint32_t rebase_off = 0, rebase_size = 0;
        uint32_t symoff = 0, nsyms = 0, stroff = 0, strsize = 0;

        const uint8_t *lc_ptr = raw.data() + sizeof(mach_header_64);
        for (uint32_t i = 0; i < hdr->ncmds; ++i) {
            const auto *lc = reinterpret_cast<const load_command *>(lc_ptr);
            if (lc->cmd == LC_SEGMENT_64) {
                const auto *seg = reinterpret_cast<const segment_command_64 *>(lc_ptr);
                std::string sname(seg->segname, strnlen(seg->segname, 16));
                segs.push_back({sname, seg->vmaddr, seg->vmsize, seg->fileoff, seg->filesize});
                if (sname == "__TEXT") {
                    text_vm_start = seg->vmaddr;
                    text_vm_size = seg->vmsize;
                    const auto *secs = reinterpret_cast<const section_64 *>(lc_ptr + sizeof(segment_command_64));
                    for (uint32_t s = 0; s < seg->nsects; ++s) {
                        std::string sectname(secs[s].sectname, strnlen(secs[s].sectname, 16));
                        if (sectname == "__text") {
                            text_sec_addr = secs[s].addr;
                            text_sec_size = secs[s].size;
                        }
                    }
                } else if (sname == "__DATA_CONST" || sname == "__DATA") {
                    if (data_vm_start == 0 || seg->vmaddr < data_vm_start) {
                        data_vm_start = seg->vmaddr;
                    }
                    if (seg->vmaddr + seg->vmsize > data_vm_end) {
                        data_vm_end = seg->vmaddr + seg->vmsize;
                    }
                }
            } else if (lc->cmd == LC_DYLD_INFO_ONLY || lc->cmd == LC_DYLD_INFO) {
                const auto *di = reinterpret_cast<const dyld_info_command *>(lc_ptr);
                rebase_off = di->rebase_off;
                rebase_size = di->rebase_size;
            } else if (lc->cmd == LC_SYMTAB) {
                const auto *st = reinterpret_cast<const symtab_command *>(lc_ptr);
                symoff = st->symoff;
                nsyms = st->nsyms;
                stroff = st->stroff;
                strsize = st->strsize;
            }
            lc_ptr += lc->cmdsize;
        }

        // Locate _guest_entry symbol
        bool found_entry = false;
        const auto *syms = reinterpret_cast<const nlist_64 *>(raw.data() + symoff);
        const char *strtab = reinterpret_cast<const char *>(raw.data() + stroff);
        for (uint32_t i = 0; i < nsyms; ++i) {
            if (syms[i].n_un.n_strx < strsize) {
                const char *sname = strtab + syms[i].n_un.n_strx;
                if (std::strcmp(sname, "_guest_entry") == 0) {
                    entry_offset = syms[i].n_value - text_vm_start;
                    found_entry = true;
                    break;
                }
            }
        }
        if (!found_entry) {
            std::fprintf(stderr, "Symbol _guest_entry not found in %s\n", path.c_str());
            return false;
        }

        // Build clean __DATA_CONST + __DATA template
        size_t data_span = static_cast<size_t>(data_vm_end - data_vm_start);
        data_template.assign(data_span, 0);
        for (const auto &seg : segs) {
            if ((seg.segname == "__DATA_CONST" || seg.segname == "__DATA") && seg.filesize > 0) {
                size_t dst_off = static_cast<size_t>(seg.vmaddr - data_vm_start);
                std::memcpy(data_template.data() + dst_off, raw.data() + seg.fileoff, seg.filesize);
            }
        }

        // Parse LC_DYLD_INFO_ONLY rebase opcodes
        if (rebase_size > 0) {
            const uint8_t *p = raw.data() + rebase_off;
            const uint8_t *end = p + rebase_size;
            int seg_idx = 0;
            uint64_t seg_off = 0;
            auto record_rebase = [&]() {
                if (seg_idx < 0 || static_cast<size_t>(seg_idx) >= segs.size()) return;
                uint64_t vm = segs[seg_idx].vmaddr + seg_off;
                if (vm >= data_vm_start && vm + 8 <= data_vm_end) {
                    size_t off = static_cast<size_t>(vm - data_vm_start);
                    uint64_t val = 0;
                    std::memcpy(&val, data_template.data() + off, 8);
                    rebases.push_back({off, val});
                }
            };
            while (p < end) {
                uint8_t byte = *p++;
                uint8_t op = byte & REBASE_OPCODE_MASK;
                uint8_t imm = byte & REBASE_IMMEDIATE_MASK;
                switch (op) {
                    case REBASE_OPCODE_DONE:
                        p = end;
                        break;
                    case REBASE_OPCODE_SET_TYPE_IMM:
                        break;
                    case REBASE_OPCODE_SET_SEGMENT_AND_OFFSET_ULEB:
                        seg_idx = imm;
                        seg_off = ReadUleb128(p, end);
                        break;
                    case REBASE_OPCODE_ADD_ADDR_ULEB:
                        seg_off += ReadUleb128(p, end);
                        break;
                    case REBASE_OPCODE_ADD_ADDR_IMM_SCALED:
                        seg_off += static_cast<uint64_t>(imm) * 8;
                        break;
                    case REBASE_OPCODE_DO_REBASE_IMM_TIMES:
                        for (uint8_t k = 0; k < imm; ++k) {
                            record_rebase();
                            seg_off += 8;
                        }
                        break;
                    case REBASE_OPCODE_DO_REBASE_ULEB_TIMES: {
                        uint64_t cnt = ReadUleb128(p, end);
                        for (uint64_t k = 0; k < cnt; ++k) {
                            record_rebase();
                            seg_off += 8;
                        }
                        break;
                    }
                    case REBASE_OPCODE_DO_REBASE_ADD_ADDR_ULEB:
                        record_rebase();
                        seg_off += 8 + ReadUleb128(p, end);
                        break;
                    case REBASE_OPCODE_DO_REBASE_ULEB_TIMES_SKIPPING_ULEB: {
                        uint64_t cnt = ReadUleb128(p, end);
                        uint64_t skip = ReadUleb128(p, end);
                        for (uint64_t k = 0; k < cnt; ++k) {
                            record_rebase();
                            seg_off += 8 + skip;
                        }
                        break;
                    }
                    default:
                        break;
                }
            }
        }

        // Allocate ONE shared MAP_JIT region for __TEXT + AOT Stub Pool
        const size_t stub_pool_reserve = 64 * 1024;
        jit_size = static_cast<size_t>(text_vm_size) + stub_pool_reserve;
        jit_region = mmap(nullptr, jit_size, PROT_READ | PROT_WRITE | PROT_EXEC,
                          MAP_PRIVATE | MAP_ANON | MAP_JIT, -1, 0);
        if (jit_region == MAP_FAILED) {
            std::perror("mmap MAP_JIT");
            return false;
        }

        pthread_jit_write_protect_np(0);
        std::memset(jit_region, 0, jit_size);
        for (const auto &seg : segs) {
            if (seg.segname == "__TEXT" && seg.filesize > 0) {
                std::memcpy(jit_region, raw.data() + seg.fileoff, seg.filesize);
            }
        }

        // Scan __TEXT,__text and rewrite every ADRP targeting [data_vm_start, data_vm_end)
        uint8_t *base = static_cast<uint8_t *>(jit_region);
        uint64_t base_addr = reinterpret_cast<uint64_t>(base);
        uint64_t stub_cursor = text_vm_size; // stubs placed right after __TEXT

        uint64_t sec_off = text_sec_addr - text_vm_start;
        total_insns = static_cast<size_t>(text_sec_size / 4);
        for (uint64_t off = sec_off; off < sec_off + text_sec_size; off += 4) {
            uint32_t w = 0;
            std::memcpy(&w, base + off, 4);
            // ARM64 ADRP: op=1 (bit 31), bits[28:24]=10000 -> (w & 0x9F000000) == 0x90000000
            if ((w & 0x9F000000U) != 0x90000000U) continue;

            uint32_t rd = w & 0x1F;
            int64_t immlo = (w >> 29) & 0x3;
            int64_t immhi = static_cast<int32_t>((w >> 5) & 0x7FFFF);
            // Sign-extend 21-bit signed page offset
            int64_t imm21 = (immhi << 2) | immlo;
            if (imm21 & (1LL << 20)) imm21 |= ~((1LL << 21) - 1);

            uint64_t orig_vm_pc = text_vm_start + off;
            uint64_t target_vm_page = static_cast<uint64_t>(
                static_cast<int64_t>(orig_vm_pc & ~0xFFFULL) + (imm21 << 12));

            if (target_vm_page < data_vm_start || target_vm_page >= data_vm_end) {
                // Pure __TEXT / read-only PC-relative access: keep untouched (0 overhead)!
                adrp_text_kept++;
                continue;
            }

            // Rewrite ADRP -> B stub (32-byte register-preserving & flag-preserving stub)
            uint32_t tmp = (rd == 17) ? 16 : 17;
            uint64_t stub_pc = base_addr + stub_cursor;
            uint64_t orig_pc_real = base_addr + off;
            // Nominal target page in the shared image coordinate space:
            uint64_t nominal_target_page = base_addr + (target_vm_page - text_vm_start);

            uint32_t stub[8];
            // 0: str tmp, [sp, #-16]!
            stub[0] = 0xF81F0FE0U | tmp;
            // 1: adrp Xd, nominal_target_page (relative to stub_pc + 4)
            stub[1] = EncodeAdrp(rd, stub_pc + 4, nominal_target_page);
            // 2: mrs tmp, tpidrro_el0
            stub[2] = 0xD53BD060U | tmp;
            // 3: bic tmp, tmp, #7  (AND imm: sf=1, N=1, immr=3, imms=60 -> mask ~7)
            stub[3] = 0x927DF000U | (tmp << 5) | tmp;
            // 4: ldr tmp, [tmp, #(tls_key * 8)]
            stub[4] = 0xF9400000U | ((tls_key & 0xFFFU) << 10) | (tmp << 5) | tmp;
            // 5: add Xd, Xd, tmp   (64-bit shifted reg, no flags)
            stub[5] = 0x8B000000U | (tmp << 16) | (rd << 5) | rd;
            // 6: ldr tmp, [sp], #16
            stub[6] = 0xF84107E0U | tmp;
            // 7: b (orig_pc_real + 4)
            stub[7] = EncodeBranch(stub_pc + 28, orig_pc_real + 4);

            std::memcpy(base + stub_cursor, stub, sizeof(stub));

            // Patch original ADRP instruction in-place with `b stub_pc`
            uint32_t jmp = EncodeBranch(orig_pc_real, stub_pc);
            std::memcpy(base + off, &jmp, 4);

            stub_cursor += sizeof(stub);
            adrp_data_rewritten++;
        }
        stub_bytes = static_cast<size_t>(stub_cursor - text_vm_size);

        pthread_jit_write_protect_np(1);
        sys_icache_invalidate(jit_region, jit_size);
        return true;
    }

    // Initialize a virtual process's private __DATA slice inside the shared Data Arena
    // and return its data_delta = (private_data_base - nominal_data_base).
    int64_t InitPrivateData(uint8_t *private_data_base) const {
        std::memcpy(private_data_base, data_template.data(), data_template.size());
        uint64_t shared_text_base = reinterpret_cast<uint64_t>(jit_region);
        uint64_t priv_data_addr = reinterpret_cast<uint64_t>(private_data_base);

        // Apply per-process rebases:
        //  - targets in __TEXT -> shared_text_base + offset (shared across all vprocs!)
        //  - targets in __DATA -> priv_data_addr + offset   (private to this vproc!)
        for (const auto &r : rebases) {
            uint64_t resolved = 0;
            if (r.raw_target >= text_vm_start && r.raw_target < text_vm_start + text_vm_size) {
                resolved = shared_text_base + (r.raw_target - text_vm_start);
            } else if (r.raw_target >= data_vm_start && r.raw_target < data_vm_end) {
                resolved = priv_data_addr + (r.raw_target - data_vm_start);
            } else {
                resolved = shared_text_base + (r.raw_target - text_vm_start);
            }
            std::memcpy(private_data_base + r.offset_in_data, &resolved, 8);
        }

        uint64_t nominal_data_addr = shared_text_base + (data_vm_start - text_vm_start);
        return static_cast<int64_t>(priv_data_addr) - static_cast<int64_t>(nominal_data_addr);
    }

    GuestEntryFn Entry() const {
        return reinterpret_cast<GuestEntryFn>(static_cast<uint8_t *>(jit_region) + entry_offset);
    }
};

// ============================================================================
// 3. M:N Virtual Process & Virtual Thread Scheduler (Fixed OS Worker Pool)
// ============================================================================
struct VProc;
struct VThread;

enum class VtKind { MainEntry, HelperFn };

struct VThread {
    VThreadCtx ctx {};
    VProc *proc = nullptr;
    uint8_t *stack_base = nullptr;
    size_t stack_size = 0;
    VtKind kind = VtKind::MainEntry;
    void (*helper_fn)(uint64_t) = nullptr;
    uint64_t helper_arg = 0;
    std::atomic<bool> finished {false};
};

struct VProc {
    uint64_t pid = 0;
    uint64_t peer_pid = 0;
    uint64_t rounds = 0;
    const AotImage *image = nullptr;
    uint8_t *private_data = nullptr;
    int64_t data_delta = 0;

    // Lock-protected IPC mailbox for cooperative recv/send wakeup
    std::mutex mbox_mu;
    std::deque<GuestIpcMsg> mbox;
    VThread *waiting_recv = nullptr;

    // Verification result
    std::atomic<bool> done {false};
    uint64_t checksum = 0;
    uint64_t ok = 0;
};

struct Scheduler {
    std::vector<std::unique_ptr<VProc>> procs;
    std::vector<std::unique_ptr<VThread>> all_threads;
    std::mutex vt_alloc_mu;

    // Single coalesced arenas -> O(1) VMA regardless of process/thread count!
    void *data_arena = MAP_FAILED;
    size_t data_arena_size = 0;
    void *stack_arena = MAP_FAILED;
    size_t stack_arena_size = 0;
    std::atomic<size_t> stack_cursor {0};
    size_t stack_stride = 32 * 1024; // 32 KiB per virtual thread

    // Ready queue for M:N OS worker threads
    std::mutex rq_mu;
    std::condition_variable rq_cv;
    std::deque<VThread *> ready_q;
    std::atomic<size_t> remaining_procs {0};
    std::atomic<uint64_t> total_switches {0};
    std::atomic<uint64_t> total_ipc_msgs {0};
    std::atomic<bool> stop {false};

    HostSyscallTable sys_table {};

    ~Scheduler() {
        if (data_arena != MAP_FAILED) munmap(data_arena, data_arena_size);
        if (stack_arena != MAP_FAILED) munmap(stack_arena, stack_arena_size);
    }

    void Enqueue(VThread *vt) {
        {
            std::lock_guard<std::mutex> lk(rq_mu);
            ready_q.push_back(vt);
        }
        rq_cv.notify_one();
    }

    VThread *AllocVThread(VProc *proc, VtKind kind, void (*fn)(uint64_t), uint64_t arg) {
        size_t idx = stack_cursor.fetch_add(1, std::memory_order_relaxed);
        if ((idx + 1) * stack_stride > stack_arena_size) {
            std::fprintf(stderr, "Stack arena exhausted!\n");
            std::abort();
        }
        auto vt = std::make_unique<VThread>();
        vt->proc = proc;
        vt->stack_base = static_cast<uint8_t *>(stack_arena) + idx * stack_stride;
        vt->stack_size = stack_stride;
        vt->kind = kind;
        vt->helper_fn = fn;
        vt->helper_arg = arg;

        // 16-byte aligned top of stack
        uintptr_t sp = (reinterpret_cast<uintptr_t>(vt->stack_base + vt->stack_size) - 16) & ~0xFULL;
        vt->ctx.sp = sp;
        vt->ctx.x19 = reinterpret_cast<uint64_t>(vt.get());
        vt->ctx.x30 = reinterpret_cast<uint64_t>(&vthread_trampoline);

        VThread *raw = vt.get();
        std::lock_guard<std::mutex> lk(vt_alloc_mu);
        all_threads.push_back(std::move(vt));
        return raw;
    }
};

enum class PostSwitchAction { None, Requeue, ParkOnMailbox };

static Scheduler *g_sched = nullptr;
static thread_local VThreadCtx t_worker_ctx {};
static thread_local VThread *t_current_vt = nullptr;
static thread_local PostSwitchAction t_post_action = PostSwitchAction::None;

static void YieldToWorker(PostSwitchAction action) {
    VThread *vt = t_current_vt;
    t_post_action = action;
    g_sched->total_switches.fetch_add(1, std::memory_order_relaxed);
    vthread_switch(&vt->ctx, &t_worker_ctx);
}

extern "C" void vthread_bootstrap(VThread *vt) {
    if (vt->kind == VtKind::MainEntry) {
        vt->proc->image->Entry()(&g_sched->sys_table, vt->proc->pid, vt->proc->peer_pid, vt->proc->rounds);
    } else {
        vt->helper_fn(vt->helper_arg);
    }
    vt->finished.store(true, std::memory_order_release);
    YieldToWorker(PostSwitchAction::None);
}

// Host virtual syscall implementations (called directly from AOT guest code)
static void SysVthreadYield(void) {
    YieldToWorker(PostSwitchAction::Requeue);
}

static int SysIpcSend(uint64_t target_pid, const GuestIpcMsg *msg) {
    if (!msg || target_pid >= g_sched->procs.size()) return -1;
    VProc *dst = g_sched->procs[target_pid].get();
    VThread *wake = nullptr;
    {
        std::lock_guard<std::mutex> lk(dst->mbox_mu);
        dst->mbox.push_back(*msg);
        if (dst->waiting_recv) {
            wake = dst->waiting_recv;
            dst->waiting_recv = nullptr;
        }
    }
    g_sched->total_ipc_msgs.fetch_add(1, std::memory_order_relaxed);
    if (wake) {
        g_sched->Enqueue(wake);
    }
    return 0;
}

static int SysIpcRecv(GuestIpcMsg *out_msg) {
    if (!out_msg) return -1;
    VThread *vt = t_current_vt;
    VProc *self = vt->proc;
    for (;;) {
        {
            std::lock_guard<std::mutex> lk(self->mbox_mu);
            if (!self->mbox.empty()) {
                *out_msg = self->mbox.front();
                self->mbox.pop_front();
                return 0;
            }
        }
        // Park this virtual thread AFTER context save on the OS worker thread!
        YieldToWorker(PostSwitchAction::ParkOnMailbox);
    }
}

static uint64_t SysGetPid(void) {
    return t_current_vt->proc->pid;
}

static int SysSpawnVthread(void (*fn)(uint64_t), uint64_t arg) {
    VThread *child = g_sched->AllocVThread(t_current_vt->proc, VtKind::HelperFn, fn, arg);
    g_sched->Enqueue(child);
    return 0;
}

static void SysReportDone(uint64_t proc_id, uint64_t checksum, uint64_t ok) {
    VProc *p = g_sched->procs[proc_id].get();
    p->checksum = checksum;
    p->ok = ok;
    p->done.store(true, std::memory_order_release);
    if (g_sched->remaining_procs.fetch_sub(1, std::memory_order_acq_rel) == 1) {
        {
            std::lock_guard<std::mutex> lk(g_sched->rq_mu);
            g_sched->stop.store(true, std::memory_order_release);
        }
        g_sched->rq_cv.notify_all();
    }
}

// ============================================================================
// 4. macOS Kernel Memory & VMA (VM Region) Measurement Helpers
// ============================================================================
struct MemSnapshot {
    double rss_mb = 0.0;
    double vsize_mb = 0.0;
    size_t vm_regions = 0;
};

static MemSnapshot MeasureProcessMemory() {
    MemSnapshot snap;
    mach_task_basic_info_data_t info {};
    mach_msg_type_number_t count = MACH_TASK_BASIC_INFO_COUNT;
    if (task_info(mach_task_self(), MACH_TASK_BASIC_INFO,
                  reinterpret_cast<task_info_t>(&info), &count) == KERN_SUCCESS) {
        snap.rss_mb = static_cast<double>(info.resident_size) / (1024.0 * 1024.0);
        snap.vsize_mb = static_cast<double>(info.virtual_size) / (1024.0 * 1024.0);
    }

    mach_vm_address_t addr = 0;
    mach_vm_size_t size = 0;
    while (true) {
        vm_region_basic_info_data_64_t rinfo {};
        mach_msg_type_number_t rcount = VM_REGION_BASIC_INFO_COUNT_64;
        mach_port_t obj = MACH_PORT_NULL;
        kern_return_t kr = mach_vm_region(
            mach_task_self(), &addr, &size, VM_REGION_BASIC_INFO_64,
            reinterpret_cast<vm_region_info_t>(&rinfo), &rcount, &obj);
        if (kr != KERN_SUCCESS) break;
        if (obj != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), obj);
        snap.vm_regions++;
        addr += size;
    }
    return snap;
}

// ============================================================================
// 5. Benchmark Runner
// ============================================================================
static bool RunScaleTest(const AotImage &img_a, const AotImage &img_b,
                         size_t num_pairs, uint64_t rounds, size_t os_workers) {
    const size_t total_procs = num_pairs * 2;
    const size_t max_vthreads = num_pairs * 3 + 16; // guest_a (2 vthreads) + guest_b (1 vthread)
    const size_t data_stride = std::max(img_a.data_template.size(), img_b.data_template.size());
    const size_t aligned_data_stride = (data_stride + 0x3FFFULL) & ~0x3FFFULL; // 16 KiB aligned

    Scheduler sched;
    g_sched = &sched;
    sched.remaining_procs.store(total_procs, std::memory_order_relaxed);
    sched.sys_table = {
        SysVthreadYield,
        SysIpcSend,
        SysIpcRecv,
        SysGetPid,
        SysSpawnVthread,
        SysReportDone,
    };

    sched.data_arena_size = total_procs * aligned_data_stride;
    sched.data_arena = mmap(nullptr, sched.data_arena_size, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANON, -1, 0);
    sched.stack_arena_size = max_vthreads * sched.stack_stride;
    sched.stack_arena = mmap(nullptr, sched.stack_arena_size, PROT_READ | PROT_WRITE,
                             MAP_PRIVATE | MAP_ANON, -1, 0);
    if (sched.data_arena == MAP_FAILED || sched.stack_arena == MAP_FAILED) {
        std::perror("mmap arenas");
        return false;
    }

    auto t0 = std::chrono::steady_clock::now();

    // Instantiate all virtual processes (pairs of guest_a + guest_b)
    sched.procs.reserve(total_procs);
    for (size_t i = 0; i < num_pairs; ++i) {
        uint64_t pid_a = i * 2;
        uint64_t pid_b = i * 2 + 1;

        auto pa = std::make_unique<VProc>();
        pa->pid = pid_a;
        pa->peer_pid = pid_b;
        pa->rounds = rounds;
        pa->image = &img_a;
        pa->private_data = static_cast<uint8_t *>(sched.data_arena) + pid_a * aligned_data_stride;
        pa->data_delta = img_a.InitPrivateData(pa->private_data);

        auto pb = std::make_unique<VProc>();
        pb->pid = pid_b;
        pb->peer_pid = pid_a;
        pb->rounds = rounds;
        pb->image = &img_b;
        pb->private_data = static_cast<uint8_t *>(sched.data_arena) + pid_b * aligned_data_stride;
        pb->data_delta = img_b.InitPrivateData(pb->private_data);

        VProc *pa_raw = pa.get();
        VProc *pb_raw = pb.get();
        sched.procs.push_back(std::move(pa));
        sched.procs.push_back(std::move(pb));

        sched.Enqueue(sched.AllocVThread(pa_raw, VtKind::MainEntry, nullptr, 0));
        sched.Enqueue(sched.AllocVThread(pb_raw, VtKind::MainEntry, nullptr, 0));
    }

    auto t_spawned = std::chrono::steady_clock::now();

    // Launch fixed OS worker thread pool
    std::vector<std::thread> workers;
    workers.reserve(os_workers);
    for (size_t w = 0; w < os_workers; ++w) {
        workers.emplace_back([&sched]() {
            for (;;) {
                VThread *vt = nullptr;
                {
                    std::unique_lock<std::mutex> lk(sched.rq_mu);
                    sched.rq_cv.wait(lk, [&]() {
                        return !sched.ready_q.empty() || sched.stop.load(std::memory_order_acquire);
                    });
                    if (sched.ready_q.empty() && sched.stop.load(std::memory_order_acquire)) {
                        break;
                    }
                    vt = sched.ready_q.front();
                    sched.ready_q.pop_front();
                }
                // Bind current OS worker thread's TLS data_delta to this virtual process!
                pthread_setspecific(g_data_delta_key, reinterpret_cast<void *>(vt->proc->data_delta));
                t_current_vt = vt;
                t_post_action = PostSwitchAction::None;
                vthread_switch(&t_worker_ctx, &vt->ctx);
                t_current_vt = nullptr;

                // Safe post-switch scheduling: vt->ctx and vt's stack are now 100% idle.
                if (t_post_action == PostSwitchAction::Requeue) {
                    sched.Enqueue(vt);
                } else if (t_post_action == PostSwitchAction::ParkOnMailbox) {
                    VProc *p = vt->proc;
                    bool has_msg = false;
                    {
                        std::lock_guard<std::mutex> lk(p->mbox_mu);
                        if (!p->mbox.empty()) {
                            has_msg = true;
                        } else {
                            p->waiting_recv = vt;
                        }
                    }
                    if (has_msg) {
                        sched.Enqueue(vt);
                    }
                }
            }
        });
    }

    for (auto &w : workers) w.join();
    auto t_done = std::chrono::steady_clock::now();

    MemSnapshot mem = MeasureProcessMemory();

    // Verify 100% isolation & correctness across all virtual processes
    size_t ok_count = 0;
    std::unordered_set<uint64_t> checksums;
    checksums.reserve(total_procs);
    uint64_t xor_all = 0;
    for (const auto &p : sched.procs) {
        if (p->done.load() && p->ok == 1) ok_count++;
        xor_all ^= p->checksum;
        if (p->checksum != 0) checksums.insert(p->checksum);
    }
    const size_t unique_checksums = checksums.size();

    double spawn_ms = std::chrono::duration<double, std::milli>(t_spawned - t0).count();
    double run_ms = std::chrono::duration<double, std::milli>(t_done - t_spawned).count();
    uint64_t switches = sched.total_switches.load();
    uint64_t ipcs = sched.total_ipc_msgs.load();
    double sw_per_sec = (run_ms > 0.0) ? (switches / (run_ms / 1000.0)) : 0.0;
    double ns_per_sw = (switches > 0) ? ((run_ms * 1e6 * static_cast<double>(os_workers)) / switches) : 0.0;

    std::printf(
        "[procs=%5zu | vthreads=%5zu | os_thr=%2zu | rounds=%2llu] "
        "ok=%zu/%zu | spawn=%6.1fms | run=%7.1fms | switches=%8llu (%.2fM/s, ~%.0fns/sw) | "
        "ipc=%7llu | RSS=%6.1fMB | VMAs=%4zu | xor=0x%016llx\n",
        total_procs, sched.all_threads.size(), os_workers,
        static_cast<unsigned long long>(rounds),
        ok_count, total_procs, spawn_ms, run_ms,
        static_cast<unsigned long long>(switches), sw_per_sec / 1e6, ns_per_sw,
        static_cast<unsigned long long>(ipcs),
        mem.rss_mb, mem.vm_regions, static_cast<unsigned long long>(xor_all));

    g_sched = nullptr;
    return ok_count == total_procs && unique_checksums == total_procs;
}

int main(int argc, char **argv) {
    if (pthread_key_create(&g_data_delta_key, nullptr) != 0) {
        std::perror("pthread_key_create");
        return 1;
    }
    uint32_t tls_key = static_cast<uint32_t>(g_data_delta_key);
    std::printf("=== Harmonios AOT Shared-TEXT + M:N Virtual Thread PoC (macOS ARM64) ===\n");
    std::printf("Allocated TLS slot key=%u (tpidrro_el0 + 0x%x)\n", tls_key, tls_key * 8);

    std::string dir = (argc > 1) ? argv[1] : ".";
    AotImage img_a, img_b;
    if (!img_a.LoadAndRewrite(dir + "/guest_a.dylib", tls_key)) return 1;
    if (!img_b.LoadAndRewrite(dir + "/guest_b.dylib", tls_key)) return 1;

    std::printf("AOT Rewritten guest_a.dylib: insns=%zu, adrp_text_kept=%zu, adrp_data_rewritten=%zu, stubs=%zuB, data_template=%zuB, rebases=%zu\n",
                img_a.total_insns, img_a.adrp_text_kept, img_a.adrp_data_rewritten,
                img_a.stub_bytes, img_a.data_template.size(), img_a.rebases.size());
    std::printf("AOT Rewritten guest_b.dylib: insns=%zu, adrp_text_kept=%zu, adrp_data_rewritten=%zu, stubs=%zuB, data_template=%zuB, rebases=%zu\n",
                img_b.total_insns, img_b.adrp_text_kept, img_b.adrp_data_rewritten,
                img_b.stub_bytes, img_b.data_template.size(), img_b.rebases.size());

    MemSnapshot base_mem = MeasureProcessMemory();
    std::printf("Baseline before spawning vprocs: RSS=%.1fMB VMAs=%zu\n\n", base_mem.rss_mb, base_mem.vm_regions);

    const size_t os_workers = 8;
    struct Case { size_t pairs; uint64_t rounds; };
    Case cases[] = {
        {    50, 20 }, //    100 vprocs,    150 vthreads
        {   250, 20 }, //    500 vprocs,    750 vthreads
        {   500, 20 }, //  1,000 vprocs,  1,500 vthreads
        {  1000, 20 }, //  2,000 vprocs,  3,000 vthreads
        {  2500, 10 }, //  5,000 vprocs,  7,500 vthreads
        {  5000, 10 }, // 10,000 vprocs, 15,000 vthreads
        { 10000,  5 }, // 20,000 vprocs, 30,000 vthreads
    };

    bool all_ok = true;
    for (const auto &c : cases) {
        if (!RunScaleTest(img_a, img_b, c.pairs, c.rounds, os_workers)) {
            std::fprintf(stderr, "FAILED at %zu pairs!\n", c.pairs);
            all_ok = false;
            break;
        }
    }

    std::printf("\nResult: %s\n", all_ok ? "ALL PASSED (0 cross-process corruption)" : "FAILED");
    return all_ok ? 0 : 1;
}
