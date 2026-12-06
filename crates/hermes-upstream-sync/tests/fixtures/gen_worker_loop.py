"""Rebuild worker-loop.json: what scripts/upstream_webhook_sync.py's
worker_loop does with the queue rows of each case in worker-loop.inputs.json.

Each case queues its events in a new SQLite file and runs worker_loop until
the queue is empty (the script's time.sleep is replaced to stop it), in a repository built
as gen_worker_git.py builds it. The settings are the `worker` flags as
argparse names them: the inputs' `base`, then the case's `settings`; summary
publishing is off, as the port has none yet. A fake `bash` comes first on
PATH with the logging `git`, the fake `gh` and the fake `cargo`: its nth sync
run dates the reports already there to 2000, writes `bash-<n>-report` into
the report folder (and names it when `named`), prints `stdout` and `stderr`
and exits with `code` (the Rust tests also use `hang`, `hold`, which exits 0
with its output still held open, and `signal`); an assist hook run logs the
6 variables the hook is given (and for the Rust tests hangs or fails when
the hook is `hang` or `bad`). A case records the rows after
the run (or that the script raised, leaving them as they were), and every
command run. A case where the script raised gives, under `port`, the rows
the port must leave instead: each such row is a deliberate difference.

Needs a POSIX shell. Run from anywhere: python3 -I gen_worker_loop.py
"""
import importlib.util
import json
import os
import shutil
import sqlite3
import subprocess
import tempfile
import types
from pathlib import Path

here = Path(__file__).resolve().parent
INPUTS, OUTPUT = here / "worker-loop.inputs.json", here / "worker-loop.json"
NOW = "2026-12-06T00:00:00+00:00"


