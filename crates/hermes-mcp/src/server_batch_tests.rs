//! Exact byte-budget boundary regression tests for `McpServer::answer_batch`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_tools::ToolRegistry;
use serde_json::{json, Value};

use crate::{McpError, McpServer, McpTransport, ResourceInfo};

struct BatchProbeTransport {
    inbound: VecDeque<Value>,
    outbound: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl McpTransport for BatchProbeTransport {
    async fn start(&mut self) -> Result<(), McpError> {
        Ok(())
    }

    async fn send(&mut self, message: Value) -> Result<(), McpError> {
        self.outbound.lock().expect("outbound lock").push(message);
        Ok(())
    }

    async fn receive(&mut self) -> Result<Value, McpError> {
        self.inbound.pop_front().ok_or(McpError::ConnectionClosed)
    }

    async fn close(&mut self) -> Result<(), McpError> {
        Ok(())
    }
}

fn read_req(id: i64, uri: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "resources/read",
        "params": { "uri": uri },
    })
}

fn set_text(server: &mut McpServer, uri: &str, text: String) {
    server.set_resource_contents(
        uri,
        vec![json!({ "uri": uri, "mimeType": "text/plain", "text": text })],
    );
}

async fn send_batches(server: &McpServer, batches: Vec<Value>) -> Vec<Value> {
    let outbound = Arc::new(Mutex::new(Vec::new()));
    let transport = BatchProbeTransport {
        inbound: VecDeque::from(batches),
        outbound: Arc::clone(&outbound),
    };
    server
        .start(Box::new(transport))
        .await
        .expect("server batch run");
    let guard = outbound.lock().expect("outbound lock");
    guard.clone()
}

fn seed_resources(server: &mut McpServer, limit: usize) {
    for uri in ["mem://r1", "mem://fit", "mem://over", "mem://huge"] {
        server.add_resource_text(
            ResourceInfo {
                uri: uri.to_string(),
                name: uri.to_string(),
                description: None,
                mime_type: Some("text/plain".to_string()),
            },
            "",
        );
    }
    set_text(server, "mem://huge", "x".repeat(limit));
}

async fn build_boundary_server(limit: usize) -> McpServer {
    let mut server = McpServer::new(Arc::new(ToolRegistry::new()));
    seed_resources(&mut server, limit);

    let probes = send_batches(
        &server,
        vec![
            json!([
                read_req(1, "mem://r1"),
                read_req(2, "mem://fit"),
                read_req(2, "mem://over"),
            ]),
            json!([read_req(1, "mem://huge")]),
        ],
    )
    .await;
    let empty_r1 = probes[0][0].to_string().len();
    let empty_fit = probes[0][1].to_string().len();
    let empty_over = probes[0][2].to_string().len();
    let omitted_len = probes[1][0].to_string().len();

    let slack = 500;
    let reserved_two = 1 + (omitted_len + 1) * 2;
    let available_first = limit - reserved_two + omitted_len;
    let available_second = slack + omitted_len;
    set_text(
        &mut server,
        "mem://r1",
        "a".repeat(available_first - slack - empty_r1),
    );
    set_text(
        &mut server,
        "mem://fit",
        "b".repeat(available_second - empty_fit),
    );
    set_text(
        &mut server,
        "mem://over",
        "c".repeat(available_second + 1 - empty_over),
    );
    server
}

#[tokio::test]
async fn batch_budget_tracks_remaining_bytes_and_accepts_exact_fit_reply() {
    let limit = crate::transport::max_message_bytes_from_env();
    let server = build_boundary_server(limit).await;
    let replies = send_batches(
        &server,
        vec![
            json!([read_req(1, "mem://r1"), read_req(2, "mem://fit")]),
            json!([read_req(1, "mem://r1"), read_req(2, "mem://over")]),
        ],
    )
    .await;
    assert!(replies[0][0].get("result").is_some());
    assert!(replies[0][1].get("result").is_some());
    assert_eq!(replies[0].to_string().len(), limit);
    assert!(replies[1][0].get("result").is_some());
    assert_eq!(replies[1][1]["error"]["code"], -32000);
}
