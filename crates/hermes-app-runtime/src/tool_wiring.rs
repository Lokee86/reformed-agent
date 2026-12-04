//! Tool wiring shared by every host that runs agent turns: the bridge from
//! the tool registry to the agent's registry, and the terminal's approval
//! binding.

use std::sync::Arc;

use hermes_agent::agent_loop::ToolRegistry as AgentToolRegistry;
use hermes_core::{TerminalBackend, ToolSchema};
use hermes_tools::gateway_approval::GatewayApprovalBinding;
use hermes_tools::tools::terminal::TerminalHandler;
use hermes_tools::{ToolOverrides, ToolRegistry};
use serde_json::Value;

/// The agent's registry over every tool in `tools`, dispatching each tool
/// named in `overrides` to that handler; see [`ToolRegistry::dispatch_with`].
pub fn bridge_tool_registry_with(
    tools: &ToolRegistry,
    overrides: ToolOverrides,
) -> AgentToolRegistry {
    let tools_clone = tools.clone();
    let overrides = Arc::new(overrides);
    bridge_tool_schemas(tools, &[], move |name, params| {
        Ok(tools_clone.dispatch_with(name, params, &overrides))
    })
}

/// The agent's tools for a session: those in `offered`, the list planned for
/// the model, with `overrides`. A run given no list of its own (a sub-agent
/// with its own toolset, the background review) then reaches no tool the
/// session hides.
pub fn bridge_offered_tools_with(
    tools: &ToolRegistry,
    offered: &[ToolSchema],
    overrides: ToolOverrides,
) -> AgentToolRegistry {
    let mut bridged = bridge_tool_registry_with(tools, overrides);
    bridged.retain_offered(offered);
    bridged
}

/// The agent's registry over the tools in `tools` not named in `excluded`,
/// each call going to `dispatch`.
pub fn bridge_tool_schemas(
    tools: &ToolRegistry,
    excluded: &[&str],
    dispatch: impl Fn(&str, Value) -> Result<String, hermes_core::ToolError>
        + Clone
        + Send
        + Sync
        + 'static,
) -> AgentToolRegistry {
    let mut agent_registry = AgentToolRegistry::new();
    // In gateway mode MCP server tools are reached only through the gateway,
    // which holds each call to the session's MCP scope.
    let gateway = hermes_tools::mcp_gateway::is_mcp_gateway_registered(tools);
    for schema in tools.get_definitions() {
        if excluded.iter().any(|name| schema.name == *name)
            || (gateway && hermes_tools::mcp_gateway::is_mcp_server_tool(tools, &schema.name))
        {
            continue;
        }
        let name = schema.name.clone();
        let dispatch = dispatch.clone();
        agent_registry.register(
            name.clone(),
            schema,
            Arc::new(move |params: Value| dispatch(&name, params)),
        );
    }
    agent_registry
}

/// Puts in `overrides` a terminal on `backend` that, for a command needing
/// confirmation, asks the user `binding` names instead of refusing it.
pub fn bind_terminal_approval(
    overrides: &mut ToolOverrides,
    backend: Arc<dyn TerminalBackend>,
    binding: GatewayApprovalBinding,
) {
    let terminal = TerminalHandler::new(backend).with_gateway_approval(binding);
    overrides.insert("terminal".to_string(), Arc::new(terminal));
}

#[cfg(test)]
#[path = "tool_wiring_tests.rs"]
mod tests;
