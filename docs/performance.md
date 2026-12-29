# Harmonios performance profiling

Use `harmonios performance` with a host build from `tools/build_host_tools.sh`.
The command runs on Python 3.10 or later. The same implementation is available
as `python3 tools/performance.py` for worktrees with an older host binary.

For device recording and configuration, the host resolves HDC from an explicit
`--hdc` argument (before the subcommand), `DEVECO_SDK_HOME`, `PATH`, then the
legacy macOS DevEco Studio path. For example, on Linux:

```sh
harmonios performance --hdc /path/to/sdk/toolchains/hdc record --pid 12345 --output artifacts/perf-baseline
```

Offline `report` only reads existing captures and does not require HDC or DevEco.

The offline report compares render timings and CPU callchains across captures.
For a stock release or other capture without `HarmoniosPerf` markers, opt in
to an **uncorrelated native-only report** instead:

```sh
harmonios performance report artifacts/perf-baseline --native-only \
  --output artifacts/perf-native-report
```

This mode retains CPU callchains grouped by PID/TID and labels render-phase
metrics as unmeasured; it ignores marker logs even if present. Guest cache
symbolization options cannot be combined with it. It does not infer FPS,
GPU timing or a render bottleneck from CPU samples. The default report still
requires instrumented phases, and both modes require actual CPU samples
recorded with the monotonic clock.

Use the instrumented runtime HSP with the original debug guest HAPs. The mode
control is in the debug bundle's shared private files. The runtime reads it
once per host process, so each mode needs a cold host start.

```sh
python3 tools/build_runtime_candidate.py --output artifacts/perf-build
hdc install -r artifacts/perf-build/runtime-1000041.hsp
harmonios performance configure baseline
```

Launch your guest as usual, bring its ability to the foreground with
`aa start` if needed, and obtain `rootTid` from its `ManagedGuestState`.
Start the recorder immediately before exercising the workload. Use `--tid`
for a single guest thread, repeat it for multiple, or use `--pid` to include
the host's other threads. Keep the original capture, raw dump and marker log.

```sh
harmonios performance record --tid 12345 --seconds 18 \
  --tap 965 973 --tap 1015 973 --repeat 4 --interval 1.5 \
  --output artifacts/perf-baseline

harmonios performance configure skip-layer-layout
# Restart the host and repeat the same workload with its new rootTid.
harmonios performance configure skip-layer-display
# Restart the host and repeat the same workload with its new rootTid.
harmonios performance configure off
```

Each treatment omits one call inside the per-layer walk. Layout at the window
and root view, explicit post-input invalidation, CATransaction flush and
CARenderer still run. Check callbacks and presented pixels with the existing
Toggle, Navigation and Counter fixtures before considering either treatment
for default use. To restore uninstrumented execution, set `off` and restart
the host.

Generate an offline HTML comparison and machine-readable JSON. Omit the cache
options to analyze timing and use hiperf's raw native symbols. For guest
symbolization, provide the matching cache's JSON image table and its primary
dyld cache, with accessible subcaches. Use a different ipsw index for each
cache build. Produce the table with `harmonios cache-info <cache>`. The index is rebuildable and may exceed 1 GiB.

```sh
harmonios performance report artifacts/perf-baseline artifacts/perf-layout \
  artifacts/perf-display --cache-info path/to/cache-info.json \
  --dyld-cache path/to/dyld_shared_cache_arm64e \
  --symbol-index /private/tmp/harmonios-perf-build.a2s \
  --output artifacts/perf-report
```

Phases use half-open `CLOCK_MONOTONIC` intervals joined by PID and TID.
The frame ID identifies a continuous refresh attempt, including idle attempts
that finish before rendering. The layout and display totals measure explicit
calls issued by Harmonios, including method lookup and the call itself.
`carender` measures the update-rect, render and end-frame sequence. It excludes
begin-frame, fence, readback and present. The report keeps samples outside the
instrumented phases, including other threads, and shows zero-overlap captures.
Samples use frame-pointer unwinding and reflect CPU sampling, while phase
durations are wall-clock time. Image attribution uses the innermost captured
guest frame. `objc_msgSend_samples` counts dispatch symbols at that attribution
point, including guest stubs. The group also counts samples with a dispatch
symbol anywhere in the captured stack. An unresolved libobjc address stays
unresolved. Its next caller
is taken from the next distinct frame captured by hiperf, which can omit inlined or unwound frames.
The optional async CARenderer worker and the legacy first-snapshot path have
no continuous-refresh phase markers.

## Guest TLS breakpoint route on HarmonyOS ARM64

The runtime installation writes `1:input` for the next host process. To set a
different mode, send a file whose
first byte is `1` with HDC `file send -b fun.oboard.hamintosh` to
`data/storage/el2/base/files/harmonios-fast-sigtrap`. Use `0` and restart the
host to return to standard routing. The same signed runtime HSP supports both
settings. Keep the runtime package fixed when comparing them.

The route recognizes the runtime's TLS breakpoints in the active guest's cache
until that guest's first successful Apple frame submission to the native window.
The saved system handler receives other breakpoints and all subsequent
breakpoints for that guest. The kernel action keeps its flags, mask and restorer.
The action layout mirrors the
[OpenHarmony musl definition](https://github.com/openharmony/third_party_musl/blob/master/src/internal/ksigaction.h).

The candidate input scope is enabled with file content `1:input`. Before each
touch dispatch, a navigation-controller tree clears the input route. Other
controls enable it for one second of guest execution. The content
`1:continuous` leaves the route active for the process lifetime and has failed
Navigation acceptance. Measure pixel-correct Toggle interaction and Navigation
push/back separately for each runtime package before relying on input routing.

For a separate touch-response gate, the Toggle verifier accepts an explicit
`--max-callback-ms` limit. It compares the unique source release timestamp
with `valueChanged` on the monotonic clock. A missing or ambiguous release
fails the requested gate; without the option latency remains reported but
unjudged. The threshold is chosen for the experiment and does not define a
frame-rate or transition-quality target. Color, thumb position, SwiftUI body,
frame pacing, and transition clipping remain separate checks.

Frame reports include `pixelMetricsSampled`. A false value means that frame's
hash and pixel counts were not measured; the zero fields are placeholders,
not evidence of a black or unchanged frame. Sampling is independent per guest.
`validFrameCount` counts sampled, visible, nonempty Apple frames, not every
presented frame. Consumers comparing content hashes must require
`pixelMetricsSampled: true` and should not infer a frame rate from that count.
