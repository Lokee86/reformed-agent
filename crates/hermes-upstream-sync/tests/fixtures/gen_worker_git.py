"""Rebuild worker-git.json: what scripts/upstream_webhook_sync.py's Git
reads, `gh` calls and CLI drift check return, write and run for each case
in worker-git.inputs.json.

Each case runs against a repository built by `git fast-import` from the
inputs' commits (fixed committer and dates, so the hashes are stable),
with a logging `git` wrapper and a fake `gh` first on PATH. A case records
the value (or that the script raised), every command the script ran
(program, working directory, arguments) and every file the drift check
wrote. The Rust port replays the same stream, scripts and cases.

Needs a POSIX shell. Run from anywhere: python3 -I gen_worker_git.py
"""
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

here = Path(__file__).resolve().parent
INPUTS, OUTPUT = here / "worker-git.inputs.json", here / "worker-git.json"

# Each script appends its argument count, name, physical working directory
# and arguments to `log`, NUL-terminated.
_LOG = (
    '#!/bin/sh\nd=${0%/*}\n'
    'printf \'%s\\0\' "$#" "${0##*/}" "$(pwd -P)" "$@" >> "$d/log"\n'
)
SCRIPTS = {
    "git": _LOG + 'read -r git < "$d/real-git"\nexec "$git" "$@"\n',
    "gh": _LOG + 'cat "$d/gh-stdout"\nread -r code < "$d/gh-code"\nexit "$code"\n',
    # The nth run prints `cargo-<n>-out` and `cargo-<n>-err` and exits with
    # the code in `cargo-<n>-code` (0 when absent; `kill` kills itself).
    "cargo": _LOG + (
        'n=$(($(cat "$d/n" 2>/dev/null || echo 0) + 1))\necho $n > "$d/n"\n'
        'cat "$d/cargo-$n-out" 2>/dev/null\ncat "$d/cargo-$n-err" >&2 2>/dev/null\n'
        'code=0\n{ read -r code < "$d/cargo-$n-code"; } 2>/dev/null\n'
        '[ "$code" = kill ] && kill -KILL $$\nexit "$code"\n'
    ),
}
SETUP = [
    ["init", "-q", "--object-format=sha1"],
    ["config", "core.quotePath", "true"],
    ["config", "log.showSignature", "false"],
    ["config", "log.showRoot", "true"],
    ["config", "diff.renames", "true"],
    ["config", "color.ui", "false"],
]


def _quote(path):
    out = bytearray(b'"')
    for b in path.encode("utf-8"):
        if b in (0x22, 0x5C):
            out += b"\\" + bytes([b])
        elif b < 0x20 or b == 0x7F:
            out += b"\\%03o" % b
        else:
            out.append(b)
    return bytes(out + b'"')


def _blob(content):
    """A string as UTF-8, `{"hex": ...}` as bytes, `{"parts": [[text, times], ...]}` repeated."""
    if isinstance(content, str):
        return content.encode("utf-8")
    if "hex" in content:
        return bytes.fromhex(content["hex"])
    return "".join(text * times for text, times in content["parts"]).encode("utf-8")


def stream(commits):
    out = bytearray()
    for mark, commit in enumerate(commits, 1):
        message = commit["message"].encode("utf-8")
        out += b"commit %s\nmark :%d\n" % (commit["ref"].encode(), mark)
        out += b"committer Fixture <fixture@example.invalid> %d +0000\n" % (1700000000 + 60 * mark)
        out += b"data %d\n%s\n" % (len(message), message)
        for n, parent in enumerate(commit["parents"]):
            out += b"%s :%d\n" % (b"merge" if n else b"from", parent)
        for path in commit.get("delete", []):
            out += b"D %s\n" % _quote(path)
        for old, new in commit.get("rename", []):
            out += b"R %s %s\n" % (_quote(old), _quote(new))
        for path, content in commit.get("files", {}).items():
            data = _blob(content)
            out += b"M 100644 inline %s\ndata %d\n%s\n" % (_quote(path), len(data), data)
        out += b"\n"
    return bytes(out)


def build_repo(directory, data):
    for args in SETUP:
        subprocess.run(["git", *args], cwd=directory, check=True)
    subprocess.run(["git", "fast-import", "--quiet"], cwd=directory, input=data, check=True)


def read_log(path):
    fields = path.read_bytes().split(b"\0")[:-1] if path.exists() else []
    entries = []
    while fields:
        count = int(fields[0])
        entries.append([f.decode("utf-8") for f in fields[1 : 3 + count]])
        fields = fields[3 + count :]
    return entries


