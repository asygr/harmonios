# AOT Shared-`__TEXT` + M:N Virtual Thread Scheduler Experiment (macOS ARM64)

## 1. Problem Statement

In Harmonios's single-host VPM architecture on 39-bit ARM64 devices (512 GiB user VA), virtual process concurrency was previously constrained by three coupled bottlenecks:

1. **60-process VA slot ceiling**: `CacheVaArena` (`native/platform/signed_guest_view.cpp`) reserves ~6.1 GiB per virtual process so each process has its own `dyld_shared_cache` mapping (`ADRP` PC-relative addressing binds `__TEXT` and `__DATA` together).
2. **`vm.max_map_count = 65530` VMA ceiling**: 60 live virtual processes consumed ~50,547 VMAs (~700–900 VMAs/process), triggering aggressive eviction at `procs >= 52`.
3. **Host OS thread explosion**: `GuestWorkers::Start()` eagerly spawned 8–24 OS `std::thread`s + 1 diagnostic timer `std::thread` per virtual process (55 processes -> ~747 host OS threads, >95% sleeping in workqueue/Mach waits).

## 2. Architecture (Upper-Layer Transparent)

All changes live in the offline AOT converter and native platform execution substrate; upper layers (ArkTS UI, `MachHub`, guest Mach-O binaries) require zero modifications:

1. **AOT Shared-`__TEXT` Rewriter & Auditor (`tools/converter/src/toolkit/shared_text_aot.rs`)**
   - Decodes ARM64 `ADRP` / `ADR` / `LDR literal` in `__TEXT`.
   - Keeps `__TEXT -> __TEXT` `ADRP` untouched (zero overhead).
   - Rewrites `__TEXT -> __DATA`/`__DATA_CONST` `ADRP` in-place to `B stub` (no code shift, preserves `x30`/LR, `NZCV`, and all live GPRs).
   - Supports two TLS delta sources: `X18Offset(u16)` (24 B / 6 insns for HarmonyOS/Linux ARM64) and `AppleTpidrroSlot(u16)` (32 B / 8 insns for macOS ARM64 experiments).
   - Classifies Mach-O rebase targets into `SharedText` vs `PrivateData` domains.
2. **Coalesced Private `__DATA` Slot Arena (`native/platform/signed_guest_view.{h,cpp}`)**
   - Adds `hm_acquire_shared_text_data_slot`, `hm_release_shared_text_data_slot`, and `hm_query_va_slot_capacity`.
   - Packs multiple 16 KiB-aligned per-process private `__DATA` slices into large mmap chunks (O(N/64) VMAs) with `MADV_DONTNEED` physical reclamation on release and 100% slot reuse.
   - `vpm_simulator.cpp` dynamically lifts the legacy `procs >= 52` pressure threshold when `vaCap.sharedTextActive` is true.
3. **M:N Virtual Thread Scheduler & Global OS Worker Pool (`native/platform/vthread_pool.{h,cpp}`, `native/platform/vthread_switch.S`)**
   - Cross-platform ARM64 cooperative context switch (`hm_vthread_switch`) with safe Enqueue-after-Switch semantics (`YieldCurrent`, `ParkCurrent`, `Wake`).
   - Dual-priority ready queues (`Interactive` vs `Background`), coalesced `HmVThreadStackArena` (O(1) stack VMAs), and a single shared timer wheel thread.
   - Transparently integrated into `GuestWorkers` (`native/platform/execution_probe/workers.{h,cpp}`) behind the `HM_VTHREAD_POOL` feature gate: replaces per-process timer threads with the shared timer wheel and reduces idle background daemon OS worker counts.

## 3. macOS ARM64 Verification Evidence

Executed via `tests/aot_vproc_poc/run_benchmark.sh` and `cargo test` on Apple Silicon (`Darwin 27.0.0 arm64`):

### 3.1 Scale & Isolation Benchmark (`guest_a.dylib` + `guest_b.dylib`, 8 OS workers)

| Virtual Processes | Virtual Threads | OS Workers | Isolation Check | Spawn Time | Run Time | Context Switch Throughput | IPC Messages | Total RSS | Kernel VMAs |
|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|
| 100 | 150 | 8 | 100 / 100 PASS | 0.3 ms | 1.7 ms | 1.97 M/s | 2,000 | 7.2 MB | 67 (+2) |
| 500 | 750 | 8 | 500 / 500 PASS | 1.9 ms | 8.2 ms | 2.00 M/s | 10,000 | 27.8 MB | 67 (+2) |
| 1,000 | 1,500 | 8 | 1,000 / 1,000 PASS | 2.7 ms | 23.3 ms | 1.41 M/s | 20,000 | 53.5 MB | 68 (+3) |
| 2,000 | 3,000 | 8 | 2,000 / 2,000 PASS | 5.7 ms | 44.2 ms | 1.49 M/s | 40,000 | 105.0 MB | 70 (+5) |
| 5,000 | 7,500 | 8 | 5,000 / 5,000 PASS | 14.3 ms | 95.0 ms | 0.94 M/s | 50,000 | 258.7 MB | 76 (+11) |
| 10,000 | 15,000 | 8 | 10,000 / 10,000 PASS | 25.0 ms | 174.5 ms | 1.02 M/s | 100,000 | 515.7 MB | 85 (+20) |
| **20,000** | **30,000** | **8** | **20,000 / 20,000 PASS** | **49.8 ms** | **417.3 ms** | **0.49 M/s** | **100,000** | **1,029.7 MB** | **102 (+37)** |

