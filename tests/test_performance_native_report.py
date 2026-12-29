"""Exercise offline reports with and without instrumented render phases."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / 'tools' / 'performance.py'
HEADER = '    use_clockid 1\n    clockid 1\n'
SAMPLES = '''record sample:
  pid 10, tid 11
  time 105
  ip 1000
  0:0x1000: draw@/system/lib/libnative.so:0
record sample:
  pid 10, tid 11
  time 110
  ip 1000
  0:0x1000: draw@/system/lib/libnative.so:0
record sample:
  pid 10, tid 11
  time 140
  ip 1000
  0:0x1000: draw@/system/lib/libnative.so:0
record sample:
  pid 10, tid 12
  time 115
  ip 2000
  0:0x2000: other@/system/lib/libnative.so:0
'''
MARKERS = '''frame_id=1 pid=10 tid=11 guest=1 cache_base=1000 mode=1 layoutIfNeeded_count=1 layoutIfNeeded_total_ns=4 displayIfNeeded_count=1 displayIfNeeded_total_ns=5
frame_id=1 pid=10 tid=11 guest=1 phase=prepare start_ns=100 end_ns=110
frame_id=1 pid=10 tid=11 guest=1 phase=walk start_ns=110 end_ns=120
frame_id=1 pid=10 tid=11 guest=1 phase=flush start_ns=120 end_ns=130
frame_id=1 pid=10 tid=11 guest=1 phase=carender start_ns=130 end_ns=140
'''


class NativePerformanceReportTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.capture = self.root / 'capture'
        self.capture.mkdir()
        self.output = self.root / 'output'
        (self.capture / 'dump.txt').write_text(HEADER + SAMPLES)

    def report(self, *options):
        return subprocess.run([sys.executable, str(SCRIPT), 'report', str(self.capture),
                               '--output', str(self.output), *options],
                              text=True, capture_output=True)

    def data(self, *options):
        result = self.report(*options)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads((self.output / 'report.json').read_text())[0]

    def test_default_report_requires_render_markers_with_actionable_error(self):
        (self.capture / 'hilog.txt').touch()
        result = self.report()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('no HarmoniosPerf phase markers', result.stderr)
        self.assertIn('--native-only', result.stderr)
        self.assertFalse(self.output.exists())

    def test_native_only_report_accepts_missing_marker_file_and_keeps_all_samples(self):
        run = self.data('--native-only')
        self.assertEqual(run['mode'], 'native-only')
        self.assertEqual(run['all_samples'], 4)
        self.assertEqual(run['matched_samples'], 0)
        self.assertEqual(run['frames'], [])
        self.assertEqual(run['guest_addresses'], 0)
        self.assertEqual(sum(group['counts']['samples'] for group in run['groups']), 4)
        self.assertEqual({group['phase'] for group in run['groups']}, {'native-only'})
        html = (self.output / 'index.html').read_text()
        self.assertIn('Native-only capture', html)
        self.assertNotIn('Frame measurements', html)
        self.assertEqual(sum(count for g in run['groups'] for _, count in g['stacks']), 4)

    def test_native_only_ignores_render_markers_even_if_present(self):
        (self.capture / 'hilog.txt').write_text(MARKERS)
        run = self.data('--native-only')
        self.assertEqual(run['matched_samples'], 0)
        self.assertEqual(run['frames'], [])

    def test_default_report_retains_pid_tid_phase_and_boundary_attribution(self):
        (self.capture / 'hilog.txt').write_text(MARKERS)
        run = self.data()
        self.assertEqual(run['mode'], 'phase-correlated')
        self.assertEqual(run['all_samples'], 4)
        self.assertEqual(run['matched_samples'], 2)
        self.assertEqual(len(run['frames']), 1)
        self.assertEqual({(g['tid'], g['phase']) for g in run['groups']},
                         {(11, 'prepare'), (11, 'walk'), (11, 'outside phases'), (12, 'outside phases')})

    def test_default_report_rejects_overlapping_markers(self):
        (self.capture / 'hilog.txt').write_text(MARKERS.replace('start_ns=110', 'start_ns=109'))
        result = self.report()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Overlapping render markers', result.stderr)

    def test_native_only_rejects_symbolization_options(self):
        result = self.report('--native-only', '--cache-info', str(self.root / 'cache.json'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('cannot be combined', result.stderr)
        self.assertFalse(self.output.exists())

    def test_native_only_still_rejects_wrong_clock(self):
        (self.capture / 'dump.txt').write_text('clockid 0\n' + SAMPLES)
        result = self.report('--native-only')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('monotonic', result.stderr)

    def test_native_only_still_rejects_empty_samples(self):
        (self.capture / 'dump.txt').write_text(HEADER)
        result = self.report('--native-only')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('no CPU samples', result.stderr)


if __name__ == '__main__':
    unittest.main()
