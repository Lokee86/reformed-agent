"""Contracts for the Reformed Agent Compose services."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
COMPOSE = REPO_ROOT / "docker-compose.yml"


def test_compose_uses_the_canonical_image_and_profile_volume() -> None:
    text = COMPOSE.read_text()

    assert "image: reformed-agent" in text
    assert "container_name: reformed-agent" in text
    assert 'source: "${HERMES_HOME:-${REFORMED_AGENT_HOME:-${HERMES_AGENT_ULTRA_HOME:-~/.reformed-agent}}}"' in text
    assert "target: /data" in text
    assert "HERMES_UID=${HERMES_UID:-10000}" in text
    assert "HERMES_GID=${HERMES_GID:-10000}" in text


def test_compose_mounts_the_selected_profile_once(tmp_path: Path) -> None:
    docker = shutil.which("docker")
    if docker is None or subprocess.run(
        [docker, "compose", "version"], capture_output=True, check=False, timeout=15
    ).returncode:
        pytest.skip("Docker Compose is unavailable")
    env = {**os.environ, "HOME": str(tmp_path), "USERPROFILE": str(tmp_path), "DOCKER_CONFIG": str(tmp_path)}
    env.pop("REFORMED_AGENT_HOME", None)
    env.pop("HERMES_HOME", None)
    env.pop("HERMES_AGENT_ULTRA_HOME", None)
    variables = tmp_path / "compose-vars"
    variables.touch()
    for key, path in [(None, tmp_path / ".reformed-agent"),
                      ("REFORMED_AGENT_HOME", tmp_path / "selected"),
                      ("HERMES_HOME", tmp_path / "existing profile")]:
        if key:
            env[key] = str(path)
        command = [docker, "compose", "--env-file", str(variables), "-f", str(COMPOSE), "config", "--format", "json"]
        result = subprocess.run(command, env=env, check=True, capture_output=True, text=True, timeout=30)
        services = json.loads(result.stdout)["services"]
        assert set(services) == {"gateway"}
        volume, = services["gateway"]["volumes"]
        assert Path(volume["source"]).resolve() == path.resolve()
        assert volume["target"] == "/data"
        assert not volume.get("bind", {}).get("create_host_path", False)


def test_compose_keeps_dashboard_localhost_by_default() -> None:
    text = COMPOSE.read_text()

    assert "  dashboard:" not in text
    assert text.count("    command:") == 1
    assert 'command: ["reformed", "dashboard", "--host", "127.0.0.1", "--no-open"]' in text
    assert "# - API_SERVER_HOST=0.0.0.0" in text
    assert "# - API_SERVER_KEY=${API_SERVER_KEY}" in text