def _load(name):
    spec = importlib.util.spec_from_file_location(name, here / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


base = _load("gen_worker_git")

BASH = base._LOG + (
    'if [ "$1" = -lc ]; then\n'
    '  printf \'%s\\0\' 6 hook "$(pwd -P)" "$UPSTREAM_SYNC_DELIVERY_ID" "$UPSTREAM_SYNC_REPOSITORY" '
    '"$UPSTREAM_SYNC_REF" "$UPSTREAM_SYNC_AFTER_SHA" "$UPSTREAM_SYNC_OUTCOME" '
    '"$UPSTREAM_SYNC_REPORT_PATH" >> "$d/log"\n'
    '  case "$2" in hang) exec sleep 30;; bad) printf \'\\377\\n\'; exit 1;; esac\n'
    '  exit 0\nfi\n'
    'n=$(($(cat "$d/b" 2>/dev/null || echo 0) + 1))\necho $n > "$d/b"\n'
    'r=; p=; for a; do [ "$p" = --report-dir ] && r=$a; p=$a; done\n'
    'if [ -f "$d/bash-$n-report" ]; then\n'
    '  mkdir -p "$r"; touch -c -t 200001010000 "$r"/upstream-sync-*.txt\n'
    '  cp "$d/bash-$n-report" "$r/upstream-sync-$n.txt"\n'
    '  if [ -f "$d/bash-$n-named" ]; then echo "[sync-upstream] Report: $r/upstream-sync-$n.txt"; fi\n'
    'fi\n'
    'cat "$d/bash-$n-out" 2>/dev/null\ncat "$d/bash-$n-err" >&2 2>/dev/null\n'
    'code=0\n{ read -r code < "$d/bash-$n-code"; } 2>/dev/null\n'
    '[ "$code" = hang ] && exec sleep 30\n'
    '[ "$code" = hold ] && { sleep 30 & exit 0; }\n'
    '[ "$code" = signal ] && kill -KILL $$\n'
    'exit "$code"\n'
)


class Stop(Exception):
    """Raised by the patched time.sleep: the queue is empty."""


def rows(db):
    with sqlite3.connect(db) as conn:
        found = conn.execute(
            "SELECT id, delivery_id, status, attempts, last_error FROM queue_events ORDER BY id"
        ).fetchall()
    conn.close()
    return [list(row) for row in found]


def run_case(module, data, work, inputs, case):
    bin_dir, root, db = work / "bin", work / "repo", str(work / "queue.db")
    bin_dir.mkdir()
    root.mkdir()
    base.build_repo(root, data)
    subprocess.run(["git", "symbolic-ref", "HEAD", "refs/heads/local"], cwd=root, check=True)
    (bin_dir / "real-git").write_text(shutil.which("git") + "\n")
    for name, text in {**base.SCRIPTS, "bash": BASH}.items():
        (bin_dir / name).write_text(text)
        (bin_dir / name).chmod(0o700)
    gh = case.get("gh")
    if gh is not None:
        (bin_dir / "gh-stdout").write_bytes(base._blob(gh["stdout"]))
        (bin_dir / "gh-code").write_text(f"{gh['code']}\n")
    for n, plan in case.get("bash", {}).items():
        for key in ("stdout", "stderr", "report"):
            if key in plan:
                name = {"stdout": "out", "stderr": "err", "report": "report"}[key]
                (bin_dir / f"bash-{n}-{name}").write_bytes(base._blob(plan[key]))
        if plan.get("named"):
            (bin_dir / f"bash-{n}-named").write_text("")
        (bin_dir / f"bash-{n}-code").write_text(f"{plan.get('code', 0)}\n")
    queue = module.SqliteQueue(db)
    for spec in case["events"]:
        queue.enqueue(
            module.SyncEvent(
                delivery_id=spec["delivery_id"],
                event_name="push",
                repository="NousResearch/hermes-agent",
                ref="refs/heads/main",
                before_sha=spec.get("before", ""),
                after_sha=spec.get("after", ""),
                compare_url="",
                pushed_at="",
                payload={},
            )
        )
    args = module.build_parser().parse_args(
        ["worker", "--repo-root", str(root), "--sqlite-path", db, "--disable-summary-publish"]
    )
    for key, value in {**inputs["base"], **case.get("settings", {})}.items():
        setattr(args, key, value)

    def stop(_seconds):
        raise Stop

    # The script's own `time` only: subprocess sleeps through the real one.
    real_time, real_which = module.time, shutil.which
    module.time = types.SimpleNamespace(sleep=stop)
    shutil.which = lambda cmd, *rest: None if cmd == "gh" and gh is None else real_which(cmd, *rest)
    path = os.environ["PATH"]
    os.environ["PATH"] = f"{bin_dir}{os.pathsep}{path}"
    row = {}
    try:
        module.worker_loop(args)
    except Stop:
        pass
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        row["raises"] = type(exc).__name__
    finally:
        os.environ["PATH"] = path
        shutil.which, module.time = real_which, real_time
    row["rows"] = rows(db)
    row["log"] = base.read_log(bin_dir / "log")
    text = json.dumps(row)
    for real, alias in ((os.path.realpath(root), "<repo>"), (str(root), "<repo>")):
        text = text.replace(json.dumps(real)[1:-1], alias)
    # Deliberate differences, as in gen_worker_state.py: the port names each
    # report by file name, and the proof by its place in the repository, in
    # comments and issues, where the script gave whole paths.
    text = text.replace("artifact: `<repo>/.sync-reports/", "artifact: `")
    text = text.replace("proof_path: `<repo>/docs", "proof_path: `docs")
    return json.loads(text)


def build(inputs):
    """The fixture for `inputs`: what the script does in each case."""
    module = base.load_script()
    module.utc_now_iso = lambda: NOW
    data = base.stream(json.loads((here / "worker-git.inputs.json").read_text(encoding="utf-8"))["commits"])
    out = []
    with tempfile.TemporaryDirectory() as tmp:
        for n, case in enumerate(inputs["cases"]):
            work = Path(tmp) / f"case-{n}"
            work.mkdir()
            out.append({**case, "expected": run_case(module, data, work, inputs, case)})
    return {"bash": BASH, "base": inputs["base"], "cases": out}


def render(fixture):
    body = ",\n".join("    " + json.dumps(row) for row in fixture["cases"])
    head = f'{{\n  "bash": {json.dumps(fixture["bash"])},\n  "base": {json.dumps(fixture["base"])},\n'
    return head + '  "cases": [\n' + body + "\n  ]\n}\n"


if __name__ == "__main__":
    fixture = build(json.loads(INPUTS.read_text(encoding="utf-8")))
    OUTPUT.write_text(render(fixture), encoding="utf-8", newline="\n")
    print(len(fixture["cases"]), "cases")
