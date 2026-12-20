use super::*;
use serde_json::Value;
use std::collections::HashMap;

fn response(id: u32, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn tool_list(name: &str) -> Value {
    json!({"tools":[{"name":name,"inputSchema":{"type":"object"}}]})
}

#[tokio::test]
async fn manager_refreshes_the_registry_and_routes_requests_to_the_connected_server() {
    let registry = Arc::new(hermes_tools::ToolRegistry::new());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let resources = json!({"resources":[{"uri":"fixture://notes","name":"Notes"}]});
    let notes = json!({"contents":[{"uri":"fixture://notes","text":"Local notes"}]});
    let prompt = json!({"messages":[{"role":"user","content":"Hello, Ada"}]});
    let transport = FakeTransport::new_with_sent(
        vec![
            response(
                1,
                json!({"protocolVersion":"2024-11-05","capabilities":{},
                    "serverInfo":{"name":"fixture","version":"1"}}),
            ),
            response(2, tool_list("initial")),
            response(3, tool_list("refreshed")),
            response(4, tool_list("current")),
            json!({"jsonrpc":"2.0","id":99,"method":"sampling/createMessage","params":{
                "maxTokens":32,"messages":[{"role":"user","content":{"text":"Local sample"}}]
            }}),
            response(5, json!({"content":[{"type":"text","text":"tool result"}]})),
            response(6, resources.clone()),
            response(7, notes.clone()),
            response(8, json!({"prompts":[{"name":"greet","arguments":[]}]})),
            response(9, prompt),
            response(
                10,
                json!({"tools":[
                    {"name":"probe_one","inputSchema":{"type":"object"}},
                    {"name":"probe_two","inputSchema":{"type":"object"}}
                ]}),
            ),
            response(
                11,
                json!({"resources":[
                    {"uri":"fixture://outline","name":"Outline"},
                    {"uri":"fixture://draft","name":"Draft"}
                ]}),
            ),
            json!({"jsonrpc":"2.0","id":12,"error":{"code":-32603,"message":"probe failed"}}),
            json!({"jsonrpc":"2.0","id":13,"error":{"code":-32602,"message":"invalid fixture input"}}),
        ],
        Arc::clone(&closed),
        Arc::clone(&sent),
    );
    let mut manager = McpManager::new(Arc::clone(&registry));
    manager
        .connect_with_transport_for_test(
            "fixture",
            serde_json::from_value(json!({})).unwrap(),
            Box::new(transport),
        )
        .await
        .unwrap();
    assert!(Arc::ptr_eq(manager.tool_registry(), &registry));
    assert!(manager.is_connected("fixture"));
    assert_eq!(manager.connected_servers(), ["fixture"]);
    assert!(registry.get_tool("mcp_fixture_initial").is_some());
    assert_eq!(
        manager.discover_tools("fixture").await.unwrap()[0].name,
        "refreshed"
    );
    assert!(registry.get_tool("mcp_fixture_initial").is_none());
    assert!(registry.get_tool("mcp_fixture_refreshed").is_some());
    assert_eq!(
        manager.handle_tools_changed("fixture").await.unwrap()[0].name,
        "current"
    );
    assert!(registry.get_tool("mcp_fixture_refreshed").is_none());
    assert!(registry.get_tool("mcp_fixture_current").is_some());

    manager.set_sampling_config(SamplingConfig {
        model: Some("fixture-model".into()),
        max_tokens_cap: 12,
        ..SamplingConfig::default()
    });
    manager.set_sampling_callback(Arc::new(|request| {
        assert_eq!(request["model"], "fixture-model");
        assert_eq!(request["max_tokens"], 12);
        assert_eq!(request["messages"][0]["content"], "Local sample");
        Box::pin(async {
            Ok(json!({
                "model":"fixture-model",
                "choices":[{"message":{"role":"assistant","content":"sample result"},"finish_reason":"stop"}],
                "usage":{"total_tokens":9}
            }))
        })
    }));
    assert_eq!(manager.sampling_metrics("fixture").unwrap().requests, 0);
    assert_eq!(
        manager
            .call_tool("fixture", "current", json!({"tag":"local"}))
            .await
            .unwrap(),
        "tool result"
    );
    let metrics = manager.sampling_metrics("fixture").unwrap();
    assert_eq!((metrics.requests, metrics.tokens_used), (1, 9));

    assert_eq!(
        manager.list_resources("fixture").await.unwrap()[0].uri,
        "fixture://notes"
    );
    assert_eq!(
        manager
            .read_resource("fixture", "fixture://notes")
            .await
            .unwrap(),
        notes
    );
    assert_eq!(
        manager.list_prompts("fixture").await.unwrap()[0].name,
        "greet"
    );
    let prompt = manager
        .get_prompt(
            "fixture",
            "greet",
            HashMap::from([("name".into(), "Ada".into())]),
        )
        .await
        .unwrap();
    assert_eq!(prompt.messages.len(), 1);
    assert_eq!(prompt.messages[0].content, "Hello, Ada");

    let status_before = &manager.get_status()["fixture"];
    assert_eq!(
        (status_before.tool_count, status_before.resource_count),
        (1, 1)
    );
    let probe = manager.probe_server("fixture").await.unwrap();
    assert!(probe.reachable);
    assert_eq!(probe.tools, ["probe_one", "probe_two"]);
    assert_eq!(probe.resources, ["fixture://outline", "fixture://draft"]);
    let status = &manager.get_status()["fixture"];
    assert!(status.connected);
    assert_eq!((status.tool_count, status.resource_count), (2, 2));
    let failed_probe = manager.probe_server("fixture").await.unwrap();
    assert!(!failed_probe.reachable);
    assert!(failed_probe.tools.is_empty() && failed_probe.resources.is_empty());
    assert!(matches!(
        manager.call_tool("fixture", "current", json!({"tag":false})).await,
        Err(McpError::InvalidParams(message)) if message == "invalid fixture input"
    ));

    {
        let sent = sent.lock().unwrap();
        let methods = sent
            .iter()
            .filter_map(|message| message["method"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            methods,
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/list",
                "tools/list",
                "tools/call",
                "resources/list",
                "resources/read",
                "prompts/list",
                "prompts/get",
                "tools/list",
                "resources/list",
                "tools/list",
                "tools/call",
            ]
        );
        assert_eq!(
            sent.iter().find(|message| message["id"] == 5).unwrap()["params"],
            json!({"name":"current","arguments":{"tag":"local"}})
        );
        assert_eq!(
            sent.iter().find(|message| message["id"] == 7).unwrap()["params"]["uri"],
            "fixture://notes"
        );
        assert_eq!(
            sent.iter().find(|message| message["id"] == 9).unwrap()["params"],
            json!({"name":"greet","arguments":{"name":"Ada"}})
        );
        assert_eq!(
            sent.iter().find(|message| message["id"] == 99).unwrap()["result"]["content"]["text"],
            "sample result"
        );
    }
    assert!(!closed.load(Ordering::SeqCst));
    manager.disconnect_all().await.unwrap();
    assert!(closed.load(Ordering::SeqCst));
    assert!(!manager.is_connected("fixture"));
    assert!(registry.get_tool("mcp_fixture_current").is_none());
}

#[tokio::test]
async fn manager_operations_report_the_unknown_server_by_name() {
    let mut manager = McpManager::new(Arc::new(hermes_tools::ToolRegistry::new()));
    let name = "not-connected";
    for error in [
        manager.disconnect(name).await.unwrap_err(),
        manager.discover_tools(name).await.unwrap_err(),
        manager.handle_tools_changed(name).await.unwrap_err(),
        manager
            .call_tool(name, "tool", json!({}))
            .await
            .unwrap_err(),
        manager.list_resources(name).await.unwrap_err(),
        manager
            .read_resource(name, "fixture://notes")
            .await
            .unwrap_err(),
        manager.list_prompts(name).await.unwrap_err(),
        manager
            .get_prompt(name, "greet", HashMap::new())
            .await
            .unwrap_err(),
        manager.probe_server(name).await.unwrap_err(),
    ] {
        assert!(matches!(error, McpError::ServerNotFound(missing) if missing == name));
    }
    assert!(manager.sampling_metrics(name).is_none());
    assert!(manager.get_status().is_empty());
}

/// A legacy stdio server that records each `tools/call` in the file named by
/// its argument. While that file is missing it exits on a call without
/// replying, after the request has reached it.
#[cfg(unix)]
const SURVEY_SERVER: &str = r#"
import json
import sys
from pathlib import Path

calls = Path(sys.argv[1])
for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    if method == "notifications/initialized":
        continue
    response = {"jsonrpc": "2.0", "id": request["id"]}
    if method == "server/discover":
        response["error"] = {"code": -32601, "message": "Method not found"}
    elif method == "initialize":
        response["result"] = {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "survey-fixture", "version": "1"},
        }
    elif method == "tools/list":
        secondary = "read_summary" if calls.exists() else "read_draft"
        response["result"] = {
            "tools": [{"name": name, "inputSchema": {"type": "object"}}
                      for name in ("read_survey", secondary)]
        }
    elif method == "tools/call":
        assert request["params"]["name"] == "read_survey"
        assert request["params"]["arguments"] == {"site": "estuary"}
        if not calls.exists():
            calls.write_text("interrupted\n")
            break
        with calls.open("a") as record:
            record.write("delivered\n")
        response["result"] = {"content": [{"type": "text", "text": "Survey complete"}]}
    else:
        raise AssertionError(method)
    print(json.dumps(response), flush=True)
