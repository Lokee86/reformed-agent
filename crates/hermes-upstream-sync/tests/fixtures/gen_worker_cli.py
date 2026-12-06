"""Rebuild worker-cli.json: what scripts/upstream_webhook_sync.py's argument
parser makes of each `worker` command line in worker-cli.inputs.json.

Each case clears the environment variables the parser reads, sets the
case's `env`, builds the parser (its defaults read the environment then, as
the script's do) and parses `worker` followed by the case's `argv`. A case
records the parsed flags as argparse names them (the script's own checkout
as `<repo>`) and the assist hook the loop would run (`--assist-cmd`, else
UPSTREAM_SYNC_ASSIST_CMD), or the exit code argparse gave, or the
exception building the parser raised. A case where the port differs on
purpose gives what the port does under `port`.

Run from anywhere: python3 -I gen_worker_cli.py
"""
import contextlib
import importlib.util
import io
import json
import os
import sys
from pathlib import Path

here = Path(__file__).resolve().parent
INPUTS, OUTPUT = here / "worker-cli.inputs.json", here / "worker-cli.json"
ENV = [
    "UPSTREAM_SYNC_REDTEAM_CMD", "UPSTREAM_SYNC_ELITE_CMD", "UPSTREAM_SYNC_ELITE_ROLLBACK_CMD",
    "UPSTREAM_SYNC_PR_LABELS", "UPSTREAM_SYNC_SUMMARY_SINK_ORDER", "AUTOMATION_SUMMARY_SINK_ORDER",
    "CONTEXTLATTICE_ORCHESTRATOR_URL", "MEMMCP_ORCHESTRATOR_URL",
    "UPSTREAM_SYNC_SUMMARY_CONTEXT_PROJECT", "UPSTREAM_SYNC_SUMMARY_CONTEXT_TOPIC_PATH",
    "UPSTREAM_SYNC_SUMMARY_CONTEXT_FILE_NAME", "UPSTREAM_SYNC_SUMMARY_CONTEXT_TIMEOUT_SECS",
    "UPSTREAM_SYNC_SUMMARY_CONTEXT_API_KEY", "CONTEXTLATTICE_API_KEY",
    "UPSTREAM_SYNC_SUMMARY_GITHUB_ISSUE", "UPSTREAM_SYNC_SUMMARY_LOCAL_PATH",
    "UPSTREAM_SYNC_UPKEEP_COMMIT_STATE_PATH", "UPSTREAM_SYNC_ASSIST_CMD",
]


def load_script():
    spec = importlib.util.spec_from_file_location("uws_cli", here.parents[3] / "scripts" / "upstream_webhook_sync.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    sys.path.insert(0, str(here.parents[3] / "scripts"))
    spec.loader.exec_module(module)
    return module


def run_case(module, case):
    saved = {name: os.environ.pop(name, None) for name in ENV}
    os.environ.update(case.get("env", {}))
    try:
        parser = module.build_parser()
        with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
            args = vars(parser.parse_args(["worker", *case["argv"]]))
        assist = args["assist_cmd"] or os.environ.get("UPSTREAM_SYNC_ASSIST_CMD", "")
    except SystemExit as exc:
        return {"exit": exc.code}
    except ValueError as exc:
        return {"raises": type(exc).__name__}
    finally:
        for name in ENV:
            os.environ.pop(name, None)
            if saved[name] is not None:
                os.environ[name] = saved[name]
    del args["cmd"]
    if args["repo_root"] == str(here.parents[3]):
        args["repo_root"] = "<repo>"
    return {"args": args, "assist": assist}


def build(inputs):
    """The fixture for `inputs`: what the script's parser does in each case."""
    module = load_script()
    return {"cases": [{**case, "expected": run_case(module, case)} for case in inputs["cases"]]}


def render(fixture):
    body = ",\n".join("    " + json.dumps(row) for row in fixture["cases"])
    return '{\n  "cases": [\n' + body + "\n  ]\n}\n"


if __name__ == "__main__":
    fixture = build(json.loads(INPUTS.read_text(encoding="utf-8")))
    OUTPUT.write_text(render(fixture), encoding="utf-8", newline="\n")
    print(len(fixture["cases"]), "cases")
