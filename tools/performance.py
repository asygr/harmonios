#!/usr/bin/env python3
"""Record and correlate on-device Harmonios render phases with hiperf stacks."""

import argparse
from bisect import bisect_right
from collections import Counter, defaultdict
from html import escape
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import uuid

LEGACY_HDC = '/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc'
BUNDLE = 'fun.oboard.harmonios'
CONTROL = 'data/storage/el2/base/files/harmonios-performance'
MODES = ('off', 'baseline', 'skip-layer-layout', 'skip-layer-display')
PHASES = ('prepare', 'walk', 'flush', 'carender')
OBJC_MSGSEND = re.compile(r'objc_msgSend(?:\w*)\b')
CALLCHAIN = re.compile(r'^\s+\d+:(0x[\da-f]+)\s*:\s*(.*?)@([^@]+):\d+$')


def resolve_hdc(explicit=None):
    """Locate HDC on the host; keep offline reports independent of an SDK."""
    if explicit is not None:
        if resolved := shutil.which(explicit):
            return resolved
        raise ValueError(f'HDC executable not found: {explicit}')

    sdk = os.environ.get('DEVECO_SDK_HOME')
    candidates = []
    if sdk:
        sdk = Path(sdk).expanduser()
        # DevEco installations may expose the SDK root or the toolchains directory.
        for directory in (sdk / 'default/openharmony/toolchains',
                          sdk / 'openharmony/toolchains', sdk / 'toolchains', sdk):
            candidates.extend(str(directory / name) for name in ('hdc', 'hdc.exe'))
    candidates.extend(('hdc', LEGACY_HDC))
    for candidate in candidates:
        if resolved := shutil.which(candidate):
            return resolved
    raise ValueError('HDC not found. Set DEVECO_SDK_HOME, add hdc to PATH, '
                     'or pass --hdc /path/to/hdc before the subcommand.')


def device(args, *command, **kwargs):
    return subprocess.run([args.hdc, *(['-t', args.device] if args.device else []), *command],
                          check=True, text=True, **kwargs)


def configure(args):
    with tempfile.TemporaryDirectory() as folder:
        source = Path(folder, 'mode')
        readback = Path(folder, 'readback')
        source.write_text(args.mode + '\n')
        device(args, 'file', 'send', '-b', args.bundle, str(source), CONTROL)
        device(args, 'file', 'recv', '-b', args.bundle, CONTROL, str(readback))
        if not readback.exists() or readback.read_bytes() != source.read_bytes():
            raise RuntimeError('Device performance mode readback did not match')
    print(f'{args.mode} takes effect on next process start')


def record(args):
    parent = next(path for path in args.output.resolve().parents if path.is_dir())
    if shutil.disk_usage(parent).free < 8 * 1024**3:
        raise RuntimeError('8 GiB disk reserve')
    if args.tap and 0.6 + len(args.tap) * args.repeat * args.interval >= args.seconds:
        raise ValueError('Capture duration must cover all requested tap intervals')
    args.output.mkdir(parents=True, exist_ok=False)
    target = '/data/local/tmp/harmonios-' + uuid.uuid4().hex + '.perf'
    selector = ['-t', ','.join(map(str, args.tid))] if args.tid else ['-p', str(args.pid)]
    command = ['hiperf', 'record', *selector, '-d', str(args.seconds), '-f', str(args.frequency),
               '--clockid', 'monotonic', '-s', 'fp', '-o', target]
    (args.output / 'capture.json').write_text(json.dumps({'command': command, 'taps': args.tap,
                                                         'repeat': args.repeat, 'interval': args.interval}, indent=2))
    hdc = [args.hdc, *(['-t', args.device] if args.device else [])]
    try:
        with (args.output / 'record.log').open('w') as log:
            with subprocess.Popen([*hdc, 'shell', *command], stdout=log, stderr=subprocess.STDOUT) as proc:
                # hiperf may buffer its "Start Profiling" line until exit.
                # Use timestamp overlap in report as the capture coverage check.
                if args.tap:
                    time.sleep(0.6)
                for _ in range(args.repeat):
                    for x, y in args.tap:
                        if proc.poll() is not None:
                            raise RuntimeError('hiperf ended before the final tap')
                        device(args, 'shell', 'uitest', 'uiInput', 'click', str(x), str(y),
                               stdout=log, stderr=subprocess.STDOUT)
                        time.sleep(args.interval)
                if proc.wait(timeout=args.seconds + 20):
                    raise RuntimeError('hiperf failed. See record.log')
        if not re.search(r'Sample records: [1-9]\d*', (args.output / 'record.log').read_text()):
            raise RuntimeError('hiperf produced no samples. See record.log')
        with (args.output / 'hilog.txt').open('w') as log:
            device(args, 'shell', 'hilog', '-x', '-T', 'HarmoniosPerf', stdout=log)
        with (args.output / 'dump.txt').open('w') as dump:
            device(args, 'shell', 'hiperf', 'dump', '-i', target, stdout=dump)
        device(args, 'file', 'recv', target, str(args.output / 'capture.perf'))
        if not (args.output / 'capture.perf').stat().st_size:
            raise RuntimeError('hiperf artifact is empty')
    finally:
        device(args, 'shell', 'rm', '-f', target)