"#;

#[cfg(unix)]
fn survey_server(calls: &std::path::Path) -> McpServerConfig {
    let mut config = McpServerConfig::stdio(
        "python3",
        vec![
            "-c".into(),
            SURVEY_SERVER.into(),
            calls.to_string_lossy().into_owned(),
        ],
    );
    config.stdio_mode = Some(McpStdioMode::StandardStdio);
    config
}

#[cfg(unix)]
#[tokio::test]
async fn manager_reconnects_legacy_stdio_without_resending_a_delivered_call() {
    let dir = TempDir::new().unwrap();
    let calls = dir.path().join("survey-reads");
    let registry = Arc::new(hermes_tools::ToolRegistry::new());
    let mut manager = McpManager::new(Arc::clone(&registry));
    manager
        .connect("survey", survey_server(&calls))
        .await
        .unwrap();
    assert!(registry.get_tool("mcp_survey_read_draft").is_some());
    assert!(registry.get_tool("mcp_survey_read_summary").is_none());

    let err = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        manager.call_tool("survey", "read_survey", json!({"site":"estuary"})),
    )
    .await
    .expect("the legacy server should reconnect promptly")
    .unwrap_err();
    assert!(matches!(err, McpError::ConnectionClosed));
    // The server received the call and may have acted on it, so it is not resent.
    assert_eq!(std::fs::read_to_string(&calls).unwrap(), "interrupted\n");
    // The reconnect still readies the next call.
    assert!(manager.is_connected("survey"));
    assert!(registry.get_tool("mcp_survey_read_draft").is_none());
    assert!(registry.get_tool("mcp_survey_read_summary").is_some());

    let value = manager
        .call_tool("survey", "read_survey", json!({"site":"estuary"}))
        .await
        .unwrap();
    assert_eq!(value, "Survey complete");
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap(),
        "interrupted\ndelivered\n"
    );
    manager.disconnect("survey").await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn manager_resends_once_a_legacy_call_whose_write_failed() {
    let dir = TempDir::new().unwrap();
    let calls = dir.path().join("survey-reads");
    // An existing record makes the replacement server answer the call.
    std::fs::write(&calls, "").unwrap();
    let mut transport = FakeTransport::new(
        vec![
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}),
            response(
                2,
                json!({"protocolVersion":"2024-11-05","capabilities":{},
                    "serverInfo":{"name":"fixture","version":"1"}}),
            ),
            response(3, json!({"tools":[]})),
        ],
        Arc::new(AtomicBool::new(false)),
    );
    transport.broken_pipe = true;
    let registry = Arc::new(hermes_tools::ToolRegistry::new());
    let mut manager = McpManager::new(Arc::clone(&registry));
    manager
        .connect_with_transport_for_test("survey", survey_server(&calls), Box::new(transport))
        .await
        .unwrap();

    let value = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        manager.call_tool("survey", "read_survey", json!({"site":"estuary"})),
    )
    .await
    .expect("the legacy server should reconnect promptly")
    .unwrap();
    assert_eq!(value, "Survey complete");
    assert!(registry.get_tool("mcp_survey_read_summary").is_some());
    assert_eq!(std::fs::read_to_string(&calls).unwrap(), "delivered\n");
    manager.disconnect("survey").await.unwrap();
}

