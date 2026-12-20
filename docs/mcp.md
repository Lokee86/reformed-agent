# MCP Runtime

Reformed Agent supports MCP in both directions:

- MCP client mode: connect Reformed Agent to external MCP servers and expose their tools to the runtime.
- MCP server mode: run `reformed mcp serve` so another MCP client can call Reformed Agent tools over stdio.

The implementation is Rust-native in `crates/hermes-mcp` and is surfaced through `reformed mcp ...` commands.

## Client Configuration

Add MCP servers with the CLI:

```bash
reformed mcp add filesystem --command npx --parallel-tools
reformed mcp add remote-api --url https://example.com/mcp
reformed mcp list
reformed mcp test remote-api
```

The CLI keeps `mcp_servers.json` and `config.yaml` synchronized under the Hermes home directory.

Equivalent JSON shape:

```json
{
  "filesystem": {
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
    "enabled": true,
    "supports_parallel_tool_calls": true
  },
  "remote-api": {
    "url": "https://example.com/mcp",
    "enabled": true,
    "keepalive_interval": 10
  }
}
```

Validation rules:

- Every server must have either `url` or `command`.
- `url` must use `http` or `https`.
- If both `url` and `command` are present, HTTP wins and the CLI prints a warning.
- `supports_parallel_tool_calls` is preserved and displayed by `mcp list` and `mcp test`.
- `keepalive_interval` is optional for HTTP/SSE servers. It defaults to 180 seconds and is floored at 5 seconds; set it below a server's idle session TTL when that server expires sessions aggressively.
- `headers` (config.yaml only) is sent with every request to a `url` server; `${VAR}` references in it are read from the environment when the config loads, so a key need not be written into the file. No redirect, and no message endpoint an older server names, leaves the server's origin, so the headers go only to the server named.

### Local stdio framing

A local server entry without `stdio_mode` uses `standard_legacy`: one JSON
message per line, as the MCP specification's stdio transport frames it, then the
initialize handshake. Set `stdio_mode: standard_stdio` to also discover support
for MCP 2026-07-28 first; if discovery is unsupported or the server stays silent,
Hermes tries initialize on the same process. Set `stdio_mode: legacy_framed` for
a server that only reads Content-Length headers, such as `reformed mcp serve`
(also run as `hermes mcp serve`) built before 24 November 2026. Until then the
default was `legacy_framed`, so an entry for such a server now needs that line.

A framing mismatch fails at once when the server answers in the other framing,
with an error naming the `stdio_mode` to set. A server that stays silent instead
fails at the connect timeout, and that error names the setting too. Blank lines
between messages are skipped.

`reformed mcp serve` answers either framing: it judges the client's framing
from its first message and replies in kind.

```yaml
mcp_servers:
  - name: local-sdk
    command: /path/to/local-mcp-server
    stdio_mode: standard_stdio
```

A matching `mcp_servers.json` record can also set `stdio_mode`. An explicit
value in `config.yaml` takes precedence when both files set it.

After a terminal MCP 2026-07-28 stdio failure, the next request reconnects.
The failed call returns an error. Check its outcome before retrying a tool
call that could have made changes.

### Per-request Streamable HTTP

Set `modern_http: true` on a `url` entry to probe for MCP 2026-07-28 with
`server/discover`. Compatible older responses can lead to the legacy
handshake. Once discovery succeeds, Hermes sends each request as its own POST
with the version, method and schema-defined parameter headers. You can refresh
`tools/list` if the server changes its parameter headers before retrying a call.
Use HTTPS for remote endpoints and HTTP only for a loopback fixture or server.
This mode supports JSON and request-scoped event streams. Subscriptions and
input-required continuations are pending.

### Hosted tool catalogue

