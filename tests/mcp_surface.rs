//! End-to-end tests of the MCP surface.
//!
//! A real MCP client talks to a real `AgentMcpServer` over an in-memory duplex
//! pipe, backed by `MockBackend`. This exercises tool registration, argument
//! schemas, resource listing and reads, and the error channel — the parts a
//! unit test on the handler methods would skip.

// Only part of the module tree is exercised by any one test binary, so the
// unused remainder would otherwise warn.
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
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams};
use rmcp::service::{RunningService, ServiceExt};
use serde_json::{Map, Value, json};

/// Stand up server and client on a duplex pipe and hand back the client.
async fn connect() -> RunningService<rmcp::RoleClient, ()> {
    let backend: Arc<dyn AgentBackend> = Arc::new(MockBackend::new());
    let server = AgentMcpServer::new(backend);

    let (server_transport, client_transport) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        if let Ok(running) = server.serve(server_transport).await {
            let _ = running.waiting().await;
        }
    });

    ().serve(client_transport).await.expect("client connects")
}

fn args(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .expect("arguments must be an object")
        .clone()
}

/// Pull the first text block out of a tool result.
fn text_of(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

#[tokio::test]
async fn advertises_the_four_tools_with_usable_schemas() {
    let client = connect().await;
    let tools = client.peer().list_tools(None).await.expect("list_tools");

    let mut names: Vec<&str> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["ask_agent", "end_session", "send_message", "start_session"]
    );

    // Every tool needs a description — it is the only thing a calling agent has
    // to decide whether to reach for it.
    for tool in &tools.tools {
        let description = tool.description.as_deref().unwrap_or("");
        assert!(
            description.len() > 30,
            "tool {} needs a real description, got {description:?}",
            tool.name
        );
    }

    let send = tools
        .tools
        .iter()
        .find(|t| t.name == "send_message")
        .expect("send_message is advertised");
    let schema = serde_json::to_value(&send.input_schema).unwrap();
    let required = schema["required"]
        .as_array()
        .expect("schema has required[]");
    assert!(required.iter().any(|v| v == "session_id"));
    assert!(required.iter().any(|v| v == "message"));
}

#[tokio::test]
async fn identifies_itself_as_agentmcp_not_as_the_sdk() {
    let client = connect().await;
    let info = client.peer_info().expect("server info after initialize");

    let server_info = info.server_info.as_ref().expect("serverInfo is present");
    assert_eq!(
        server_info.name, "agentmcp",
        "clients list servers by this name; reporting the SDK's name is a bug"
    );
    assert!(
        info.instructions
            .as_deref()
            .is_some_and(|i| i.contains("start_session")),
        "instructions should tell a calling agent how to use the session tools"
    );
}

#[tokio::test]
async fn ask_agent_returns_the_agents_answer() {
    let client = connect().await;

    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("ask_agent")
                .with_arguments(args(json!({"task": "what is 2+2?"}))),
        )
        .await
        .expect("ask_agent call");

    assert_ne!(result.is_error, Some(true), "should succeed");
    assert!(text_of(&result).contains("what is 2+2?"));
}

#[tokio::test]
async fn a_session_carries_context_across_turns() {
    let client = connect().await;

    let started = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("start_session")
                .with_arguments(args(json!({"title": "demo", "system": "be brief"}))),
        )
        .await
        .expect("start_session call");
    let session_id = text_of(&started);
    assert!(!session_id.is_empty(), "start_session must return an id");

    let first = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("send_message")
                .with_arguments(args(json!({"session_id": session_id, "message": "hello"}))),
        )
        .await
        .expect("first turn");
    assert!(text_of(&first).contains("turn 1"));
    assert!(
        text_of(&first).contains("be brief"),
        "the session system prompt should apply to every turn"
    );

    let second = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("send_message")
                .with_arguments(args(json!({"session_id": session_id, "message": "again"}))),
        )
        .await
        .expect("second turn");
    assert!(
        text_of(&second).contains("turn 2"),
        "the agent should remember the session across calls"
    );

    // The transcript resource shows both turns.
    let transcript = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(format!(
            "agent://session/{session_id}"
        )))
        .await
        .expect("read transcript");

    let body = match transcript
        .contents
        .first()
        .expect("transcript has contents")
    {
        rmcp::model::ResourceContents::TextResourceContents { text, .. } => text.clone(),
        other => panic!("expected text contents, got {other:?}"),
    };
    let messages: Value = serde_json::from_str(&body).expect("transcript is JSON");
    assert_eq!(messages.as_array().expect("array").len(), 4);

    client
        .peer()
        .call_tool(
            CallToolRequestParams::new("end_session")
                .with_arguments(args(json!({"session_id": session_id}))),
        )
        .await
        .expect("end_session call");
}

#[tokio::test]
async fn open_sessions_are_listed_as_resources() {
    let client = connect().await;

    let started = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("start_session")
                .with_arguments(args(json!({"title": "listed"}))),
        )
        .await
        .expect("start_session call");
    let session_id = text_of(&started);

    let resources = client
        .peer()
        .list_resources(None)
        .await
        .expect("list_resources");
    let uris: Vec<&str> = resources.resources.iter().map(|r| r.uri.as_str()).collect();

    assert!(uris.contains(&"agent://sessions"));
    assert!(
        uris.iter()
            .any(|u| *u == format!("agent://session/{session_id}")),
        "the open session should appear in the resource list, got {uris:?}"
    );
}

#[tokio::test]
async fn sending_to_an_unknown_session_is_a_tool_error_not_a_dropped_connection() {
    let client = connect().await;

    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("send_message")
                .with_arguments(args(json!({"session_id": "ghost", "message": "hi"}))),
        )
        .await
        .expect("the call itself must succeed at the protocol level");

    assert_eq!(
        result.is_error,
        Some(true),
        "it should be flagged as an error"
    );
    assert!(text_of(&result).contains("ghost"));

    // The connection must still be usable — that is the whole point of putting
    // backend failures on the tool-error channel.
    let tools = client.peer().list_tools(None).await;
    assert!(tools.is_ok(), "connection survives a failed tool call");
}

#[tokio::test]
async fn reading_an_unknown_resource_is_rejected() {
    let client = connect().await;

    let result = client
        .peer()
        .read_resource(ReadResourceRequestParams::new("agent://nope"))
        .await;

    assert!(
        result.is_err(),
        "unknown resource URIs must not silently succeed"
    );
}