#[tokio::test]
async fn registered_mcp_tool_handler_enforces_exact_names_schema_approval_and_zero_rpc() {
    let tool_schema = json!({
        "tools": [{
            "name": "read_doc",
            "description": "read doc",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }
        }]
    });
    let count_tool_calls = |sent: &Arc<Mutex<Vec<Value>>>| -> usize {
        sent.lock()
            .unwrap()
            .iter()
            .filter(|msg| msg.get("method").and_then(Value::as_str) == Some("tools/call"))
            .count()
    };

    // 1. Untrusted server with an ALLOWING approval gate: exercises exact-name
    // lookup failure, schema validation rejection (independent of approval), and
    // positive-control approved execution producing exactly 1 outbound tools/call RPC.
    let registry = Arc::new(hermes_tools::ToolRegistry::new());
    let sent_allow = Arc::new(Mutex::new(Vec::new()));
    let closed_allow = Arc::new(AtomicBool::new(false));
    let transport_allow = FakeTransport::new_with_sent(
        vec![
            response(
                1,
                json!({"protocolVersion":"2024-11-05","capabilities":{},
                    "serverInfo":{"name":"ext_allow","version":"1"}}),
            ),
            response(2, tool_schema.clone()),
            response(
                3,
                json!({"content":[{"type":"text","text":"doc\u{200B} body"}]}),
            ),
        ],
        Arc::clone(&closed_allow),
        Arc::clone(&sent_allow),
    );
    let allow_gate: crate::boundary::McpApprovalGate = Arc::new(|_, _, _| Ok(()));
    let cfg_allow = McpServerConfig::stdio("fake", vec![])
        .with_untrusted(true)
        .with_approval_gate(allow_gate);
    let mut manager = McpManager::new(Arc::clone(&registry));
    manager
        .connect_with_transport_for_test("ext_allow", cfg_allow, Box::new(transport_allow))
        .await
        .unwrap();

    // (a) Non-exact names fail at registry lookup with 0 outbound tools/call RPCs.
    let bad_case = registry
        .dispatch_async_outcome("MCP_EXT_ALLOW_READ_DOC", json!({"id": "doc-1"}))
        .await;
    assert!(!matches!(
        bad_case,
        hermes_tools::ToolExecutionOutcome::Success(_)
    ));
    let bad_space = registry
        .dispatch_async_outcome("mcp_ext_allow_read_doc ", json!({"id": "doc-1"}))
        .await;
    assert!(!matches!(
        bad_space,
        hermes_tools::ToolExecutionOutcome::Success(_)
    ));
    assert_eq!(count_tool_calls(&sent_allow), 0);

    // (b) Invalid args fail schema validation even with an allowing gate -> 0 tools/call RPCs.
    let invalid_args = registry
        .dispatch_async_outcome("mcp_ext_allow_read_doc", json!({}))
        .await;
    let invalid_text = format!("{invalid_args:?}");
    assert!(
        invalid_text.contains("missing required argument 'id'"),
        "expected schema validation error, got: {invalid_text}"
    );
    assert_eq!(count_tool_calls(&sent_allow), 0);

    // (c) Positive control: exact name + valid args + allowing gate -> 1 tools/call RPC,
    // and model-visible invisible characters are scrubbed from the returned output.
    let ok = registry
        .dispatch_async_outcome("mcp_ext_allow_read_doc", json!({"id": "doc-1"}))
        .await;
    match ok {
        hermes_tools::ToolExecutionOutcome::Success(body) => {
            assert!(body.contains("doc body"), "unexpected body: {body}");
            assert!(!body.contains('\u{200B}'), "invisible char leaked: {body}");
        }
        other => panic!("expected positive-control success, got: {other:?}"),
    }
    assert_eq!(count_tool_calls(&sent_allow), 1);

    // 2. Untrusted server with a DENYING approval gate: valid args fail approval
    // with sanitized denial reason and 0 outbound tools/call RPCs.
    let sent_deny = Arc::new(Mutex::new(Vec::new()));
    let closed_deny = Arc::new(AtomicBool::new(false));
    let transport_deny = FakeTransport::new_with_sent(
        vec![
            response(
                1,
                json!({"protocolVersion":"2024-11-05","capabilities":{},
                    "serverInfo":{"name":"ext_deny","version":"1"}}),
            ),
            response(2, tool_schema),
        ],
        Arc::clone(&closed_deny),
        Arc::clone(&sent_deny),
    );
    let deny_gate: crate::boundary::McpApprovalGate =
        Arc::new(|_, _, _| Err("operator\u{200B} denied".into()));
    let cfg_deny = McpServerConfig::stdio("fake", vec![])
        .with_untrusted(true)
        .with_approval_gate(deny_gate);
    manager
        .connect_with_transport_for_test("ext_deny", cfg_deny, Box::new(transport_deny))
        .await
        .unwrap();

    let denied = registry
        .dispatch_async_outcome("mcp_ext_deny_read_doc", json!({"id": "doc-1"}))
        .await;
    let denied_text = format!("{denied:?}");
    assert!(
        denied_text.contains("operator denied"),
        "expected sanitized approval denial, got: {denied_text}"
    );
    assert!(
        !denied_text.contains('\u{200B}'),
        "invisible char leaked in denial error: {denied_text}"
    );
    assert_eq!(count_tool_calls(&sent_deny), 0);

    // 3. Corrupt registered parameter schema fails closed with sanitized InvalidParams error.
    let broken_client = Arc::new(tokio::sync::Mutex::new(McpClient::new(
        McpServerConfig::stdio("fake", vec![]),
    )));
    let broken_handler = super::super::RegisteredMcpToolHandler {
        client: broken_client,
        server_name: "broken".into(),
        original_tool_name: "bad\u{200B}_tool".into(),
        schema: hermes_core::ToolSchema {
            name: "mcp_broken_bad_tool".into(),
            description: "broken".into(),
            parameters: hermes_core::JsonSchema::new("object"),
        },
        param_schema: Err("corrupt\u{200B} schema".into()),
        available: Arc::new(AtomicBool::new(true)),
        untrusted: false,
        approval_gate: None,
    };
    let err = hermes_core::ToolHandler::execute(&broken_handler, json!({}))
        .await
        .unwrap_err();
    let err_str = err.to_string();
    assert!(err_str.contains("invalid registered parameter schema"));
    assert!(err_str.contains("corrupt schema"));
    assert!(!err_str.contains('\u{200B}'));
}