def samples(path):
    sample = None
    for line in path.open(errors='replace'):
        if line.startswith('record '):
            if sample and 'time' in sample and 'pid' in sample:
                yield sample
            sample = {'chain': []} if line.startswith('record sample:') else None
        if sample is None:
            continue
        if match := re.match(r'  pid (\d+), tid (\d+)', line):
            sample['pid'], sample['tid'] = map(int, match.groups())
        elif match := re.match(r'  time (\d+)', line):
            sample['time'] = int(match[1])
        elif match := re.match(r'  ip ([\da-f]+)', line):
            sample['ip'] = int(match[1], 16)
        elif match := CALLCHAIN.match(line):
            sample['chain'].append((int(match[1], 16), match[2], match[3]))
    if sample and 'time' in sample and 'pid' in sample:
        yield sample


def markers(path):
    frames, windows = {}, defaultdict(list)
    for line in path.open(errors='replace'):
        values = dict(re.findall(r'(\w+)=([\w-]+)', line))
        if not {'frame_id', 'pid', 'tid', 'guest'} <= values.keys():
            continue
        key = tuple(int(values[k]) for k in ('pid', 'tid', 'guest', 'frame_id'))
        if 'phase' in values:
            windows[key[:2]].append((int(values['start_ns']), int(values['end_ns']), values['phase'], key))
        elif 'cache_base' in values:
            frames[key] = {k: int(v, 16 if k == 'cache_base' else 10) for k, v in values.items()}
    for key, rows in windows.items():
        rows.sort()
        if any(left[1] > right[0] for left, right in zip(rows, rows[1:])):
            raise ValueError(f'Overlapping render markers for PID/TID {key}')
    return frames, windows


def cache_lookup(info):
    if info is None:
        return lambda pc, base: (None, None)
    images = sorted((item['address'], Path(item['path']).name) for item in info['images'])
    starts = [address for address, _ in images]

    def lookup(pc, base):
        unslid = pc - base + info['preferredBase']
        index = bisect_right(starts, unslid) - 1
        if base and index >= 0 and 0 <= pc - base < info['regionSize']:
            return images[index][1], unslid
        return None, None
    return lookup


def invoke_symbolizer(addresses, args):
    if not args.dyld_cache or not addresses:
        return {}
    if not args.symbol_index:
        raise ValueError('--dyld-cache requires a writable --symbol-index path')
    # Build the ipsw index once, then reuse it across captures from this cache.
    with tempfile.TemporaryDirectory() as folder:
        source = Path(folder, 'addresses.txt')
        source.write_text(''.join(f'{address:#x}\n' for address in sorted(addresses)))
        result = Path(folder, 'symbols.json')
        subprocess.run(['ipsw', 'dyld', 'a2f', str(args.dyld_cache), '-i', str(source),
                        '-c', str(args.symbol_index), '-j', '-o', str(result), '--no-color'],
                       stdout=subprocess.DEVNULL, check=True)
        return {item['addr']: (Path(item['image']).name, item['name'])
                for item in json.loads(result.read_text()) if item.get('name')}


