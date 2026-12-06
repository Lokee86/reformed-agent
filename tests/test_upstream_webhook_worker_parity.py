"""The worker's golden fixtures still match the script.

worker-pure.json: each case's expected value is what
scripts/upstream_webhook_sync.py returns; a case without one is a call the
script raises on. worker-git.json: what the script returns, runs and writes
for each Git, `gh` and drift case, as its generator records it.
worker-state.json: the same for the upkeep issues and the global parity
check. worker-loop.json: the queue rows worker_loop leaves and the commands
it runs for each case. The Rust port in crates/hermes-upstream-sync checks
the same files.
"""

from __future__ import annotations

import importlib.util
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
FIXTURES = REPO_ROOT / "crates" / "hermes-upstream-sync" / "tests" / "fixtures"
FIXTURE = FIXTURES / "worker-pure.json"


def _load_module():
    script_path = REPO_ROOT / "scripts" / "upstream_webhook_sync.py"
    spec = importlib.util.spec_from_file_location("upstream_webhook_sync", script_path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)  # type: ignore[assignment]
    return module


def _generator(name: str):
    spec = importlib.util.spec_from_file_location(name, FIXTURES / f"{name}.py")
    assert spec and spec.loader
    generator = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(generator)  # type: ignore[assignment]
    return generator


def _report_path(directory: Path, spec: dict) -> str:
    """Writes the report a case describes; returns the path to pass."""
    path = directory / "report.txt"
    kind = spec["kind"]
    if kind == "text":
        path.write_bytes(spec["value"].encode("utf-8"))
    elif kind == "hex":
        path.write_bytes(bytes.fromhex(spec["value"]))
    elif kind == "directory":
        path.mkdir()
    elif kind == "empty_path":
        return ""
    return str(path)


class WorkerParityTests(unittest.TestCase):
    def test_the_script_returns_each_expected_value(self):
        module = _load_module()
        cases = json.loads(FIXTURE.read_text(encoding="utf-8"))["cases"]
        for case in cases:
            with self.subTest(fn=case["fn"], args=case["args"]), tempfile.TemporaryDirectory() as tmp:
                args = list(case["args"])
                if case["fn"] == "parse_report_status":
                    args[0] = _report_path(Path(tmp), args[0])
                call = getattr(module, case["fn"])
                if "expected" in case:
                    self.assertEqual(call(*args), case["expected"])
                else:
                    with self.assertRaises((OSError, UnicodeDecodeError)):
                        call(*args)

    @unittest.skipUnless(os.name == "posix", "the fake gh is a POSIX shell script")
    def test_the_script_still_runs_and_writes_what_the_git_fixture_records(self):
        generator = _generator("gen_worker_git")
        inputs = json.loads((FIXTURES / "worker-git.inputs.json").read_text(encoding="utf-8"))
        fixture = json.loads((FIXTURES / "worker-git.json").read_text(encoding="utf-8"))
        rebuilt = generator.build(inputs)
        for key in ("scripts", "setup", "stream"):
            self.assertEqual(rebuilt[key], fixture[key], key)
        self.assertEqual(len(rebuilt["cases"]), len(fixture["cases"]))
        for got, want in zip(rebuilt["cases"], fixture["cases"]):
            with self.subTest(fn=want["fn"], args=want["args"]):
                self.assertEqual(got, want)

    @unittest.skipUnless(os.name == "posix", "the fake gh and cargo are POSIX shell scripts")
    def test_the_script_still_does_what_the_state_fixture_records(self):
        generator = _generator("gen_worker_state")
        inputs = json.loads((FIXTURES / "worker-state.inputs.json").read_text(encoding="utf-8"))
        fixture = json.loads((FIXTURES / "worker-state.json").read_text(encoding="utf-8"))
        rebuilt = generator.build(inputs)
        self.assertEqual(len(rebuilt["cases"]), len(fixture["cases"]))
        for got, want in zip(rebuilt["cases"], fixture["cases"]):
            with self.subTest(fn=want["fn"], args=want["args"]):
                self.assertEqual(got, want)

    @unittest.skipUnless(os.name == "posix", "the fake bash, gh and cargo are POSIX shell scripts")
    def test_the_script_still_does_what_the_loop_fixture_records(self):
        generator = _generator("gen_worker_loop")
        inputs = json.loads((FIXTURES / "worker-loop.inputs.json").read_text(encoding="utf-8"))
        fixture = json.loads((FIXTURES / "worker-loop.json").read_text(encoding="utf-8"))
        rebuilt = generator.build(inputs)
        self.assertEqual(rebuilt["bash"], fixture["bash"])
        self.assertEqual(rebuilt["base"], fixture["base"])
        self.assertEqual(len(rebuilt["cases"]), len(fixture["cases"]))
        for got, want in zip(rebuilt["cases"], fixture["cases"]):
            with self.subTest(events=want["events"]):
                self.assertEqual(got, want)

    def test_the_script_still_parses_the_worker_flags_as_the_cli_fixture_records(self):
        generator = _generator("gen_worker_cli")
        inputs = json.loads((FIXTURES / "worker-cli.inputs.json").read_text(encoding="utf-8"))
        fixture = json.loads((FIXTURES / "worker-cli.json").read_text(encoding="utf-8"))
        rebuilt = generator.build(inputs)
        self.assertEqual(len(rebuilt["cases"]), len(fixture["cases"]))
        for got, want in zip(rebuilt["cases"], fixture["cases"]):
            with self.subTest(argv=want["argv"]):
                self.assertEqual(got, want)


if __name__ == "__main__":
    unittest.main()
