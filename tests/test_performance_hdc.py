"""Host-only regression tests; no HDC device or HarmonyOS SDK required."""
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[1] / 'tools' / 'performance.py'
spec = importlib.util.spec_from_file_location('harmonios_performance', SCRIPT)
perf = importlib.util.module_from_spec(spec)
spec.loader.exec_module(perf)


@unittest.skipUnless(os.name == "posix", "Uses POSIX fake HDC executables")
class HdcDiscoveryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.path = self.root / 'bin'
        self.path.mkdir()
        self.sdk = self.root / 'sdk'
        self.legacy = self.root / 'legacy-hdc'
        self.addCleanup(patch.stopall)
        patch.dict(os.environ, {'PATH': str(self.path), 'DEVECO_SDK_HOME': str(self.sdk)}, clear=True).start()
        patch.object(perf, 'LEGACY_HDC', str(self.legacy)).start()

    def executable(self, path):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text('#!/bin/sh\nexit 0\n')
        path.chmod(0o755)
        return str(path)

    def test_explicit_precedes_sdk_and_path(self):
        explicit = self.executable(self.root / 'user-hdc')
        self.executable(self.sdk / 'default/openharmony/toolchains/hdc')
        self.executable(self.path / 'hdc')
        self.assertEqual(perf.resolve_hdc(explicit), explicit)

    def test_invalid_explicit_does_not_silently_choose_another_device_tool(self):
        self.executable(self.path / 'hdc')
        with self.assertRaisesRegex(ValueError, 'HDC executable not found'):
            perf.resolve_hdc(str(self.root / 'missing'))

    def test_sdk_is_discovered(self):
        expected = self.executable(self.sdk / 'default/openharmony/toolchains/hdc')
        self.executable(self.path / 'hdc')
        self.assertEqual(perf.resolve_hdc(), expected)

    def test_path_is_discovered(self):
        expected = self.executable(self.path / 'hdc')
        self.assertEqual(perf.resolve_hdc(), expected)

    def test_legacy_path_is_preserved(self):
        expected = self.executable(self.legacy)
        self.assertEqual(perf.resolve_hdc(), expected)

    def test_missing_hdc_has_an_actionable_error(self):
        with self.assertRaisesRegex(ValueError, 'DEVECO_SDK_HOME'):
            perf.resolve_hdc()

    def test_report_never_resolves_hdc(self):
        with patch.object(perf, 'report') as report, \
             patch.object(perf, 'resolve_hdc', side_effect=AssertionError('offline report must not need HDC')), \
             patch.object(sys, 'argv', [str(SCRIPT), 'report', 'capture', '--output', 'report']):
            perf.main()
            report.assert_called_once()

    def test_cli_configure_discovers_path_and_checks_readback(self):
        hdc = self.path / 'hdc'
        remote = self.root / 'fake-remote'
        hdc.write_text('#!/bin/sh\nset -eu\nif [ "$1:$2" = "file:send" ]; then\n'
                       f'  /bin/cp "$5" "{remote}"\nelse\n  /bin/cp "{remote}" "$6"\nfi\n')
        hdc.chmod(0o755)
        result = subprocess.run([sys.executable, str(SCRIPT), 'configure', 'baseline'],
                                capture_output=True, text=True, check=True)
        self.assertIn('baseline takes effect', result.stdout)
        self.assertEqual(remote.read_text(), 'baseline\n')


if __name__ == '__main__':
    unittest.main()
