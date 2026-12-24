#include "guest_abi.h"
#include "signed_guest_view.h"
#include "vthread_pool.h"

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
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <fstream>
#include <memory>
#include <mutex>
#include <string>
#include <unordered_set>
#include <vector>

// ============================================================================
// 1. Offline AOT Mach-O Rewriter (Shared __TEXT + Per-VProc Private __DATA)
//    Supports both SafeSpill (8 insns / 32B) and FastScratch (6 insns / 24B).
// ============================================================================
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
    uint64_t offset_in_data;
    uint64_t raw_target;
};

struct AotImage {
    std::string name;
    void *jit_region = MAP_FAILED;
    size_t jit_size = 0;

    uint64_t text_vm_start = 0;
    uint64_t text_vm_size = 0;
    uint64_t data_const_vm_start = 0;
    uint64_t data_const_vm_size = 0;
    uint64_t data_vm_start = 0;
    uint64_t data_vm_end = 0;
    uint64_t entry_offset = 0;
    bool data_const_shared = false;

    std::vector<uint8_t> data_template;
    std::vector<RebaseSite> rebases;

    size_t total_insns = 0;
    size_t adrp_text_kept = 0;
    size_t adrp_data_const_kept = 0;
    size_t adrp_data_rewritten = 0;
    size_t stub_bytes = 0;

    ~AotImage() {
        if (jit_region != MAP_FAILED && jit_size > 0) {
            munmap(jit_region, jit_size);
        }
    }

    uint64_t NominalDataBase() const {
        return reinterpret_cast<uint64_t>(jit_region) + (data_vm_start - text_vm_start);
    }

