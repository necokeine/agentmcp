//! Proves the HTTP transport actually serves MCP.
//!
//! `tests/mcp_surface.rs` drives the server over an in-memory pipe, which
//! exercises the tools but bypasses HTTP entirely. This test binds a real
//! socket and connects a real MCP client over it, so a transport-wiring
//! mistake — wrong nest path, wrong session manager, a handler that only
//! works on stdio — fails here rather than in someone's editor.

#[allow(dead_code)]
#[path = "../src/error.rs"]
mod error;

#[allow(dead_code)]
#[path = "../src/backend/mod.rs"]
mod backend;

#[allow(dead_code)]
#[path = "../src/mcp.rs"]
mod mcp;

use std::sync::Arc;

use backend::{AgentBackend, mock::MockBackend};
use mcp::AgentMcpServer;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_server::{
    StreamableHttpService, session::local::LocalSessionManager,
};
use serde_json::json;

/// Bind an ephemeral port, serve MCP on it, and return the URL.
async fn spawn_http_server() -> String {
    let backend: Arc<dyn AgentBackend> = Arc::new(MockBackend::new());

    let service = StreamableHttpService::new(
        move || Ok(AgentMcpServer::new(backend.clone())),
        Arc::new(LocalSessionManager::default()),
        Default::default(),
    );

    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("listener has an address");

    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    format!("http://{addr}/mcp")
}

#[tokio::test]
async fn a_real_client_can_drive_a_session_over_http() {
    let url = spawn_http_server().await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(url))
            .await
            .expect("client connects over HTTP");

    let info = client.peer_info().expect("server info after initialize");
    assert_eq!(
        info.server_info.as_ref().expect("serverInfo").name,
        "agentmcp"
    );

    let tools = client.peer().list_tools(None).await.expect("list_tools");
    assert_eq!(tools.tools.len(), 4, "same tool set as on stdio");

    let started = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("start_session").with_arguments(
                json!({"title": "over-http"})
                    .as_object()
                    .expect("object")
                    .clone(),
            ),
        )
        .await
        .expect("start_session over HTTP");

    let session_id = started
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .expect("start_session returns an id");

    let reply = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("send_message").with_arguments(
                json!({"session_id": session_id, "message": "hello over http"})
                    .as_object()
                    .expect("object")
                    .clone(),
            ),
        )
        .await
        .expect("send_message over HTTP");

    let text = reply
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();

    assert!(
        text.contains("hello over http"),
        "the agent's reply should come back over HTTP, got {text:?}"
    );
}