def objc_kind(name):
    if OBJC_MSGSEND.search(name):
        return 'objc_msgSend'
    if re.search(r'(?:retain|release|autorelease|dealloc)', name, re.I):
        return 'retain/release'
    if re.search(r'(?:alloc|constructInstance)', name, re.I):
        return 'allocation'
    return 'other libobjc'


def analyze(folder, args, info):
    native_only = args.native_only
    with (folder / 'dump.txt').open() as dump:
        header = dump.read(8192)
    if 'use_clockid 1' not in header or not re.search(r'\bclockid 1\b', header):
        raise ValueError('Capture must use hiperf --clockid monotonic')
    all_samples = list(samples(folder / 'dump.txt'))
    if not all_samples:
        raise ValueError('Capture has no CPU samples')
    marker_path = folder / 'hilog.txt'
    if native_only:
        frames, windows = {}, {}
    else:
        frames, windows = markers(marker_path) if marker_path.is_file() else ({}, {})
        if not windows:
            raise ValueError('Capture has no HarmoniosPerf phase markers; use --native-only '
                             'for an uncorrelated CPU callchain report, or record with '
                             'an instrumented runtime for render-phase timings')
    starts = {key: [row[0] for row in rows] for key, rows in windows.items()}
    cache = cache_lookup(info)
    start = min(row['time'] for row in all_samples)
    end = max(row['time'] for row in all_samples)
    cache_bases = {key[:2]: row['cache_base'] for key, row in frames.items()}
    in_capture = {}
    for rows in windows.values():
        for low, high, phase, key in rows:
            if key in frames and high >= start and low <= end:
                row = in_capture.setdefault(key, dict(frames[key], objc_msgSend_samples=0))
                row[phase + '_ns'] = high - low
                row.setdefault('phase_windows', {})[phase] = [low, high]
    matched = []
    addresses = set()
    groups = defaultdict(Counter)
    for sample in all_samples:
        thread = sample['pid'], sample['tid']
        sweep = sample['time']
        index = bisect_right(starts.get(thread, ()), sweep) - 1
        window = windows[thread][index] if index >= 0 else None
        if native_only:
            phase = 'native-only'
        else:
            phase = window[2] if window and sweep < window[1] else 'outside phases'
        chain = []
        raw = sample['chain']
        if 0 < sample.get('ip', 0) < 1 << 56 and (not raw or raw[0][0] != sample['ip']):
            raw = [(sample['ip'], 'sample IP', '?'), *raw]
        for pc, name, module in raw:
            lib = Path(module).name
            guest_lib, address = cache(pc, cache_bases.get(thread, 0)) if lib in ('libhm_ioscache.so', '?') else (None, None)
            if guest_lib:
                addresses.add(address)
                chain.append((guest_lib, address, ''))
            else:
                chain.append((lib, None, f'{name} {pc:#x}' if name == 'sample IP' else name.split('[')[0]))
        matched.append((thread, phase, chain, window[3] if phase in PHASES else None))
    symbols = invoke_symbolizer(addresses, args)
    stacks, callers = defaultdict(Counter), defaultdict(Counter)
    for thread, phase, chain, frame in matched:
        group = thread, phase
        groups[group]['samples'] += 1
        if not chain:
            continue
        names = [symbols.get(addr, (lib, f'{addr:#x}' if addr is not None else name))
                 for lib, addr, name in chain]
        groups[group]['leaf:' + names[0][0]] += 1
        if any(OBJC_MSGSEND.search(name) for _, name in names):
            groups[group]['objc_msgSend on stack'] += 1
        guest_index = next((index for index, (_, address, _) in enumerate(chain) if address is not None), None)
        if guest_index is not None:
            library, symbol = names[guest_index]
            groups[group]['guest:' + library] += 1
            if OBJC_MSGSEND.search(symbol):
                groups[group]['objc_msgSend_samples'] += 1
                if frame in in_capture:
                    row = in_capture[frame]
                    row['objc_msgSend_samples'] += 1
            if library == 'libobjc.A.dylib':
                kind = objc_kind(symbol) if chain[guest_index][1] in symbols else 'unresolved libobjc'
                groups[group][kind] += 1
                caller = next((item for item in names[guest_index + 1:] if item != (library, symbol)),
                              ('?', 'unwound stack ended'))
                callers[group][(kind, symbol, *caller)] += 1
        stacks[group][tuple(f'{lib} · {name}' for lib, name in names)] += 1
    return {'label': str(folder.name), 'mode': 'native-only' if native_only else 'phase-correlated',
            'all_samples': len(all_samples),
            'matched_samples': sum(count['samples'] for (_, phase), count in groups.items() if phase in PHASES),
            'symbolized_addresses': len(symbols), 'guest_addresses': len(addresses),
            'frames': list(in_capture.values()),
            'sample_window_ns': [start, end],
            'groups': [{'pid': thread[0], 'tid': thread[1], 'phase': phase, 'counts': dict(count),
                        'stacks': stacks[(thread, phase)].most_common(),
                        'objc_callers': callers[(thread, phase)].most_common()}
                       for (thread, phase), count in sorted(groups.items())]}


