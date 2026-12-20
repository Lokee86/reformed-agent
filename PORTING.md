# Rust desktop gateway

On Windows, `reformed gateway run` hosts the Rust gateway. The desktop and CLI
connect to it through a local named pipe. No Python service is required.

| Upstream behaviour | Rust implementation |
| --- | --- |
| `gateway/control_socket.py` and `gateway/runtime_bootstrap_windows.py` select a local pipe for the resolved profile | [Local pipe](crates/hermes-config/src/owner_only/local_pipe.rs) checks both peers and the pipe owner. The name uses the normalised home hash and preserves case under case-sensitive directories. |
| `hermes_cli/gateway_runtime_discovery.py` and `gateway_runtime_start.py` find or start the owner | [Local runtime](crates/hermes-desktop-gateway/src/local.rs) and [Windows transport](crates/hermes-desktop-gateway/src/local/windows.rs) claim the pipe, start the gateway once and verify the gateway process on discovery. |
| `hermes_cli/gateway_runtime_tickets.py` issues short-lived tickets | [Desktop attachment](crates/reformed-desktop/src/engine/attach.rs) checks the profile and instance before using the existing one-use ticket and loopback protocol. |

The Rust desktop uses a private child by default. With `--attach-gateway`
the desktop records the session ID, submission ID and gateway replay epoch
before sending. [Recovery](crates/reformed-desktop/src/bridge/recovery.rs)
resumes that session without submitting again. The gateway returns the saved
messages, the matching turn's status and a position in the event stream.
For a running turn it includes the available reply text. The window then
shows later events without replaying the saved messages. A private child
stops with the window. An uncertain outcome stays visible until the user
checks it.

Windows serves one local profile per process. The sign-in session, elevation
and integrity level must match. The profile needs a local volume that supports
file permissions and hard links, such as NTFS. On a share, a mapped drive or
any other volume, `reformed gateway run` still runs without desktop
attachment, and `gateway status` and `stop` cannot reach that gateway. This
port excludes the Unix browser controls and the upstream profile multiplexer.
A gateway restart or machine shutdown can interrupt work.

The [real engine tests](crates/reformed-desktop/tests/engine_real.rs) count
the initial model request, the tool result request and the tool effect
separately. The [Windows CLI test](crates/hermes-cli/tests/gateway_windows.rs)
checks isolation between 2 profiles with the same display name.
