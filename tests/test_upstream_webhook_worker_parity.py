"""The worker's golden fixture still matches the script.

Each case's expected value is what scripts/upstream_webhook_sync.py returns;
a case without one is a call the script raises on. The Rust port in
crates/hermes-upstream-sync checks the same file.
"""

from __future__ import annotations

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
FIXTURE = REPO_ROOT / "crates" / "hermes-upstream-sync" / "tests" / "fixtures" / "worker-pure.json"


def _load_module():
    script_path = REPO_ROOT / "scripts" / "upstream_webhook_sync.py"
    spec = importlib.util.spec_from_file_location("upstream_webhook_sync", script_path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)  # type: ignore[assignment]
    return module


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


if __name__ == "__main__":
    unittest.main()