    bool LoadAndRewrite(const std::string &path, uint32_t tls_key, bool fast_scratch) {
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
                } else if (sname == "__DATA_CONST") {
                    data_const_vm_start = seg->vmaddr;
                    data_const_vm_size = seg->vmsize;
                } else if (sname == "__DATA") {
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

        bool found_entry = false;
        const auto *syms = reinterpret_cast<const nlist_64 *>(raw.data() + symoff);
        const char *strtab = reinterpret_cast<const char *>(raw.data() + stroff);
        for (uint32_t i = 0; i < nsyms; ++i) {
            if (syms[i].n_un.n_strx < strsize) {
                if (std::strcmp(strtab + syms[i].n_un.n_strx, "_guest_entry") == 0) {
                    entry_offset = syms[i].n_value - text_vm_start;
                    found_entry = true;
                    break;
                }
            }
        }
        if (!found_entry) return false;

        // Collect all rebase records first to decide whether __DATA_CONST can
        // be kept zero-copy in the globally shared mapping!
        std::vector<std::pair<uint64_t, uint64_t>> all_rebases; // (vm, raw_target)
        auto read_raw_u64 = [&](uint64_t vm) -> uint64_t {
            for (const auto &seg : segs) {
                if (vm >= seg.vmaddr && vm + 8 <= seg.vmaddr + seg.filesize) {
                    uint64_t v = 0;
                    std::memcpy(&v, raw.data() + seg.fileoff + (vm - seg.vmaddr), 8);
                    return v;
                }
            }
            return 0;
        };
        if (rebase_size > 0) {
            const uint8_t *p = raw.data() + rebase_off;
            const uint8_t *end = p + rebase_size;
            int seg_idx = 0;
            uint64_t seg_off = 0;
            auto record_rebase = [&]() {
                if (seg_idx < 0 || static_cast<size_t>(seg_idx) >= segs.size()) return;
                uint64_t vm = segs[seg_idx].vmaddr + seg_off;
                all_rebases.push_back({vm, read_raw_u64(vm)});
            };
            while (p < end) {
                uint8_t byte = *p++;
                uint8_t op = byte & REBASE_OPCODE_MASK;
                uint8_t imm = byte & REBASE_IMMEDIATE_MASK;
                switch (op) {
                    case REBASE_OPCODE_DONE: p = end; break;
                    case REBASE_OPCODE_SET_TYPE_IMM: break;
                    case REBASE_OPCODE_SET_SEGMENT_AND_OFFSET_ULEB:
                        seg_idx = imm; seg_off = ReadUleb128(p, end); break;
                    case REBASE_OPCODE_ADD_ADDR_ULEB: seg_off += ReadUleb128(p, end); break;
                    case REBASE_OPCODE_ADD_ADDR_IMM_SCALED: seg_off += static_cast<uint64_t>(imm) * 8; break;
                    case REBASE_OPCODE_DO_REBASE_IMM_TIMES:
                        for (uint8_t k = 0; k < imm; ++k) { record_rebase(); seg_off += 8; }
                        break;
                    case REBASE_OPCODE_DO_REBASE_ULEB_TIMES: {
                        uint64_t cnt = ReadUleb128(p, end);
                        for (uint64_t k = 0; k < cnt; ++k) { record_rebase(); seg_off += 8; }
                        break;
                    }
                    case REBASE_OPCODE_DO_REBASE_ADD_ADDR_ULEB:
                        record_rebase(); seg_off += 8 + ReadUleb128(p, end); break;
                    case REBASE_OPCODE_DO_REBASE_ULEB_TIMES_SKIPPING_ULEB: {
                        uint64_t cnt = ReadUleb128(p, end);
                        uint64_t skip = ReadUleb128(p, end);
                        for (uint64_t k = 0; k < cnt; ++k) { record_rebase(); seg_off += 8 + skip; }
                        break;
                    }
                    default: break;
                }
            }
        }

        // Check if __DATA_CONST only contains pointers into __TEXT (zero mutable pointers).
        data_const_shared = (data_const_vm_size > 0);
        if (data_const_shared) {
            for (const auto &[vm, tgt] : all_rebases) {
                if (vm >= data_const_vm_start && vm < data_const_vm_start + data_const_vm_size) {
                    if (tgt < text_vm_start || tgt >= text_vm_start + text_vm_size) {
                        data_const_shared = false;
                        break;
                    }
                }
            }
        }

        if (!data_const_shared && data_const_vm_size > 0) {
            if (data_vm_start == 0 || data_const_vm_start < data_vm_start) {
                data_vm_start = data_const_vm_start;
            }
            if (data_const_vm_start + data_const_vm_size > data_vm_end) {
                data_vm_end = data_const_vm_start + data_const_vm_size;
            }
        }

        size_t data_span = static_cast<size_t>(data_vm_end - data_vm_start);
        data_template.assign(data_span, 0);
        for (const auto &seg : segs) {
            bool is_priv = (seg.segname == "__DATA") ||
                           (!data_const_shared && seg.segname == "__DATA_CONST");
            if (is_priv && seg.filesize > 0) {
                size_t dst_off = static_cast<size_t>(seg.vmaddr - data_vm_start);
                std::memcpy(data_template.data() + dst_off, raw.data() + seg.fileoff, seg.filesize);
            }
        }
        for (const auto &[vm, tgt] : all_rebases) {
            if (vm >= data_vm_start && vm + 8 <= data_vm_end) {
                rebases.push_back({vm - data_vm_start, tgt});
            }
        }

        const size_t shared_span = data_const_shared
            ? static_cast<size_t>(std::max(text_vm_size, (data_const_vm_start + data_const_vm_size) - text_vm_start))
            : static_cast<size_t>(text_vm_size);
        const size_t stub_pool_reserve = 64 * 1024;
        jit_size = shared_span + stub_pool_reserve;
        jit_region = mmap(nullptr, jit_size, PROT_READ | PROT_WRITE | PROT_EXEC,
                          MAP_PRIVATE | MAP_ANON | MAP_JIT, -1, 0);
        if (jit_region == MAP_FAILED) return false;

        pthread_jit_write_protect_np(0);
        std::memset(jit_region, 0, jit_size);
        for (const auto &seg : segs) {
            if (seg.segname == "__TEXT" && seg.filesize > 0) {
                std::memcpy(jit_region, raw.data() + seg.fileoff, seg.filesize);
            } else if (data_const_shared && seg.segname == "__DATA_CONST" && seg.filesize > 0) {
                size_t dst_off = static_cast<size_t>(seg.vmaddr - text_vm_start);
                std::memcpy(static_cast<uint8_t *>(jit_region) + dst_off, raw.data() + seg.fileoff, seg.filesize);
            }
        }
        // Apply one-time shared rebases inside zero-copy __DATA_CONST!
        if (data_const_shared) {
            uint64_t shared_text_base = reinterpret_cast<uint64_t>(jit_region);
            for (const auto &[vm, tgt] : all_rebases) {
                if (vm >= data_const_vm_start && vm + 8 <= data_const_vm_start + data_const_vm_size) {
                    uint64_t resolved = shared_text_base + (tgt - text_vm_start);
                    std::memcpy(static_cast<uint8_t *>(jit_region) + (vm - text_vm_start), &resolved, 8);
                }
            }
        }

        uint8_t *base = static_cast<uint8_t *>(jit_region);
        uint64_t base_addr = reinterpret_cast<uint64_t>(base);
        uint64_t stub_cursor = shared_span;

        uint64_t sec_off = text_sec_addr - text_vm_start;
        total_insns = static_cast<size_t>(text_sec_size / 4);
        for (uint64_t off = sec_off; off < sec_off + text_sec_size; off += 4) {
            uint32_t w = 0;
            std::memcpy(&w, base + off, 4);
            if ((w & 0x9F000000U) != 0x90000000U) continue;

            uint32_t rd = w & 0x1F;
            int64_t immlo = (w >> 29) & 0x3;
            int64_t immhi = static_cast<int32_t>((w >> 5) & 0x7FFFF);
            int64_t imm21 = (immhi << 2) | immlo;
            if (imm21 & (1LL << 20)) imm21 |= ~((1LL << 21) - 1);

            uint64_t orig_vm_pc = text_vm_start + off;
            uint64_t target_vm_page = static_cast<uint64_t>(
                static_cast<int64_t>(orig_vm_pc & ~0xFFFULL) + (imm21 << 12));

            if (target_vm_page < data_vm_start || target_vm_page >= data_vm_end) {
                if (data_const_shared && target_vm_page >= data_const_vm_start &&
                    target_vm_page < data_const_vm_start + data_const_vm_size) {
                    adrp_data_const_kept++;
                } else {
                    adrp_text_kept++;
                }
                continue;
            }

            uint32_t tmp = (rd == 17) ? 16 : 17;
            uint64_t stub_pc = base_addr + stub_cursor;
            uint64_t orig_pc_real = base_addr + off;
            uint64_t nominal_target_page = base_addr + (target_vm_page - text_vm_start);

            uint32_t stub[8];
            size_t n = 0;
            if (!fast_scratch) {
                stub[n++] = 0xF81F0FE0U | tmp; // str tmp, [sp, #-16]!
            }
            stub[n++] = EncodeAdrp(rd, stub_pc + n * 4, nominal_target_page);
            stub[n++] = 0xD53BD060U | tmp;                                         // mrs tmp, tpidrro_el0
            stub[n++] = 0x927DF000U | (tmp << 5) | tmp;                            // bic tmp, tmp, #7
            stub[n++] = 0xF9400000U | ((tls_key & 0xFFFU) << 10) | (tmp << 5) | tmp; // ldr tmp, [tmp, #key*8]
            stub[n++] = 0x8B000000U | (tmp << 16) | (rd << 5) | rd;                // add Xd, Xd, tmp
            if (!fast_scratch) {
                stub[n++] = 0xF84107E0U | tmp; // ldr tmp, [sp], #16
            }
            stub[n++] = EncodeBranch(stub_pc + n * 4, orig_pc_real + 4);

            std::memcpy(base + stub_cursor, stub, n * 4);
            uint32_t jmp = EncodeBranch(orig_pc_real, stub_pc);
            std::memcpy(base + off, &jmp, 4);

            stub_cursor += n * 4;
            adrp_data_rewritten++;
        }
        stub_bytes = static_cast<size_t>(stub_cursor - shared_span);

        pthread_jit_write_protect_np(1);
        sys_icache_invalidate(jit_region, jit_size);
        return true;
    }