def html_report(runs):
    """Produce one offline report with native disclosure controls and inline bars."""
    def table(headers, rows):
        return ('<div class="table" tabindex="0"><table><thead><tr>' +
                ''.join(f'<th scope="col">{header}</th>' for header in headers) +
                '</tr></thead><tbody>' + ''.join('<tr>' + ''.join(f'<td>{cell}</td>' for cell in row) +
                                                '</tr>' for row in rows) + '</tbody></table></div>')

    def duration(ns):
        return f'{ns / 1e6:.2f}' if ns is not None else '—'

    def frame_stages(frame):
        return [duration(frame.get(phase + '_ns')) for phase in PHASES]

    def group_report(group):
        counts = group['counts']
        guest = [(name.removeprefix('guest:'), n) for name, n in counts.items() if name.startswith('guest:')]
        distribution = []
        for name, number in sorted(guest, key=lambda item: -item[1]):
            percent = number * 100 / counts['samples']
            distribution.append([escape(name), number, f'{percent:.1f}%',
                                 f'<meter min="0" max="100" value="{percent:.2f}">{percent:.1f}%</meter>'])
        objcs = [[n, escape(kind), escape(symbol), escape(f'{module} · {caller}')]
                 for (kind, symbol, module, caller), n in group['objc_callers']]
        stacks = ''.join(f'<details><summary>{count} × {escape(stack[0])}</summary><pre>' +
                         escape('\n'.join(stack)) + '</pre></details>' for stack, count in group['stacks'][:40])
        obj_counts = ', '.join(f'{name} {counts.get(name, 0)}' for name in
                               ('objc_msgSend_samples', 'objc_msgSend on stack', 'retain/release',
                                'allocation', 'other libobjc', 'unresolved libobjc'))
        return (f'<details class="group"><summary>TID {group["tid"]} · {escape(group["phase"])} · '
                f'{counts["samples"]} samples</summary><p>PID {group["pid"]} · {obj_counts}</p>' +
                (table(['Innermost guest image', 'Samples', 'Of group', 'Share'], distribution) if distribution
                 else '<p>No attributed guest frames.</p>') +
                (table(['Samples', 'libobjc category', 'Function', 'Next distinct unwound caller'], objcs) if objcs else '') +
                '<h4>Most frequent full callchains</h4>' + stacks + '</details>')

    overview = []
    phase_rows = []
    sections = []
    for run in runs:
        frames = run['frames']
        completed = [frame for frame in frames if all(phase + '_ns' in frame for phase in PHASES)]
        total = [sum(frame[phase + '_ns'] for phase in PHASES) for frame in completed]
        def median(key, divisor=1):
            values = [frame[key] for frame in completed if key in frame]
            return f'{statistics.median(values) / divisor:.2f}' if values else '—'
        native_only = run['mode'] == 'native-only'
        overview.append([escape(run['label']), run['mode'], '—' if native_only else len(completed),
                         f'— / {run["all_samples"]}' if native_only else f'{run["matched_samples"]} / {run["all_samples"]}',
                         *[median(phase + '_ns', 1e6) for phase in PHASES],
                         duration(statistics.median(total)) if total else '—',
                         median('layoutIfNeeded_count'), median('layoutIfNeeded_total_ns', 1e6),
                         median('displayIfNeeded_count'), median('displayIfNeeded_total_ns', 1e6)])
        for phase in PHASES:
            value = median(phase + '_ns', 1e6)
            if value != '—':
                phase_rows.append([escape(run['label']), phase, value])
        rows = [[frame['frame_id'], frame['tid'], MODES[frame['mode']], *frame_stages(frame),
                 frame['layoutIfNeeded_count'], duration(frame['layoutIfNeeded_total_ns']),
                 frame['displayIfNeeded_count'], duration(frame['displayIfNeeded_total_ns']),
                 frame['objc_msgSend_samples']] for frame in sorted(frames, key=lambda row: (row['pid'], row['frame_id']))]
        if native_only:
            details = ('<p><strong>Native-only capture.</strong> GPU/render-phase timings and '
                       'guest-address attribution were not measured. The following CPU '
                       'callchains have no phase attribution.</p><h3>Native stacks</h3>')
        else:
            details = (f'<p>Named {run["symbolized_addresses"]} of {run["guest_addresses"]} sampled guest addresses.</p>' +
                       ('' if run['matched_samples'] else '<p>No sample overlapped the instrumented phases.</p>') +
                       '<details><summary>Frame measurements</summary>' +
                       table(['Frame', 'TID', 'Mode', *PHASES, 'Layout calls', 'Layout ms', 'Display calls',
                              'Display ms', 'objc_msgSend samples'], rows) +
                       '</details><h3>Stages and stacks</h3>')
        sections.append(f'<section><h2>{escape(run["label"])}</h2>' + details +
                        ''.join(group_report(group) for group in run['groups']) + '</section>')
    max_ms = max((float(row[-1]) for row in phase_rows), default=1) or 1
    timing_chart = [row + [f'<meter min="0" max="{max_ms}" value="{row[-1]}">{row[-1]} ms</meter>']
                    for row in phase_rows]
    return ('''<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Harmonios Performance</title>
<style>
body {max-width: 78rem; margin: auto; padding: 2rem max(1rem, 4vw); font: 1rem/1.55 system-ui; color: #172538; background: #f7f9fc}
h1 {font-size: clamp(1.8rem, 4vw, 3rem); margin: 0}
h2, h3, h4 {margin-bottom: .5rem}
section {padding: 1rem; margin: 1rem 0; background: white; border: 1px solid #d8e1ec; border-radius: .6rem}
.table, pre {overflow-x: auto}
table {border-collapse: collapse; width: 100%; text-align: left; font-variant-numeric: tabular-nums}
td, th {padding: .45rem .65rem; border-bottom: 1px solid #d8e1ec; overflow-wrap: anywhere}
th {background: #e8eff7; white-space: nowrap}
td:first-child {white-space: nowrap}
.table:focus-visible {outline: 2px solid #176590}
summary {cursor: pointer; padding: .45rem; color: #044578}
details details {margin-left: .75rem}
meter {width: 7em; accent-color: #176590}
meter::-webkit-meter-optimum-value {background: #176590}
pre {background: #f1f5f9; padding: 1rem}
</style><body>
<header><h1>Harmonios Performance</h1>
<p>Render timings in milliseconds and CPU samples grouped by device monotonic time and thread ID.</p></header>
<section><h2>Capture comparison</h2>
<p>Timing columns are medians of attempts whose four measured phases overlap the capture window. The combined column sums those phases before taking the median. These timings exclude the gaps between phases and do not measure presentation success.
Matched samples have an explicit phase on the same PID and TID. Samples outside those windows include input, UIKit updates, other render stages and threads without markers.
Native-only rows show dashes for unmeasured render-phase metrics; their raw CPU samples cannot establish render timings or an FPS improvement.
Guest image shares use the innermost captured guest frame as the attribution point. Symbol lookup requires the corresponding Apple cache. The HTML lists up to 40 callchains per group. <a href="report.json">JSON data</a> contains all groups and complete callchains.</p>
''' + table(['Capture', 'Report mode', 'Measured attempts', 'Matched / total', *PHASES, 'Combined ms', 'Layout calls', 'Layout ms',
             'Display calls', 'Display ms'], overview) +
            '<details open><summary>Median phase durations</summary>' +
            table(['Capture', 'Phase', 'Milliseconds', 'Common time scale'], timing_chart) +
            '</details></section>' + ''.join(sections) + '</body></html>\n')


