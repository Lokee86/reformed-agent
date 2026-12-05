"""Rebuild worker-state.json: what scripts/upstream_webhook_sync.py's upkeep
issues and global parity check return, write and run for each case in
worker-state.inputs.json.

The upkeep cases run against the repository gen_worker_git.py builds (the
`upkeep` branch holds their commits); the global cases run in an empty folder
that holds the case's `docs/parity/global-parity-proof.json`. A fake `gh` and
a fake `cargo` come first on PATH: the nth `cargo` run prints and exits as the
case's `cargo` entry for n says. A case records the value (or that the script
raised), every command run (program, working directory, arguments) and every
file written under the report folder. `seed` puts files there before the run;
`seed_from` takes a file an earlier case wrote, as the script wrote it.

Needs a POSIX shell. Run from anywhere: python3 -I gen_worker_state.py
"""
import importlib.util
import json
import os
import shutil
import tempfile
from pathlib import Path

here = Path(__file__).resolve().parent
INPUTS, OUTPUT = here / "worker-state.inputs.json", here / "worker-state.json"
NOW = "2026-12-04T00:00:00+00:00"


def _load(name):
    spec = importlib.util.spec_from_file_location(name, here / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


base = _load("gen_worker_git")


def event(module, spec):
    return module.SyncEvent(
        delivery_id=spec.get("delivery_id", "d-1"),
        event_name="push",
        repository=spec.get("repository", "NousResearch/hermes-agent"),
        ref=spec.get("ref", "refs/heads/main"),
        before_sha=spec.get("before", ""),
        after_sha=spec.get("after", ""),
        compare_url=spec.get("compare_url", ""),
        pushed_at="",
        payload={},
    )


def call(module, root, reports, case):
    a = case["args"]
    if case["fn"] == "maybe_create_upkeep_commit_issues":
        return module.maybe_create_upkeep_commit_issues(
            repo_root=root,
            report_dir=str(reports),
            event=event(module, a),
            enabled=a["enabled"],
            labels=a["labels"],
            parent_issue=a["parent_issue"],
            state_path=str(reports / a.get("state_rel", "state.json")),
            max_commits_per_event=a["max_commits"],
            allow_python_test_surfaces=a["allow"],
        )
    return module.maybe_check_global_parity_drift(
        repo_root=root,
        report_dir=str(reports),
        event=event(module, a),
        parent_issue=a["parent_issue"],
        open_parity_issue=a["open_parity_issue"],
        parity_labels=a["parity_labels"],
        enabled=a["enabled"],
        max_queue_commits=a["max_queue_commits"],
    )


def run_case(module, shared_root, work, case):
    bin_dir, reports = work / "bin", work / "reports"
    bin_dir.mkdir()
    (bin_dir / "real-git").write_text(shutil.which("git") + "\n")
    for name, text in base.SCRIPTS.items():
        (bin_dir / name).write_text(text)
        (bin_dir / name).chmod(0o700)
    gh = case.get("gh")
    if gh is not None:
        (bin_dir / "gh-stdout").write_bytes(base._blob(gh["stdout"]))
        (bin_dir / "gh-code").write_text(f"{gh['code']}\n")
    for n, plan in case.get("cargo", {}).items():
        (bin_dir / f"cargo-{n}-out").write_bytes(base._blob(plan.get("stdout", "")))
        (bin_dir / f"cargo-{n}-err").write_bytes(base._blob(plan.get("stderr", "")))
        (bin_dir / f"cargo-{n}-code").write_text(f"{plan.get('code', 0)}\n")
    root = shared_root
    if case["fn"] == "maybe_check_global_parity_drift":
        root = str(work / "root")
        (work / "root").mkdir()
        if "proof" in case:
            proof = work / "root" / "docs" / "parity" / "global-parity-proof.json"
            proof.parent.mkdir(parents=True)
            proof.write_bytes(base._blob(case["proof"]))
    for name, content in case.get("seed", {}).items():
        (reports / name).parent.mkdir(parents=True, exist_ok=True)
        (reports / name).write_bytes(base._blob(content))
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
    row["log"] = base.read_log(bin_dir / "log")
    if reports.exists():
        row["files"] = {
            p.relative_to(reports).as_posix(): p.read_bytes().decode("utf-8")
            for p in sorted(reports.rglob("*"))
            if p.is_file()
        }
    # The temporary paths, wherever they appear, as fixed names.
    text = json.dumps(row)
    for real, alias in ((str(reports), "<reports>"), (os.path.realpath(root), "<repo>"), (root, "<repo>")):
        text = text.replace(json.dumps(real)[1:-1], alias)
    # Deliberate differences: the port names the report by file name, and the
    # proof by its place in the repository, in the comment and the issue,
    # where the script gave whole paths.
    text = text.replace("artifact: `<reports>/", "artifact: `")
    text = text.replace("proof_path: `<repo>/docs", "proof_path: `docs")
    return json.loads(text)


def build(inputs):
    """The fixture for `inputs`: what the script does in each case."""
    module = base.load_script()
    module.utc_now_iso = lambda: NOW
    data = base.stream(json.loads((here / "worker-git.inputs.json").read_text(encoding="utf-8"))["commits"])
    out = []
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "repo"
        root.mkdir()
        base.build_repo(root, data)
        for n, case in enumerate(inputs["cases"]):
            work = Path(tmp) / f"case-{n}"
            work.mkdir()
            row = {k: v for k, v in case.items() if k != "seed_from"}
            if "seed_from" in case:
                earlier, name = case["seed_from"]
                row["seed"] = {name: out[earlier]["expected"]["files"][name]}
            row["expected"] = run_case(module, str(root), work, row)
            out.append(row)
    return {"cases": out}


def render(fixture):
    body = ",\n".join("    " + json.dumps(row) for row in fixture["cases"])
    return '{\n  "cases": [\n' + body + "\n  ]\n}\n"


if __name__ == "__main__":
    fixture = build(json.loads(INPUTS.read_text(encoding="utf-8")))
    OUTPUT.write_text(render(fixture), encoding="utf-8", newline="\n")
    print(len(fixture["cases"]), "cases")
