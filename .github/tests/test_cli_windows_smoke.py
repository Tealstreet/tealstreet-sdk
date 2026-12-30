"""Exercise the actual workflow install step with native npm and clock stubs."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest


WORKFLOW = Path(__file__).resolve().parents[1] / "workflows/cli-windows-smoke.yml"
NPM_STUB = '''import json, os, sys
from pathlib import Path
log = Path(os.environ["REVIEW_LOG"])
clock = Path(os.environ["REVIEW_CLOCK"])
attempts = json.loads(log.read_text())
attempts.append({"args": sys.argv[1:], "started": int(clock.read_text())})
log.write_text(json.dumps(attempts))
case = os.environ["REVIEW_CASE"]
if case == "success" or (case == "recover" and len(attempts) > 1):
    sys.exit(0)
if case == "integrity":
    print("npm error code EINTEGRITY", file=sys.stderr)
    sys.exit(17)
if case == "late" and len(attempts) == 1:
    clock.write_text("350000")
print("npm error code ETARGET", file=sys.stderr)
sys.exit(42)
'''

PREFIX = '''$ErrorActionPreference = 'Stop'
function Get-Date {
    [datetime]::new(2026, 1, 1).AddMilliseconds([double](Get-Content $env:REVIEW_CLOCK -Raw))
}
function Start-Sleep {
    param([int]$Seconds = 0, [int]$Milliseconds = 0)
    $now = [double](Get-Content $env:REVIEW_CLOCK -Raw)
    Set-Content $env:REVIEW_CLOCK ($now + $Seconds * 1000 + $Milliseconds)
}
'''


class InstallRetryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.pwsh = os.environ.get("PWSH") or shutil.which("pwsh")
        if not cls.pwsh:
            raise RuntimeError("PowerShell 7 is required; install pwsh or set PWSH to its executable")
        source = WORKFLOW.read_text()
        match = re.search(
            r"(?m)^      - name: Install from npm \(wait for release propagation\)\n"
            r"        shell: pwsh\n        run: \|\n((?:          .*\n|\n)+)",
            source,
        )
        if not match:
            raise AssertionError("Cannot locate the workflow's exact install step")
        cls.script = textwrap.dedent(match[1]).replace("${{ needs.version.outputs.version }}", "0.10.22")
        if "${{" in cls.script:
            raise AssertionError("Unexpected workflow expression in install step")

    def run_case(self, case):
        with tempfile.TemporaryDirectory(prefix="cli-smoke-retry-") as directory:
            root = Path(directory)
            log, clock = root / "calls.json", root / "clock"
            log.write_text("[]")
            clock.write_text("0")
            stub = root / "npm_stub.py"
            stub.write_text(NPM_STUB)
            if os.name == "nt":
                (root / "npm.cmd").write_text(
                    f'@echo off\n"{sys.executable}" "%~dp0npm_stub.py" %*\nexit /b %errorlevel%\n'
                )
            else:
                npm = root / "npm"
                npm.write_text(f"#!{sys.executable}\n" + NPM_STUB)
                npm.chmod(0o755)
            wrapper = root / "run.ps1"
            wrapper.write_text(PREFIX + self.script)
            env = os.environ.copy()
            env.update(PATH=str(root) + os.pathsep + env["PATH"], REVIEW_CASE=case,
                       REVIEW_LOG=str(log), REVIEW_CLOCK=str(clock))
            result = subprocess.run(
                [self.pwsh, "-NoProfile", "-NonInteractive", "-File", str(wrapper)],
                env=env, capture_output=True, text=True, timeout=30,
            )
            calls = json.loads(log.read_text())
            for call in calls:
                self.assertEqual(call["args"], ["install", "-g", "--prefer-online", "@tealstreet/cli@0.10.22"])
            return result.returncode, calls, int(clock.read_text())

    def test_success(self):
        code, calls, elapsed = self.run_case("success")
        self.assertEqual((code, len(calls), elapsed), (0, 1, 0))

    def test_etarget_recovers(self):
        code, calls, elapsed = self.run_case("recover")
        self.assertEqual((code, len(calls), elapsed), (0, 2, 20000))

    def test_other_install_errors_fail_immediately(self):
        code, calls, elapsed = self.run_case("integrity")
        self.assertEqual((code, len(calls), elapsed), (17, 1, 0))

    def test_persistent_etarget_never_starts_at_the_deadline(self):
        code, calls, elapsed = self.run_case("persistent")
        self.assertEqual((code, len(calls), elapsed), (42, 18, 360000))
        self.assertTrue(all(call["started"] < 360000 for call in calls))

    def test_late_failure_clips_sleep_and_stops_before_another_attempt(self):
        code, calls, elapsed = self.run_case("late")
        self.assertEqual((code, len(calls), elapsed), (42, 1, 360000))


if __name__ == "__main__":
    unittest.main()