def report(args):
    if args.native_only and (args.cache_info or args.dyld_cache or args.symbol_index):
        raise ValueError('--native-only cannot be combined with guest cache symbolization options')
    info = json.loads(args.cache_info.read_text()) if args.cache_info else None
    if args.dyld_cache and info is None:
        raise ValueError('--dyld-cache requires --cache-info with the corresponding cache image table')
    runs = [analyze(folder, args, info) for folder in args.capture]
    args.output.mkdir(parents=True, exist_ok=True)
    (args.output / 'report.json').write_text(json.dumps(runs, indent=2) + '\n')
    (args.output / 'index.html').write_text(html_report(runs))
    print(args.output / 'index.html')


def main():
    parser = argparse.ArgumentParser(
        prog="harmonios performance" if sys.argv[0] == "-c" else None, description=__doc__)
    parser.add_argument('--hdc', help='HDC executable (default: DevEco SDK, PATH, legacy macOS path)')
    parser.add_argument('--device')
    commands = parser.add_subparsers(required=True)
    modes = commands.add_parser('configure', help='Verify the profiling mode for the next cold launch')
    modes.add_argument('mode', choices=MODES)
    modes.add_argument('--bundle', default=BUNDLE)
    modes.set_defaults(run=configure)
    capture = commands.add_parser('record', help='Collect a monotonic hiperf trace and render phase markers')
    target = capture.add_mutually_exclusive_group(required=True)
    target.add_argument('--tid', type=int, action='append', help='Use the guest rootTid from ManagedGuestState')
    target.add_argument('--pid', type=int)
    capture.add_argument('--seconds', type=float, default=15)
    capture.add_argument('--frequency', type=int, default=350)
    capture.add_argument('--tap', type=int, nargs=2, action='append', default=[], metavar=('X', 'Y'))
    capture.add_argument('--repeat', type=int, default=1)
    capture.add_argument('--interval', type=float, default=1.5)
    capture.add_argument('--output', type=Path, required=True)
    capture.set_defaults(run=record)
    summary = commands.add_parser('report', help='Create offline HTML and JSON reports from recorded captures')
    summary.add_argument('capture', type=Path, nargs='+')
    summary.add_argument('--native-only', action='store_true',
                         help='Report raw CPU callchains without render-phase or guest-address attribution')
    summary.add_argument('--cache-info', type=Path)
    summary.add_argument('--dyld-cache', type=Path)
    summary.add_argument('--symbol-index', type=Path)
    summary.add_argument('--output', type=Path, required=True)
    summary.set_defaults(run=report)
    args = parser.parse_args()
    try:
        if args.run in (configure, record):
            args.hdc = resolve_hdc(args.hdc)
        args.run(args)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
        parser.exit(1, f'{exc}\n')


if __name__ == '__main__':
    main()