    void InitPrivateData(uint8_t *private_data_base) const {
        std::memcpy(private_data_base, data_template.data(), data_template.size());
        uint64_t shared_text_base = reinterpret_cast<uint64_t>(jit_region);
        uint64_t priv_data_addr = reinterpret_cast<uint64_t>(private_data_base);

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
    }

    GuestEntryFn Entry() const {
        return reinterpret_cast<GuestEntryFn>(static_cast<uint8_t *>(jit_region) + entry_offset);
    }
};

// ============================================================================
// 2. Virtual Process runtime backed by production HmVThreadPool + SharedDataArena
// ============================================================================
struct VProc {
    uint64_t pid = 0;
    uint64_t peer_pid = 0;
    uint64_t rounds = 0;
    const AotImage *image = nullptr;
    HmSharedTextDataSlot data_slot {};

    // Single-slot lock-free SPSC mailbox + 8-byte lock-free HmVThreadWaiter!
    GuestIpcMsg slot_msg {};
    std::atomic<bool> has_msg {false};
    hm::HmVThreadWaiter recv_waiter {};

    std::atomic<bool> done {false};
    uint64_t checksum = 0;
    uint64_t ok = 0;
};

struct RunContext {
    hm::HmVThreadPool *pool = nullptr;
    std::unique_ptr<VProc[]> procs;
    size_t proc_count = 0;
    HostSyscallTable sys_table {};
    std::atomic<uint64_t> total_ipc_msgs {0};
};

