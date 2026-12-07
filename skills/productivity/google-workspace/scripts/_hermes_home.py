"""Resolve the Reformed Agent profile for standalone Google Workspace scripts."""

from __future__ import annotations

import os
from pathlib import Path

_DATA_MARKERS = ("config.yaml", "cli-config.yaml", "gateway.json", "state.db", "auth.json", ".env", "profiles")
"""What makes a home hold a user's data, as the agent decides it."""


def get_hermes_home() -> Path:
    for key in ("HERMES_HOME", "REFORMED_AGENT_HOME", "HERMES_AGENT_ULTRA_HOME"):
        val = os.environ.get(key, "").strip()
        if val:
            return Path(os.path.expandvars(val)).expanduser()
    # As the agent selects its home at start: an install from before the rename
    # keeps ~/.hermes-agent-ultra when it holds a profile and ~/.reformed-agent does not.
    root = Path.home()
    home = root / ".reformed-agent"
    earlier = root / ".hermes-agent-ultra"
    def holds_data(folder: Path) -> bool:
        return any((folder / marker).exists() for marker in _DATA_MARKERS)

    if holds_data(earlier) and not holds_data(home):
        home = earlier
    if home.resolve().is_relative_to((root / ".hermes").resolve()):
        raise RuntimeError(f"{home} points into the upstream Hermes profile. Select a profile with HERMES_HOME.")
    return home


def display_hermes_home() -> str:
    home = get_hermes_home()
    try:
        return "~/" + home.relative_to(Path.home()).as_posix()
    except ValueError:
        return str(home)
