import hmac
import http.client
import json
import os
import plistlib
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import uuid
from pathlib import Path


SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"


@unittest.skipUnless(os.name == "posix", "launchd wrappers require Bash")
class WebhookLaunchdTests(unittest.TestCase):
    def test_wrappers_refuse_retired_backends_before_starting_a_runtime(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            for name in ("python3", "cargo"):
                executable = root / name
                executable.write_text('#!/bin/sh\n: > "${0%/*}/${0##*/}.called"\n')
                executable.chmod(0o700)
            env = {
                "PATH": f"{root}{os.pathsep}{os.defpath}",
                "REPO_ROOT": str(root),
                "UPSTREAM_SYNC_ENV_FILE": str(root / "unused"),
                "UPSTREAM_SYNC_DISABLE_DEV_GUARD": "1",
            }
            for role in ("listener", "worker"):
                wrapper = SCRIPTS / f"run-upstream-webhook-{role}.sh"
                for backend in ("sqs", "kafka"):
                    with self.subTest(role=role, backend=backend):
                        result = subprocess.run(
                            ["bash", str(wrapper)], env={**env, "UPSTREAM_SYNC_BACKEND": backend},
                            capture_output=True, text=True, timeout=15, check=False,
                        )
                        self.assertEqual(result.returncode, 2, result.stderr)
                        self.assertIn("expected sqlite", result.stderr)
                        self.assertFalse((root / "python3.called").exists())
                        self.assertFalse((root / "cargo.called").exists())

    def test_listener_runs_rust_from_the_repository(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            cargo_home = root / "fixture cargo home"
            cargo = cargo_home / "bin" / "cargo"
            cargo.parent.mkdir(parents=True)
            cargo.write_text('#!/bin/sh\nrustc -vV || exit "$?"\nprintf "%s\\n" "$PWD" "$@"\nexit 37\n')
            cargo.chmod(0o700)
            rustc = cargo.with_name("rustc")
            rustc.write_text('#!/bin/sh\n[ "$#" = 1 ] && [ "$1" = "-vV" ]\n')
            rustc.chmod(0o700)
            earlier_rustc = root / "rustc"
            earlier_rustc.write_text("#!/bin/sh\nexit 19\n")
            earlier_rustc.chmod(0o700)
            for name in ("dirname", "hostname"):
                (root / name).symlink_to(shutil.which(name))
            env = {
                "CARGO_HOME": str(cargo_home),
                "UPSTREAM_SYNC_CARGO": str(root / "superseded cargo"),
                "REPO_ROOT": str(root),
                "UPSTREAM_SYNC_ENV_FILE": str(root / "unused"),
                "UPSTREAM_SYNC_SQLITE_PATH": str(root / "queue with spaces.sqlite"),
            }
            wrapper = SCRIPTS / "run-upstream-webhook-listener.sh"
            shared_path = os.pathsep.join((str(root), str(cargo.parent)))
            for secret, path in (("", str(root)), ("fixture-secret", str(root)), ("fixture-secret", shared_path)):
                with self.subTest(signed=bool(secret), cargo_on_path=path == shared_path):
                    result = subprocess.run(
                        [shutil.which("bash"), str(wrapper)], env={**env, "PATH": path, "GITHUB_WEBHOOK_SECRET": secret},
                        capture_output=True, text=True, timeout=15, check=False,
                    )
                    self.assertEqual(result.returncode, 37, result.stderr)
                    command = result.stdout.splitlines()
                    self.assertEqual(command[:8], [
                        str(root), "run", "--locked", "-q", "-p", "hermes-upstream-sync", "--", "listen",
                    ])
                    self.assertEqual(command[command.index("--sqlite-path") + 1], env["UPSTREAM_SYNC_SQLITE_PATH"])
                    self.assertEqual("--allow-unsigned" in command, not secret)
                    self.assertNotIn("fixture-secret", result.stdout)

    def test_guided_setup_preserves_literal_overrides(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            wrappers = root / "scripts"
            wrappers.mkdir()
            for name in (
                "run-upstream-webhook-listener.sh",
                "run-upstream-webhook-worker.sh",
                "upstream_webhook_sync.py",
            ):
                (wrappers / name).touch()
            installer = wrappers / "install-upstream-webhook-launchd.sh"
            shutil.copyfile(SCRIPTS / installer.name, installer)
            installer.chmod(0o700)
            status = wrappers / "status-upstream-webhook-launchd.sh"
            status.write_text("#!/bin/sh\nexit 97\n")
            status.chmod(0o700)
            config = root / "generated-settings"
            key = "UPSTREAM_SYNC_SUMMARY_LOCAL_PATH"
            value = str(root / "Team's reports & notes")
            setup = [
                "env", f"PATH={os.defpath}", "UPSTREAM_SYNC_AUTO_GENERATE_SECRET=0",
                "bash", str(SCRIPTS / "setup-upstream-webhook-launchd.sh"),
                "--repo-root", str(root), "--agents-dir", str(root / "agents"),
                "--env-file", str(config), "--log-dir", str(root / "logs"),
                "--show-only", "--no-auto-secret",
            ]

            result = subprocess.run(
                [*setup, "--set", f"{key}={value}"], capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Show-only mode complete.", result.stdout)
            roundtrip = subprocess.run(
                [
                    "bash", "-c", 'set -eu; source "$1"; printf "%s" "$UPSTREAM_SYNC_SUMMARY_LOCAL_PATH"',
                    "settings", str(config),
                ],
                text=True,
                capture_output=True,
                check=True,
                timeout=15,
            )
            self.assertEqual(roundtrip.stdout, value)

            before = config.read_bytes()
            bad_key = subprocess.run(
                [*setup, "--set", f"{key}=unused", "--set", "invalid-key=value"],
                capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(bad_key.returncode, 2)
            self.assertIn("Invalid --set key", bad_key.stderr)
            self.assertEqual(config.read_bytes(), before)

    def test_generated_settings_are_valid_shell_assignments(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            repo = root / "repo with 'quotes' & spaces"
            wrappers = repo / "scripts"
            wrappers.mkdir(parents=True)
            for name in (
                "run-upstream-webhook-listener.sh",
                "run-upstream-webhook-worker.sh",
                "upstream_webhook_sync.py",
            ):
                (wrappers / name).touch()
            config = root / "generated-settings"
            install = [
                "env", f"PATH={os.defpath}", "UPSTREAM_SYNC_AUTO_GENERATE_SECRET=0",
                "bash", str(SCRIPTS / "install-upstream-webhook-launchd.sh"),
                "--repo-root", str(repo), "--agents-dir", str(root / "agents"),
                "--env-file", str(config), "--log-dir", str(root / "logs"), "--no-load",
            ]
            read_settings = [
                "bash", "-c",
                'set -eu; source "$1"; printf "%s\\0" '
                '"${UPSTREAM_SYNC_SQLITE_PATH:-}" "$UPSTREAM_SYNC_SUMMARY_CONTEXT_PROJECT" '
                '"$UPSTREAM_SYNC_SUMMARY_LOCAL_PATH" "$UPSTREAM_SYNC_ELITE_CMD"',
                "settings", str(config),
            ]
            default_elite_cmd = (
                "cargo run --locked -q -p hermes-parity-tools -- run-elite-sync-gate"
            )
            expected = [
                str(repo / ".sync-queue" / "upstream-events.db"),
                repo.name,
                str(repo / ".sync-reports" / "upstream-sync-summary-fallback.log"),
                default_elite_cmd,
                "",
            ]

            def run(command):
                result = subprocess.run(command, capture_output=True, timeout=15)
                self.assertEqual(result.returncode, 0, result.stderr.decode())
                return result.stdout.decode().split("\0")

            run(install)
            self.assertEqual(run(read_settings), expected)

            expected[0] = ""
            expected[2] = "custom report path"
            legacy = "python3 scripts/run-elite-sync-gate.py"
            for assignment in (legacy, legacy.replace(" ", "\\ "), f"'{legacy}'", f'"{legacy}"'):
                with self.subTest(assignment=assignment):
                    config.write_text(
                        f"UPSTREAM_SYNC_ELITE_CMD={assignment}\n"
                        "UPSTREAM_SYNC_SUMMARY_LOCAL_PATH='custom report path'\n",
                    )
                    run(install)
                    self.assertEqual(run(read_settings), expected)

            config.write_text(
                f"UPSTREAM_SYNC_ELITE_CMD={default_elite_cmd}\n"
                "UPSTREAM_SYNC_SUMMARY_LOCAL_PATH='custom report path'\n",
            )
            run(install)
            self.assertEqual(run(read_settings), expected)

            with config.open("a") as existing:
                existing.write(f"UPSTREAM_SYNC_ELITE_CMD={default_elite_cmd}\n")
                existing.write("UPSTREAM_SYNC_ELITE_CMD='custom gate command'\n")
            run(install)
            expected[3] = "custom gate command"
            self.assertEqual(run(read_settings), expected)

    def test_installer_refuses_retired_backends_before_restarting_agents(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            stub = root / "launchctl"
            calls = root / "launchctl-calls"
            stub.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> "$LAUNCHCTL_CALLS"\n')
            stub.chmod(0o700)
            wrappers = root / "scripts"
            wrappers.mkdir()
            for name in (
                "run-upstream-webhook-listener.sh",
                "run-upstream-webhook-worker.sh",
                "upstream_webhook_sync.py",
            ):
                (wrappers / name).touch()
            config = root / "settings"
            install = [
                "bash", str(SCRIPTS / "install-upstream-webhook-launchd.sh"),
                "--repo-root", str(root), "--agents-dir", str(root / "agents"),
                "--env-file", str(config), "--log-dir", str(root / "logs"),
            ]
            env = {
                **os.environ, "PATH": f"{root}{os.pathsep}{os.defpath}",
                "LAUNCHCTL_CALLS": str(calls),
            }
            for backend in ("sqs", "kafka"):
                with self.subTest(backend=backend):
                    config.write_text(f"UPSTREAM_SYNC_BACKEND={backend}\n")
                    result = subprocess.run(
                        install, env=env, capture_output=True, text=True, timeout=15, check=False,
                    )
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertIn("UPSTREAM_SYNC_BACKEND must be sqlite", result.stderr)
                    self.assertFalse(calls.exists())

    def test_plists_preserve_configured_paths(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve()
            fixture = root / "listener & worker"
            wrappers = fixture / "scripts"
            wrappers.mkdir(parents=True)
            for name in (
                "run-upstream-webhook-listener.sh",
                "run-upstream-webhook-worker.sh",
                "upstream_webhook_sync.py",
            ):
                (wrappers / name).touch()
            agents = root / "launch agents"
            config = root / "settings & state" / "webhook input\r\n"
            logs = root / "listener & worker logs <local>"
            command_bin = root / "commands & tools"
            command_bin.mkdir()
            cargo = command_bin / "cargo"
            cargo.touch(mode=0o700)
            cargo_home = root / "cargo <cache>"
            rustup_home = root / "rust & tools"
            launchctl = command_bin / "launchctl"
            launchctl.write_text('#!/bin/sh\n: > "${0%/*}/launchctl.called"\nexit 97\n')
            launchctl.chmod(0o700)
            label = "test.hermes.webhook"

            subprocess.run(
                [
                    "env", f"PATH={command_bin.name}{os.pathsep}{os.defpath}",
                    f"CARGO_HOME={cargo_home.name}", f"RUSTUP_HOME={rustup_home.name}",
                    "UPSTREAM_SYNC_AUTO_GENERATE_SECRET=0", "bash",
                    str(SCRIPTS / "install-upstream-webhook-launchd.sh"),
                    "--repo-root", str(fixture), "--agents-dir", str(agents),
                    "--env-file", str(config), "--log-dir", str(logs),
                    "--label-prefix", label, "--no-load",
                ],
                cwd=root,
                check=True,
                capture_output=True,
                timeout=15,
            )
            self.assertFalse((command_bin / "launchctl.called").exists())

            for role in ("listener", "worker"):
                with self.subTest(role=role):
                    service = f"{label}.upstream_webhook_{role}"
                    data = plistlib.loads((agents / f"{service}.plist").read_bytes())
                    self.assertEqual(data["Label"], service)
                    self.assertEqual(data["WorkingDirectory"], str(fixture))
                    self.assertEqual(
                        data["ProgramArguments"],
                        ["/usr/bin/env", "bash", str(wrappers / f"run-upstream-webhook-{role}.sh")],
                    )
                    self.assertEqual(data["EnvironmentVariables"]["REPO_ROOT"], str(fixture))
                    self.assertEqual(data["EnvironmentVariables"]["UPSTREAM_SYNC_ENV_FILE"], str(config))
                    if role == "listener":
                        self.assertEqual(data["EnvironmentVariables"]["UPSTREAM_SYNC_CARGO"], str(cargo))
                        self.assertEqual(data["EnvironmentVariables"]["CARGO_HOME"], str(cargo_home))
                        self.assertEqual(data["EnvironmentVariables"]["RUSTUP_HOME"], str(rustup_home))
                    else:
                        self.assertNotIn("UPSTREAM_SYNC_CARGO", data["EnvironmentVariables"])
                    self.assertEqual(data["StandardOutPath"], str(logs / f"upstream-webhook-{role}.out.log"))
                    self.assertEqual(data["StandardErrorPath"], str(logs / f"upstream-webhook-{role}.err.log"))
                    self.assertTrue(data["RunAtLoad"])
                    self.assertTrue(data["KeepAlive"])


@unittest.skipUnless(
    sys.platform == "darwin" and os.environ.get("HERMES_TEST_LAUNCHD_LIFECYCLE") == "1",
    "native launchd fixture requires an explicitly enabled macOS login session",
)
class NativeWebhookLaunchdTests(unittest.TestCase):
    def assert_delivery_queued(self, port, body, headers, error_log):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            client = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
            try:
                client.connect()
            except (ConnectionRefusedError, TimeoutError):
                client.close()
                time.sleep(0.2)
                continue
            try:
                client.request("POST", "/github/upstream-sync", body, headers)
                response = client.getresponse()
                payload = response.read()
                self.assertEqual(response.status, 200, payload)
                self.assertTrue(json.loads(payload)["queued"])
                return
            finally:
                client.close()
        detail = error_log.read_text(encoding="utf-8")[-2000:] if error_log.exists() else ""
        self.fail(f"listener did not bind: {detail}")

    def test_rust_listener_restarts_and_queues_signed_deliveries(self):
        from scripts.upstream_webhook_sync import SqliteQueue

        with tempfile.TemporaryDirectory(prefix="hermes-rust-launchd-") as scratch:
            root = Path(scratch).resolve()
            secret = "synthetic-launchd-fixture"
            repo = "fixture/upstream"
            db = root / "fixture queue.sqlite"
            queue = SqliteQueue(str(db))
            with socket.socket() as available:
                available.bind(("127.0.0.1", 0))
                port = available.getsockname()[1]
            settings = root / "webhook settings"
            settings.write_text(
                f"GITHUB_WEBHOOK_SECRET={secret}\n"
                f"UPSTREAM_SYNC_PORT={port}\n"
                f"UPSTREAM_SYNC_EXPECTED_REPO={repo}\n"
                f"UPSTREAM_SYNC_SQLITE_PATH={shlex.quote(str(db))}\n",
                encoding="utf-8",
            )
            prefix = f"test.hermes.rust.webhook.{uuid.uuid4().hex}"
            label = f"{prefix}.upstream_webhook_listener"
            domain = f"gui/{os.getuid()}"
            target = f"{domain}/{label}"
            agents = root / "launch agents"
            logs = root / "logs"
            plist = agents / f"{label}.plist"
            env = {
                "HOME": str(Path.home()), "PATH": os.environ["PATH"],
                "UPSTREAM_SYNC_AUTO_GENERATE_SECRET": "0",
            }
            for name in ("CARGO_HOME", "RUSTUP_HOME"):
                if value := os.environ.get(name):
                    env[name] = value

            def command(*args, check=True, timeout=20):
                result = subprocess.run(
                    args, cwd=SCRIPTS.parent, env=env, capture_output=True, text=True, timeout=timeout,
                )
                if check:
                    self.assertEqual(result.returncode, 0, result.stderr)
                return result

            def wait_for_stop():
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    try:
                        with socket.create_connection(("127.0.0.1", port), timeout=2):
                            time.sleep(0.2)
                    except ConnectionRefusedError:
                        return
                self.fail("listener still accepts connections after bootout")

            command("/bin/launchctl", "print", domain)
            command("cargo", "build", "--quiet", "--locked", "-p", "hermes-upstream-sync", timeout=115)
            command(
                "/bin/bash", str(SCRIPTS / "install-upstream-webhook-launchd.sh"),
                "--repo-root", str(SCRIPTS.parent), "--label-prefix", prefix, "--no-load",
                "--agents-dir", str(agents), "--env-file", str(settings), "--log-dir", str(logs),
            )
            error_log = logs / "upstream-webhook-listener.err.log"
            try:
                for delivery in ("fixture-first", "fixture-after-restart"):
                    command("/bin/launchctl", "bootstrap", domain, str(plist))
                    body = json.dumps({
                        "repository": {"full_name": repo}, "ref": "refs/heads/main",
                        "after": "a" * 40, "test_delivery": delivery,
                    }).encode()
                    signature = hmac.digest(secret.encode(), body, "sha256").hex()
                    headers = {
                        "X-GitHub-Delivery": delivery, "X-GitHub-Event": "push",
                        "X-Hub-Signature-256": f"sha256={signature}",
                    }
                    self.assert_delivery_queued(port, body, headers, error_log)
                    item = queue.claim_next()
                    self.assertIsNotNone(item)
                    self.assertEqual(item.event.delivery_id, delivery)
                    command("/bin/launchctl", "bootout", target)
                    wait_for_stop()
                self.assertIsNone(queue.claim_next())
            finally:
                command("/bin/launchctl", "bootout", target, check=False)

    def test_installer_starts_restarts_and_stops_both_agents(self):
        with tempfile.TemporaryDirectory(prefix="hermes-native-launchd-") as scratch:
            root = Path(scratch).resolve()
            repo = root / "repo with 'quotes' & spaces"
            wrappers = repo / "scripts"
            wrappers.mkdir(parents=True)
            for role in ("listener", "worker"):
                (wrappers / f"run-upstream-webhook-{role}.sh").write_text(
                    '#!/bin/bash\n'
                    'set -eu\n'
                    'source "$UPSTREAM_SYNC_ENV_FILE"\n'
                    'printf "%s\\n" "$$" "$PWD" "$UPSTREAM_SYNC_SUMMARY_LOCAL_PATH" > "$0.ready.$$"\n'
                    'mv -f "$0.ready.$$" "$0.ready"\n'
                    'trap "exit 0" TERM INT\n'
                    'while :; do sleep 1; done\n',
                    encoding="utf-8",
                )
            (wrappers / "upstream_webhook_sync.py").touch()
            label = f"test.hermes.webhook.{uuid.uuid4().hex}"
            domain = f"gui/{os.getuid()}"
            targets = {
                role: f"{domain}/{label}.upstream_webhook_{role}"
                for role in ("listener", "worker")
            }
            env = {
                "HOME": str(root),
                "PATH": os.defpath,
                "UPSTREAM_SYNC_AUTO_GENERATE_SECRET": "0",
            }

            def command(*args, check=True):
                result = subprocess.run(
                    args, env=env, capture_output=True, text=True, timeout=20,
                )
                if check:
                    self.assertEqual(result.returncode, 0, result.stderr)
                return result

            def wait_for_marker(role, prior_pid):
                marker = wrappers / f"run-upstream-webhook-{role}.sh.ready"
                deadline = time.monotonic() + 25
                while time.monotonic() < deadline:
                    if marker.exists():
                        pid, cwd, summary = marker.read_text(encoding="utf-8").splitlines()
                        status = command("/bin/launchctl", "print", targets[role], check=False)
                        current = status.stdout.splitlines()
                        if pid != prior_pid and f"pid = {pid}" in map(str.strip, current):
                            self.assertEqual(cwd, str(repo))
                            self.assertEqual(
                                summary, str(repo / ".sync-reports/upstream-sync-summary-fallback.log")
                            )
                            return pid
                    time.sleep(0.2)
                self.fail(f"{role} did not start a new process before the deadline")

            def wait_for_stop(target, pid):
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline:
                    status = command("/bin/launchctl", "print", target, check=False)
                    if status.returncode != 0:
                        try:
                            os.kill(int(pid), 0)
                        except ProcessLookupError:
                            return
                    time.sleep(0.2)
                self.fail(f"{target} was still registered or running after bootout")

            command("/bin/launchctl", "print", domain)
            install = [
                "/bin/bash", str(SCRIPTS / "install-upstream-webhook-launchd.sh"),
                "--repo-root", str(repo), "--label-prefix", label,
                "--agents-dir", str(root / "launch agents"),
                "--env-file", str(root / "webhook & settings"),
                "--log-dir", str(root / "webhook & logs"),
            ]
            try:
                command(*install)
                initial = {role: wait_for_marker(role, None) for role in targets}
                command(*install)
                restarted = {role: wait_for_marker(role, initial[role]) for role in targets}
                for role, target in targets.items():
                    command("/bin/launchctl", "bootout", target)
                    wait_for_stop(target, restarted[role])
            finally:
                for target in targets.values():
                    command("/bin/launchctl", "bootout", target, check=False)