static RunContext *g_ctx = nullptr;

static void SysVthreadYield(void) {
    hm::HmVThreadPool::YieldCurrent();
}

static int SysIpcSend(uint64_t target_pid, const GuestIpcMsg *msg) {
    if (!msg || target_pid >= g_ctx->proc_count) return -1;
    VProc *dst = &g_ctx->procs[target_pid];
    while (dst->has_msg.load(std::memory_order_acquire)) {
        hm::HmVThreadPool::YieldCurrent();
    }
    dst->slot_msg = *msg;
    dst->has_msg.store(true, std::memory_order_seq_cst);
    g_ctx->total_ipc_msgs.fetch_add(1, std::memory_order_relaxed);
    hm::HmVThreadPool::Wake(dst->recv_waiter);
    return 0;
}

static int SysIpcRecv(GuestIpcMsg *out_msg) {
    if (!out_msg) return -1;
    uint64_t self_pid = hm::HmVThreadPool::CurrentOwnerPid();
    VProc *self = &g_ctx->procs[self_pid];
    for (;;) {
        if (self->has_msg.load(std::memory_order_seq_cst)) {
            *out_msg = self->slot_msg;
            self->has_msg.store(false, std::memory_order_release);
            return 0;
        }
        hm::HmVThreadPool::ParkCurrent(self->recv_waiter);
    }
}

static uint64_t SysGetPid(void) {
    return hm::HmVThreadPool::CurrentOwnerPid();
}

static void VProcMainThunk(void *arg) {
    auto *p = static_cast<VProc *>(arg);
    p->image->Entry()(&g_ctx->sys_table, p->pid, p->peer_pid, p->rounds);
}

struct HelperArg {
    void (*fn)(uint64_t);
    uint64_t arg;
};
static void VProcHelperThunk(void *raw) {
    auto *ha = static_cast<HelperArg *>(raw);
    void (*fn)(uint64_t) = ha->fn;
    uint64_t arg = ha->arg;
    delete ha;
    fn(arg);
}

static int SysSpawnVthread(void (*fn)(uint64_t), uint64_t arg) {
    uint64_t pid = hm::HmVThreadPool::CurrentOwnerPid();
    int64_t delta = hm::HmVThreadPool::CurrentDataDelta();
    bool ok = g_ctx->pool->SpawnFiberRaw(
        hm::VThreadPriority::Background, delta, pid, VProcHelperThunk, new HelperArg{fn, arg});
    return ok ? 0 : -1;
}

static void SysReportDone(uint64_t proc_id, uint64_t checksum, uint64_t ok) {
    VProc *p = &g_ctx->procs[proc_id];
    p->checksum = checksum;
    p->ok = ok;
    p->done.store(true, std::memory_order_release);
}

struct MemSnapshot {
    double rss_mb = 0.0;
    size_t vm_regions = 0;
};