A hosted catalogue such as [Composio Connect](https://docs.composio.dev/docs/composio-connect) exposes its app integrations (1,500+ apps, by its own count) through one Streamable HTTP MCP server. Add it to `config.yaml` with its key in an environment variable:

```yaml
mcp_servers:
  - name: composio
    url: "https://connect.composio.dev/mcp"
    headers:
      x-consumer-api-key: "${COMPOSIO_CONSUMER_KEY}"
```

Set `COMPOSIO_CONSUMER_KEY` to the consumer key from Composio's dashboard (an account with Composio is needed). Its search, schema, execute and connection tools then appear as MCP tools, and the first use of an app returns an OAuth link to approve in a browser. The same shape works for any catalogue that takes an API key header. `hermes_cli`'s `hosted_catalogue_preset_reaches_a_streamable_http_server` test runs this preset against a local Streamable HTTP server.

### Gateway tool mode

By default (`mcp_tool_mode: direct`) every MCP tool is its own tool in the model's tool list. With many servers, set:

```yaml
mcp_tool_mode: gateway
```

The model then sees one `mcp` tool in their place:

- `{"action": "search", "query": "create issue", "limit": 10}` returns the matching tools' names, descriptions and input schemas (an empty query lists them all; `limit` defaults to 10, at most 50);
- `{"action": "call", "tool": "mcp_github_create_issue", "arguments": {...}}` runs that tool through the same dispatch as a direct call, so tool policy, secret refusal, masking, raw-output requests and the tool's size limit apply as before.

The tool list then stays byte-identical whichever servers connect in time, fail or send `tools/list_changed`, so the provider's prompt cache keeps hitting. The gateway reaches only the MCP tools direct mode would list for the CLI: `tools_config.disabled`, `agent.disabled_toolsets` and custom `platform_toolsets` apply, `/tools enable|disable` and `/reload` update its reach, and disabling `mcp` itself leaves it nothing to reach. A tool policy allowlist must allow `mcp` as well as the MCP tools. The mode covers the servers in `config.yaml`; servers an ACP client passes keep direct mode. Hooks and progress lines name the `mcp` tool, not the MCP tool it calls.

## Runtime Behavior

`crates/hermes-mcp` provides:

- stdio and Streamable HTTP transports. As the MCP specification advises, the first message is POSTed to the URL; only when that answers with a 4xx other than 401 or 403 and `<url>/sse` answers is the server spoken to as the older HTTP+SSE kind. Its message endpoint is the one its `mcp-message-endpoint` header or first `endpoint` event names, within its origin, else `<url>/message`; its replies are read from the body of each POST and from the GET stream, which is held open.
- `initialize`, `tools/list`, `tools/call`, `resources/list`, `resources/read`, `prompts/list`, and `prompts/get` client methods.
- Parallel connection/discovery reporting through `McpManager::connect_all_parallel`.
- Server-initiated sampling through `sampling/createMessage` with per-client policy, callback wiring, rate limits, token caps, model allowlists, tool-loop limits, and audit counters.
- HTTP/SSE keepalive probes using MCP `ping`, with `tools/list` fallback for servers that do not implement optional `ping`, plus reconnect on failed keepalive.
- Stale transport detection with one reconnect attempt on tool calls.
- Bearer/OAuth authentication providers for remote servers.
- Media block caching for image tool responses.

Parallel discovery gives each configured server an independent connection future, so one slow or broken server does not consume the entire startup budget for other servers.

## Sampling

MCP servers can ask the Reformed Agent client to run an LLM request with `sampling/createMessage`. Configure policy in Rust with `SamplingConfig` and a callback:

```rust
use std::sync::Arc;

use hermes_mcp::{LlmCallback, McpClient, McpServerConfig, SamplingConfig};

let callback: LlmCallback = Arc::new(|request| {
    Box::pin(async move {
        // Route `request` to the selected Reformed Agent model backend.
        Ok(serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "sampled response"
                }
            }]
        }))
    })
});

let config = McpServerConfig::stdio("my-mcp-server", vec![])
    .with_sampling_config(SamplingConfig {
        max_rpm: 10,
        max_tokens_cap: 4096,
        allowed_models: vec![],
        max_tool_rounds: 5,
        ..SamplingConfig::default()
    });

let mut client = McpClient::new(config);
client.set_sampling_callback(callback);
```

When a server interleaves `sampling/createMessage` while the client is waiting for another response, the transport loop replies to the sampling request and then continues waiting for the original response.

Use `SamplingConfig { enabled: false, .. }` for untrusted servers.

## Server Mode

Run Reformed Agent as an MCP stdio server:

```bash
reformed mcp serve
```

Example MCP client config:

```json
{
  "mcpServers": {
    "reformed-agent": {
      "command": "reformed",
      "args": ["mcp", "serve"]
    }
  }
}
```

The server exposes Reformed Agent tool definitions through MCP `tools/list` and runs tool calls through the same Rust tool registry used by the agent runtime.

## Sentrux Profile

Reformed Agent includes a convenience profile for the Sentrux MCP backend:

```bash
reformed mcp sentrux
reformed mcp sentrux-status
reformed mcp sentrux-remove
```

This configures the Sentrux MCP command in both JSON and YAML config surfaces and marks it as safe for parallel tool calls.

## Reliquary Profile

Reformed Agent also includes an opt-in profile for an external standalone `reliquary` MCP server (not bundled):

```bash
reformed mcp reliquary
reformed mcp reliquary-status
reformed mcp reliquary-remove
```

This configures `reliquary mcp --rel <hermes_home>/reliquary/workspace.rel --config <hermes_home>/reliquary/reliquary.cfg` in both JSON and YAML config surfaces with `supports_parallel_tool_calls: false` to respect owner file leases. Install the standalone `reliquary` executable and run `reliquary setup` first; `memory_context_retrieval` requires a configured local `reliquary.cfg` runtime. The CLI preset fails closed when `<hermes_home>` contains whitespace because `config.yaml` splits command strings on whitespace; configure `mcp_servers.json` directly if your home path contains spaces.
