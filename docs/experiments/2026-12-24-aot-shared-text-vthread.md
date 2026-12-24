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

| Scale (Procs / VThreads) | V1 Total | **V2 Total** | Speedup | V1 Throughput | **V2 Throughput** | V1 RSS | **V2 RSS** |
|---|---:|---:|---:|---:|---:|---:|---:|
| 100 / 150 | 1.8 ms | **1.2 ms** | 1.5x | 2.25 M/s | **6.66 M/s (3.0x)** | 7.2 MB | **6.8 MB** |
| 500 / 750 | 9.6 ms | **6.4 ms** | 1.5x | 2.04 M/s | **6.61 M/s (3.2x)** | 27.8 MB | **22.6 MB** |
| 1,000 / 1,500 | 27.5 ms | **13.6 ms** | 2.0x | 1.37 M/s | **5.72 M/s (4.2x)** | 53.5 MB | **37.4 MB** |
| 5,000 / 7,500 | 114.0 ms | **52.1 ms** | 2.2x | 0.88 M/s | **2.47 M/s (2.8x)** | 259.2 MB | **147.3 MB (-43%)** |
| 10,000 / 15,000 | 275.6 ms | **101.9 ms** | 2.7x | 0.71 M/s | **2.74 M/s (3.9x)** | 515.5 MB | **263.9 MB (-49%)** |
| 20,000 / 30,000 | 1,205.5 ms | **260.2 ms** | **4.6x** | 0.18 M/s | **1.07 M/s (5.9x)** | 862.3 MB | **602.4 MB (-30%)** |

### 3.3 Production Component Tests
- `tests/native_vthread_pool.cpp`:
  - `SharedTextPrivateDataArena`: 512 concurrent 256 KiB slots allocated in 8 chunks, zero cross-slot corruption, 100% reuse on release/re-acquire with 0 new chunks.
  - `HmVThreadPool`: 2,000 cooperative fibers on 8 OS workers dropped from 37.0 ms (16 stackChunks) to **8.8 ms (4 stackChunks, 4.2x faster, -75% stack arena memory)**.
  - `SharedTimerWheel`: 1 fired, 1 canceled.
- `cargo test --manifest-path tools/converter/Cargo.toml --lib shared_text_aot`: **2 passed; 0 failed**.
- `cargo test --manifest-path tools/converter/Cargo.toml --lib cache_pack`: **8 passed; 0 failed** (1 ignored).

## 4. Remaining Boundaries (Not Yet Verified on Device)

- Full iOS 27 `dyld_shared_cache` integration (including handling 32-bit cross-segment relative pointers in ObjC Relative Method Lists and Swift metadata) is the next phase.
- HarmonyOS 6.0 physical device (`aarch64-unknown-linux-ohos`) build and runtime verification has not yet been run for this branch.
