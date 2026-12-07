"""Both standalone home helpers select the home as the agent does, including an
install from before the rename whose data is still in ``~/.hermes-agent-ultra``."""

from __future__ import annotations

import importlib.util
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
HELPERS = [
    ROOT / "skills/productivity/google-workspace/scripts/_hermes_home.py",
    ROOT / "plugins/google_meet/_hermes_home.py",
]
EARLIER = ".hermes-agent-ultra"
NEW = ".reformed-agent"


def with_data(home: Path) -> None:
    home.mkdir(parents=True, exist_ok=True)
    (home / "config.yaml").write_text("kept")


def empty_new_home(user: Path) -> None:
    with_data(user / EARLIER)
    (user / NEW / "logs").mkdir(parents=True)
    (user / NEW / "desktop.lock").write_text("")


def both_with_data(user: Path) -> None:
    with_data(user / EARLIER)
    with_data(user / NEW)


STATES = [
    ("only the earlier home", lambda u: with_data(u / EARLIER), {}, EARLIER),
    ("earlier home and an empty new one", empty_new_home, {}, EARLIER),
    ("earlier home and a new one with data", both_with_data, {}, NEW),
    ("only the new home", lambda u: with_data(u / NEW), {}, NEW),
    ("neither", lambda u: None, {}, NEW),
    ("an empty earlier home", lambda u: (u / EARLIER).mkdir(), {}, NEW),
    ("the earlier variable set", lambda u: with_data(u / EARLIER), {"HERMES_AGENT_ULTRA_HOME": "chosen"}, "chosen"),
]


def load(helper: Path):
    spec = importlib.util.spec_from_file_location(f"helper_{helper.parent.name}", helper)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def tree(root: Path) -> list[Path]:
    return sorted(root.rglob("*"))


@pytest.mark.parametrize("helper", HELPERS, ids=lambda p: p.parent.name)
@pytest.mark.parametrize("state,setup,env,want", STATES, ids=[s[0] for s in STATES])
def test_each_state_selects_the_agents_home(helper, state, setup, env, want, tmp_path, monkeypatch):
    for key in ("HERMES_HOME", "REFORMED_AGENT_HOME", "HERMES_AGENT_ULTRA_HOME"):
        monkeypatch.delenv(key, raising=False)
    for key, value in env.items():
        monkeypatch.setenv(key, str(tmp_path / value))
    setup(tmp_path)
    module = load(helper)
    monkeypatch.setattr(module.Path, "home", lambda: tmp_path)
    before = tree(tmp_path)
    assert module.get_hermes_home() == tmp_path / want
    assert tree(tmp_path) == before


@pytest.mark.parametrize("helper", HELPERS, ids=lambda p: p.parent.name)
def test_an_earlier_home_linked_into_upstreams_is_refused(helper, tmp_path, monkeypatch):
    for key in ("HERMES_HOME", "REFORMED_AGENT_HOME", "HERMES_AGENT_ULTRA_HOME"):
        monkeypatch.delenv(key, raising=False)
    with_data(tmp_path / ".hermes")
    try:
        (tmp_path / EARLIER).symlink_to(tmp_path / ".hermes", target_is_directory=True)
    except OSError as error:
        pytest.skip(f"directory links unavailable: {error}")
    module = load(helper)
    monkeypatch.setattr(module.Path, "home", lambda: tmp_path)
    with pytest.raises(RuntimeError, match=EARLIER):
        module.get_hermes_home()