### 3.2 V2 Optimization Pass (Work-Stealing + Lock-Free Waiter + Direct Handoff + FastScratch Stubs)

Added a second optimization pass directly in production `HmVThreadPool` and `shared_text_aot.rs`:
- **Per-worker local run queues + work stealing + batch pull** (eliminates global `rqMu_` contention and unnecessary `condvar` futex wakes via `sleepingWorkers_` gating).
- **Lock-free single-slot `runNext` Direct IPC Handoff** (cache-hot same-core wakeup without touching any mutex).
- **8-byte lock-free `HmVThreadWaiter`** (single `std::atomic<uintptr_t>` with `seq_cst` to prevent ARM64 Store-Load lost-wakeups).
- **Inline `tpidrro_el0` TLS `data_delta` write + same-process skip** and **pooled `HmVThreadFiber` descriptors**.
- **FastScratch AOT stubs** (`SharedTextStubMode::FastScratch`): eliminates stack spill traffic (16 B / 4 insns on OHOS, 24 B / 6 insns on macOS).

| Scale (Procs / VThreads) | V1 Total | V2 Total | **V3 Total** | V1->V3 Speedup | V3 Direct Switch % | V1 RSS -> **V3 RSS** | V2 VMAs -> **V3 VMAs** |
|---|---:|---:|---:|---:|---:|---:|---:|
| 100 / 150 | 1.8 ms | 1.2 ms | **1.2 ms** | 1.5x | 69% | 7.2 MB -> **6.7 MB** | 85 -> **83** |
| 500 / 750 | 9.6 ms | 6.4 ms | **5.7 ms** | 1.7x | **96%** | 27.8 MB -> **24.2 MB** | 97 -> **87** |
| 1,000 / 1,500 | 27.5 ms | 13.6 ms | **10.4 ms** | **2.6x** | 78% | 53.5 MB -> **50.4 MB** | 106 -> **92** |
| 2,000 / 3,000 | 47.4 ms | 52.3 ms | **27.2 ms** | 1.7x | **96%** | 105.0 MB -> **101.4 MB** | 131 -> **103** |
| 5,000 / 7,500 | 114.0 ms | 52.1 ms | **37.4 ms** | **3.0x** | 84% | 259.2 MB -> **172.5 MB** | 179 -> **115** |
| 10,000 / 15,000 | 275.6 ms | 101.9 ms | **85.5 ms** | **3.2x** | 76% | 515.5 MB -> **289.2 MB** | 257 -> **142** |
| **20,000 / 30,000** | 1,205.5 ms | 260.2 ms | **162.2 ms** | **7.4x** | 71% | 862.3 MB -> **518.5 MB (-40%)** | 462 -> **182 (-61%)** |

V3 key changes:
- **O(1) per-stride free lists** in `SharedTextPrivateDataArena` (`native/platform/signed_guest_view.cpp`, eliminating O(N^2) linear scans at 20k procs) and 256 slots/chunk packing (313 chunks -> **80 chunks**).
- **Lock-free Chase-Lev work-stealing deque (`LockFreeFiberDeque`)** + **1x Fiber-to-Fiber direct context switch** (bypasses `WorkerLoop` on up to **96%** of switches) + **zero-alloc `SpawnFiberRaw`** + **per-worker local fiber/stack caches**.
- **`__attribute__((noinline))` TLS accessors** to prevent Clang `-O2` from caching a `thread_local` address in callee-saved registers across cross-core fiber migrations.

### 3.3 Production Component Tests
- `tests/native_vthread_pool.cpp`:
  - `SharedTextPrivateDataArena`: 512 concurrent 256 KiB slots allocated in 8 chunks, zero cross-slot corruption, 100% reuse on release/re-acquire with 0 new chunks.
  - `HmVThreadPool`: 2,000 cooperative fibers on 8 OS workers dropped from 37.0 ms (V1) -> 8.8 ms (V2) -> **5.5 ms (V3, 6.7x faster)**.
  - `SharedTimerWheel`: 1 fired, 1 canceled.
- `cargo test --manifest-path tools/converter/Cargo.toml --lib shared_text_aot`: **2 passed; 0 failed**.
- `cargo test --manifest-path tools/converter/Cargo.toml --lib cache_pack`: **8 passed; 0 failed** (1 ignored).

## 4. Remaining Boundaries (Not Yet Verified on Device)

- Full iOS 27 `dyld_shared_cache` integration (including handling 32-bit cross-segment relative pointers in ObjC Relative Method Lists and Swift metadata) is the next phase.
- HarmonyOS 6.0 physical device (`aarch64-unknown-linux-ohos`) build and runtime verification has not yet been run for this branch.