static MemSnapshot MeasureProcessMemory() {
    MemSnapshot snap;
    mach_task_basic_info_data_t info {};
    mach_msg_type_number_t count = MACH_TASK_BASIC_INFO_COUNT;
    if (task_info(mach_task_self(), MACH_TASK_BASIC_INFO,
                  reinterpret_cast<task_info_t>(&info), &count) == KERN_SUCCESS) {
        snap.rss_mb = static_cast<double>(info.resident_size) / (1024.0 * 1024.0);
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

static bool RunScaleTest(hm::HmVThreadPool &pool,
                         const AotImage &img_a,
                         const AotImage &img_b,
                         size_t num_pairs,
                         uint64_t rounds) {
    const size_t total_procs = num_pairs * 2;

    RunContext ctx;
    ctx.pool = &pool;
    ctx.proc_count = total_procs;
    ctx.procs = std::make_unique<VProc[]>(total_procs);
    ctx.sys_table = {
        SysVthreadYield,
        SysIpcSend,
        SysIpcRecv,
        SysGetPid,
        SysSpawnVthread,
        SysReportDone,
    };
    g_ctx = &ctx;

    const auto statsBefore = pool.Stats();
    auto t0 = std::chrono::steady_clock::now();

    // 1. Single-lock batch acquisition of all 2*num_pairs private __DATA slots!
    std::vector<HmSharedTextDataSlot> slots_a(num_pairs);
    std::vector<HmSharedTextDataSlot> slots_b(num_pairs);
    if (!hm_acquire_shared_text_data_slots_batch(num_pairs, img_a.data_template.size(), img_a.NominalDataBase(), slots_a.data()) ||
        !hm_acquire_shared_text_data_slots_batch(num_pairs, img_b.data_template.size(), img_b.NominalDataBase(), slots_b.data())) {
        std::fprintf(stderr, "Failed batch data slot acquisition!\n");
        return false;
    }

    // 2. Parallel 8-core InitPrivateData + zero-alloc SpawnFiberRaw!
    const size_t shards = std::min<size_t>(statsBefore.osWorkerCount, std::max<size_t>(1, num_pairs / 64));
    const size_t per_shard = (num_pairs + shards - 1) / shards;
    for (size_t s = 0; s < shards; ++s) {
        const size_t begin = s * per_shard;
        const size_t end = std::min(num_pairs, begin + per_shard);
        if (begin >= end) break;
        pool.SubmitTask(hm::VThreadPriority::Interactive, [&, begin, end]() {
            for (size_t i = begin; i < end; ++i) {
                uint64_t pid_a = i * 2;
                uint64_t pid_b = i * 2 + 1;

                VProc *pa = &ctx.procs[pid_a];
                pa->pid = pid_a;
                pa->peer_pid = pid_b;
                pa->rounds = rounds;
                pa->image = &img_a;
                pa->data_slot = slots_a[i];
                img_a.InitPrivateData(static_cast<uint8_t *>(pa->data_slot.base));

                VProc *pb = &ctx.procs[pid_b];
                pb->pid = pid_b;
                pb->peer_pid = pid_a;
                pb->rounds = rounds;
                pb->image = &img_b;
                pb->data_slot = slots_b[i];
                img_b.InitPrivateData(static_cast<uint8_t *>(pb->data_slot.base));

                pool.SpawnFiberRaw(hm::VThreadPriority::Background, pa->data_slot.dataDelta, pid_a,
                                   VProcMainThunk, pa);
                pool.SpawnFiberRaw(hm::VThreadPriority::Interactive, pb->data_slot.dataDelta, pid_b,
                                   VProcMainThunk, pb);
            }
        });
    }

    auto t_spawned = std::chrono::steady_clock::now();
    pool.Drain();
    auto t_done = std::chrono::steady_clock::now();

    const auto statsAfter = pool.Stats();
    MemSnapshot mem = MeasureProcessMemory();

    size_t ok_count = 0;
    std::unordered_set<uint64_t> checksums;
    checksums.reserve(total_procs);
    for (size_t i = 0; i < total_procs; ++i) {
        const auto &p = ctx.procs[i];
        if (p.done.load() && p.ok == 1) ok_count++;
        if (p.checksum != 0) checksums.insert(p.checksum);
    }

    hm_release_shared_text_data_slots_batch(num_pairs, slots_a.data());
    hm_release_shared_text_data_slots_batch(num_pairs, slots_b.data());

    const uint64_t switches = statsAfter.totalSwitches - statsBefore.totalSwitches;
    const uint64_t directSw = statsAfter.directFiberSwitches - statsBefore.directFiberSwitches;
    const uint64_t handoffs = statsAfter.directHandoffs - statsBefore.directHandoffs;
    const uint64_t steals = statsAfter.steals - statsBefore.steals;
    const uint64_t ipcs = ctx.total_ipc_msgs.load();
    const double spawn_ms = std::chrono::duration<double, std::milli>(t_spawned - t0).count();
    const double total_ms = std::chrono::duration<double, std::milli>(t_done - t0).count();
    const double sw_per_sec = (total_ms > 0.0) ? (switches / (total_ms / 1000.0)) : 0.0;
    const double ns_per_sw = (switches > 0) ? ((total_ms * 1e6 * static_cast<double>(statsAfter.osWorkerCount)) / switches) : 0.0;
    const double direct_pct = (switches > 0) ? (100.0 * static_cast<double>(directSw) / static_cast<double>(switches)) : 0.0;

    std::printf(
        "[procs=%5zu | vthreads=%5zu | os_thr=%2zu | rounds=%2llu] "
        "ok=%zu/%zu | total=%6.1fms (spawn=%4.1fms) | sw=%7llu (%.2fM/s, ~%.0fns/sw, direct=%.0f%%) | "
        "handoffs=%6llu steals=%5llu | RSS=%6.1fMB | VMAs=%4zu\n",
        total_procs, num_pairs * 3, statsAfter.osWorkerCount,
        static_cast<unsigned long long>(rounds),
        ok_count, total_procs, total_ms, spawn_ms,
        static_cast<unsigned long long>(switches), sw_per_sec / 1e6, ns_per_sw, direct_pct,
        static_cast<unsigned long long>(handoffs),
        static_cast<unsigned long long>(steals),
        mem.rss_mb, mem.vm_regions);

    g_ctx = nullptr;
    return ok_count == total_procs && checksums.size() == total_procs;
}

int main(int argc, char **argv) {
    std::string dir = (argc > 1) ? argv[1] : ".";
    bool fast_scratch = !(argc > 2 && std::strcmp(argv[2], "--safe-spill") == 0);

    hm::HmVThreadPool pool(8, 32 * 1024);
    uint32_t tls_key = hm::HmVThreadPool::DataDeltaTlsKey();

    std::printf("=== Harmonios Production AOT Shared-TEXT + Work-Stealing HmVThreadPool Benchmark ===\n");
    std::printf("Mode: %s stubs | TLS slot key=%u (tpidrro_el0 + 0x%x)\n",
                fast_scratch ? "FastScratch (24B, zero stack spill)" : "SafeSpill (32B)",
                tls_key, tls_key * 8);

    AotImage img_a, img_b;
    if (!img_a.LoadAndRewrite(dir + "/guest_a.dylib", tls_key, fast_scratch)) return 1;
    if (!img_b.LoadAndRewrite(dir + "/guest_b.dylib", tls_key, fast_scratch)) return 1;

    std::printf("AOT guest_a.dylib: insns=%zu, adrp_text_kept=%zu, adrp_data_const_kept=%zu (shared=%d), adrp_data_rewritten=%zu, stubs=%zuB, priv_data=%zuB, priv_rebases=%zu\n",
                img_a.total_insns, img_a.adrp_text_kept, img_a.adrp_data_const_kept,
                img_a.data_const_shared ? 1 : 0, img_a.adrp_data_rewritten,
                img_a.stub_bytes, img_a.data_template.size(), img_a.rebases.size());
    std::printf("AOT guest_b.dylib: insns=%zu, adrp_text_kept=%zu, adrp_data_const_kept=%zu (shared=%d), adrp_data_rewritten=%zu, stubs=%zuB, priv_data=%zuB, priv_rebases=%zu\n",
                img_b.total_insns, img_b.adrp_text_kept, img_b.adrp_data_const_kept,
                img_b.data_const_shared ? 1 : 0, img_b.adrp_data_rewritten,
                img_b.stub_bytes, img_b.data_template.size(), img_b.rebases.size());

    MemSnapshot base_mem = MeasureProcessMemory();
    std::printf("Baseline: RSS=%.1fMB VMAs=%zu\n\n", base_mem.rss_mb, base_mem.vm_regions);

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
        if (!RunScaleTest(pool, img_a, img_b, c.pairs, c.rounds)) {
            std::fprintf(stderr, "FAILED at %zu pairs!\n", c.pairs);
            all_ok = false;
            break;
        }
    }

    const auto vaCap = hm_query_va_slot_capacity();
    std::printf("\nSharedDataArena summary: chunks=%zu, live_after_release=%zu\n",
                vaCap.sharedTextDataChunks, vaCap.sharedTextDataSlotsAllocated);
    std::printf("Result: %s\n", all_ok ? "ALL PASSED (0 cross-process corruption)" : "FAILED");
    return all_ok ? 0 : 1;
}
