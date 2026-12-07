# Reliquary in Reformed Agent

An enrolled profile uses native Reliquary for chat capture and Memory Context. Reformed saves the transcript and capture intent together in its session database. Reliquary accepts the copy, runs its owner workers and returns the evidence through Reformed's model request.

## First use

Reliquary is excluded from standard builds. For an explicit local build,
use `cargo build --locked -p hermes-cli --bin hermes-agent-ultra --features reliquary`.
An installed build still needs per-profile enrollment before using native memory.

This draft uses a temporary Git revision, not a registry release. It is not
ready to merge until the all-features source and license checks pass.

Run these commands in the Reformed profile you want to enroll.

~~~sh
hermes-ultra memory setup reliquary
hermes-ultra memory status
~~~

Enrollment creates `reliquary/general.rel` and `reliquary/active.phy` under the profile. To enroll an existing pair, add `--rel PATH --phy PATH`. Use both flags with `--dry-run` to see the registration location without opening the owners. Existing owners retain their IDs and file lifecycle.

Set up the compatible embedding and model routes in a Reliquary Switchboard configuration at `reliquary.cfg` in the same profile. Select General Decision for Perception. `memory status` reports available routes and Core work status. Turns saved before routes are ready stay queued. Reopening an enrolled turn resumes queued work and `memory resume` drains it from the CLI. [Reliquary runtime configuration](https://github.com/Lokee86/Reliquary/blob/d840b90fbce75e3d81364a5ca4b100ece205d704/docs/configured-runtime.md)

## Scope and model requests

The profile registry is `reliquary.json`. The `local` binding serves the profile's foreground CLI, TUI and ACP. A `workspace:<absolute path>` entry can select a different pair. Each route can list `related_rels` that the route is authorized to read through existing REL dependencies.

Gateway routes require an explicit binding. A scope key is `gateway:` followed by a compact JSON array of platform, conversation, thread or null, and authenticated caller. For example, a gateway room with no thread and a caller named `1234` may use `gateway:["discord","room-id",null,"1234"]`. A bearer-authenticated API server uses `gateway:["api_server","api-credential",null,"api-credential"]`. All holders of the gateway bearer share that registration. Webhook requests have no native admission.

Reformed presents the Context tool on enrolled turns. After the model receives a checked package it can open its exact Archive, Echo, Memory and graph references for that turn. When `memory_context_enabled` is false, the profile offers direct structured recall. Ordinary and Observation results are ranked in Core. `create_memory` requests REL or PHY retention of the committed user turn and returns a request ID for checking settlement.

Set `ego_enabled` in the profile registry to use Ego and Pins. When present, the selected Identity occupies the default persona slot. Native private Perception uses the `phy_perception_enabled` setting. The integration checks the registry on authorized operations and invalidates outstanding turns when the binding changes.

## Operator commands

- `memory status` shows owner IDs, route readiness, processing controls and held work.
- `memory pause` and `memory resume` change Core processing for the General REL. Supply the exact retry target printed by status as JSON to `memory retry`.
- `memory archive QUERY` searches the Archive. `memory archive-tree` lists visible branch heads. Both are read-only.
- `memory identity` shows the active selection. Run `memory identity PATH` to review a JSON draft containing `name`, `text` and optional `select`. Supply the existing `id` and `revision` to edit it. Add `-y` to approve the draft for writing.
- `memory off` disables recall and future capture for this profile. A committed source withdrawal stays queued. Remove the profile's `.memory_disabled` marker to re-enable the existing enrollment.

Native owner locks coordinate Reformed with Reliquary's own tools. When another process holds the writable mount, close that process or work on a disposable copy. User-initiated deletion and rewind of a copied turn generate a durable withdrawal. While the change is pending, Reformed fences affected owner evidence. Core requires its open import to settle before it accepts the withdrawal.

## Build and verification

The default CLI feature includes `reliquary`. Build without it using `--no-default-features --features gateway-adapters-all`. The exact Core pin and corresponding source are in [RELIQUARY-NOTICE](../RELIQUARY-NOTICE).

~~~sh
cargo test -p hermes-agent --locked --features reliquary --lib native_reliquary
~~~

This candidate covers plain REL/PHY enrollment. Governed-service identity handoff needs a verified Reformed account binding. The desktop preview owns a separate tool-less route. Release artifacts and full Mercury behavior are subject to parity verification.
