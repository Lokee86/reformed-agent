"""Contracts for the Rust Docker image packaging surface."""

from __future__ import annotations

import re
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parent.parent
DOCKERFILE = REPO_ROOT / "Dockerfile"
DOCKER_DOC = REPO_ROOT / "website" / "docs" / "user-guide" / "docker.md"


def test_docker_image_carries_license_metadata_and_files() -> None:
    text = DOCKERFILE.read_text()

    assert 'org.opencontainers.image.licenses="MIT"' in text
    assert "COPY --link LICENSE NOTICE /usr/share/doc/reformed-agent/" in text
    assert (
        "chmod 0644 /usr/share/doc/reformed-agent/LICENSE "
        "/usr/share/doc/reformed-agent/NOTICE"
    ) in text
    assert "chmod -R" not in text


def test_docker_context_does_not_exclude_license_file() -> None:
    dockerignore = REPO_ROOT / ".dockerignore"
    if not dockerignore.exists():
        return

    active_lines = [
        line.strip()
        for line in dockerignore.read_text().splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]

    assert "LICENSE" not in active_lines
    assert "NOTICE" not in active_lines


def test_docker_image_has_no_python_setup_install_surface() -> None:
    text = DOCKERFILE.read_text()

    assert not (REPO_ROOT / "setup.py").exists()
    assert "pip install" not in text
    assert "uv pip install" not in text
    assert "setup.py" not in text


def test_docker_image_keeps_code_immutable_and_state_on_data_volume() -> None:
    text = DOCKERFILE.read_text()

    assert (
        "COPY --link --from=builder --chmod=0755 "
        "/app/target/release/reformed /usr/local/bin/reformed"
    ) in text
    assert "ENV HERMES_HOME=/data" in text
    assert 'VOLUME ["/data"]' in text
    assert "install -d -o 10000 -g 10000 -m 0755 /data" in text
    assert "chown -R 10000:10000 /data" not in text
    assert "chown -R 10000:10000 /usr/local" not in text


def test_docker_image_ships_the_binary_the_launcher_runs() -> None:
    text = DOCKERFILE.read_text()

    assert "-p hermes-cli --bin reformed" in text
    assert 'CMD ["reformed"]' in text
    assert " /usr/local/bin/hermes " not in text
    assert (
        "COPY --link --from=builder --chmod=0755 "
        "/app/target/release/reformed /usr/local/bin/reformed"
    ) in text


def test_docker_image_builds_with_the_pinned_toolchain() -> None:
    channel = re.search(
        r'^channel = "([^"]+)"$',
        (REPO_ROOT / "rust-toolchain.toml").read_text(),
        re.MULTILINE,
    )
    assert channel is not None

    # One compiler for local builds, CI and the image.
    assert re.search(
        rf"^FROM rust:{re.escape(channel.group(1))}-bookworm@sha256:[0-9a-f]{{64}} AS builder$",
        DOCKERFILE.read_text(),
        re.MULTILINE,
    )


def test_docker_docs_match_image_and_data_volume() -> None:
    text = DOCKER_DOC.read_text()

    assert "reformed-agent" in text
    assert "nousresearch/hermes-agent" not in text
    assert "/opt/data" not in text
    assert "HERMES_DASHBOARD=1" not in text