def load_script():
    repo = here.parents[3]
    spec = importlib.util.spec_from_file_location("uws_git", repo / "scripts" / "upstream_webhook_sync.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    sys.path.insert(0, str(repo / "scripts"))
    spec.loader.exec_module(module)
    return module


def event(module, spec):
    return module.SyncEvent(
        delivery_id=spec.get("delivery_id", "d-1"),
        event_name="push",
        repository=spec.get("repository", "NousResearch/hermes-agent"),
        ref="refs/heads/main",
        before_sha=spec.get("before", ""),
        after_sha=spec.get("after", ""),
        compare_url="",
        pushed_at="",
        payload={},
    )


def call(module, root, reports, case):
    a = case["args"]
    name = case["fn"]
    if name == "discover_event_commits":
        return module.discover_event_commits(root, event(module, a[0]), a[1])
    if name == "maybe_check_cli_surface_drift":
        return module.maybe_check_cli_surface_drift(
            repo_root=root,
            report_dir=str(reports),
            event=event(module, a),
            upstream_ref=a["upstream_ref"],
            parent_issue=a["parent_issue"],
            open_parity_issue=a["open_parity_issue"],
            parity_labels=a["parity_labels"],
            enabled=a["enabled"],
        )
    return getattr(module, name)(root, *a)


def run_case(module, root, work, case):
    bin_dir, reports = work / "bin", work / "reports"
    bin_dir.mkdir()
    (bin_dir / "real-git").write_text(shutil.which("git") + "\n")
    for name, text in SCRIPTS.items():
        (bin_dir / name).write_text(text)
        (bin_dir / name).chmod(0o700)
    gh = case.get("gh")
    if gh is not None:
        (bin_dir / "gh-stdout").write_bytes(_blob(gh["stdout"]))
        (bin_dir / "gh-code").write_text(f"{gh['code']}\n")
    if "seen" in case:
        reports.mkdir()
        (reports / "cli-surface-drift-seen.json").write_bytes(_blob(case["seen"]))
    subprocess.run(["git", "symbolic-ref", "HEAD", case.get("head", "refs/heads/local")], cwd=root, check=True)
    real_which = shutil.which
    shutil.which = lambda cmd, *rest: None if cmd == "gh" and gh is None else real_which(cmd, *rest)
    path = os.environ["PATH"]
    os.environ["PATH"] = f"{bin_dir}{os.pathsep}{path}"
    row = {}
    try:
        row["value"] = call(module, root, reports, case)
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        row["raises"] = type(exc).__name__
    finally:
        os.environ["PATH"] = path
        shutil.which = real_which
    row["log"] = read_log(bin_dir / "log")
    # A deliberate difference: the port never runs git for a ref that
    # begins with a dash, which git would read as an option.
    if case["fn"] == "git_ref_exists" and case["args"][0].startswith("-"):
        row["log"] = []
    if reports.exists():
        row["files"] = {p.name: p.read_bytes().decode("utf-8") for p in sorted(reports.iterdir())}
    # The temporary paths, wherever they appear, as fixed names.
    text = json.dumps(row)
    for real, alias in ((str(reports), "<reports>"), (os.path.realpath(root), "<repo>"), (root, "<repo>")):
        text = text.replace(json.dumps(real)[1:-1], alias)
    # A deliberate difference: the port names the artefact by file name in
    # the comment and the issue, where the script gave the whole path.
    text = text.replace("artifact: `<reports>/", "artifact: `")
    return json.loads(text)


def build(inputs):
    """The fixture for `inputs`: what the script does in each case."""
    module = load_script()
    module.utc_now_iso = lambda: "2026-12-04T00:00:00+00:00"
    data = stream(inputs["commits"])
    out = []
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "repo"
        root.mkdir()
        build_repo(root, data)
        for n, case in enumerate(inputs["cases"]):
            work = Path(tmp) / f"case-{n}"
            work.mkdir()
            row = {k: v for k, v in case.items()}
            row["expected"] = run_case(module, str(root), work, case)
            out.append(row)
    return {"scripts": SCRIPTS, "setup": SETUP, "stream": data.decode("latin-1"), "cases": out}


def render(fixture):
    head = {k: v for k, v in fixture.items() if k != "cases"}
    body = ",\n".join("    " + json.dumps(row) for row in fixture["cases"])
    text = json.dumps(head, indent=2)[:-2] + ',\n  "cases": [\n' + body + "\n  ]\n}\n"
    return text


if __name__ == "__main__":
    fixture = build(json.loads(INPUTS.read_text(encoding="utf-8")))
    OUTPUT.write_text(render(fixture), encoding="utf-8", newline="\n")
    print(len(fixture["cases"]), "cases")
