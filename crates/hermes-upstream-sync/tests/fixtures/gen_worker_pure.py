"""Rebuild worker-pure.json: each case's `expected` is what
scripts/upstream_webhook_sync.py returns for the case's `args` in
worker-pure.inputs.json (a call the script raises on gets none).

Run from anywhere: python -I gen_worker_pure.py
"""
import importlib.util
import json
import sys
import tempfile
from pathlib import Path

here = Path(__file__).resolve().parent
repo = here.parents[3]
inputs, output = here / "worker-pure.inputs.json", here / "worker-pure.json"
spec = importlib.util.spec_from_file_location("uws", repo / "scripts" / "upstream_webhook_sync.py")
module = importlib.util.module_from_spec(spec)
sys.path.insert(0, str(repo / "scripts"))
spec.loader.exec_module(module)


def report_path(directory, spec):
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


cases = json.loads(inputs.read_text(encoding="utf-8"))
out = []
for case in cases:
    with tempfile.TemporaryDirectory() as tmp:
        args = list(case["args"])
        if case["fn"] == "parse_report_status":
            args[0] = report_path(Path(tmp), args[0])
        row = {"fn": case["fn"], "args": case["args"]}
        try:
            row["expected"] = getattr(module, case["fn"])(*args)
        except (OSError, UnicodeDecodeError) as exc:
            print("raises:", case["fn"], case["args"], type(exc).__name__)
        out.append(row)
body = ",\n".join("    " + json.dumps(row) for row in out)
output.write_text('{\n  "cases": [\n' + body + "\n  ]\n}\n", encoding="utf-8", newline="\n")
print(len(out), "cases")
