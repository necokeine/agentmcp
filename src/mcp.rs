//! The MCP surface: four tools and two resources, all delegating to
//! `AgentBackend`. Nothing here knows what a Hermes is.

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData as McpError, Implementation, ListResourcesResult,
    PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ServerCapabilities, ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::backend::{AgentBackend, AskRequest, Reply, SessionId, SessionOpts};
use crate::error::AgentError;

const SESSIONS_URI: &str = "agent://sessions";
const SESSION_URI_PREFIX: &str = "agent://session/";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AskArgs {
    /// The task or question to put to the agent.
    pub task: String,
    /// Extra instructions for this call, layered on top of the agent's own
    /// system prompt rather than replacing it.
    #[serde(default)]
    pub system: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StartSessionArgs {
    /// Instructions that apply to every turn of this session.
    #[serde(default)]
    pub system: Option<String>,
    /// Human-readable label, for your own bookkeeping.
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendMessageArgs {
    /// Session id returned by `start_session`.
    pub session_id: String,
    /// Message to send to the agent.
    pub message: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EndSessionArgs {
    /// Session id returned by `start_session`.
    pub session_id: String,
}

#[derive(Clone)]
pub struct AgentMcpServer {
    backend: Arc<dyn AgentBackend>,
    tool_router: ToolRouter<Self>,
}

/// Render a backend failure as a tool error rather than a protocol fault.
///
/// A tool error is scoped to the one call; a protocol fault would tear down the
/// caller's whole session over a single upstream hiccup.
fn tool_error(e: AgentError) -> CallToolResult {
    let mut text = e.user_facing();
    if e.is_retryable() {
        text.push_str("\n\n(This is retryable — the same call may succeed shortly.)");
    }
    tracing::warn!("backend error: {e}");
    CallToolResult::error(vec![ContentBlock::text(text)])
}

fn reply_to_result(reply: Reply) -> CallToolResult {
    if let Some(usage) = &reply.usage {
        tracing::info!(
            input_tokens = usage.input_tokens,
            output_tokens = usage.output_tokens,
            "agent replied"
        );
    }
    CallToolResult::success(vec![ContentBlock::text(reply.text)])
}

#[tool_router(router = tool_router)]
impl AgentMcpServer {
    pub fn new(backend: Arc<dyn AgentBackend>) -> Self {
        Self {
            backend,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "Ask the agent a single question and get its answer. Stateless — \
                       each call is independent and no session is created. Use this for \
                       one-off tasks; use start_session when you need follow-up turns."
    )]
    pub async fn ask_agent(&self, params: Parameters<AskArgs>) -> CallToolResult {
        let Parameters(args) = params;
        match self
            .backend
            .ask(AskRequest {
                task: args.task,
                system: args.system,
            })
            .await
        {
            Ok(reply) => reply_to_result(reply),
            Err(e) => tool_error(e),
        }
    }

    #[tool(
        description = "Open a conversation with the agent. Returns a session_id to pass to \
                       send_message. The agent remembers everything within a session, so \
                       later turns can refer back to earlier ones."
    )]
    pub async fn start_session(&self, params: Parameters<StartSessionArgs>) -> CallToolResult {
        let Parameters(args) = params;
        match self
            .backend
            .start_session(SessionOpts {
                system: args.system,
                title: args.title,
            })
            .await
        {
            Ok(id) => CallToolResult::success(vec![ContentBlock::text(id.0)]),
            Err(e) => tool_error(e),
        }
    }

    #[tool(
        description = "Send a message to an open session and get the agent's reply. The full \
                       transcript is readable at the agent://session/{session_id} resource."
    )]
    pub async fn send_message(&self, params: Parameters<SendMessageArgs>) -> CallToolResult {
        let Parameters(args) = params;
        let id = SessionId(args.session_id);
        match self.backend.send(&id, &args.message).await {
            Ok(reply) => reply_to_result(reply),
            Err(e) => tool_error(e),
        }
    }

    #[tool(
        description = "Close a session and release its resources. Safe to call more than once \
                       — closing an already-closed session succeeds."
    )]
    pub async fn end_session(&self, params: Parameters<EndSessionArgs>) -> CallToolResult {
        let Parameters(args) = params;
        let id = SessionId(args.session_id);
        match self.backend.end_session(&id).await {
            Ok(()) => CallToolResult::success(vec![ContentBlock::text(format!("closed {id}"))]),
            Err(e) => tool_error(e),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AgentMcpServer {
    fn get_info(&self) -> ServerInfo {
        // ServerInfo is #[non_exhaustive]; build from Default and assign.
        let mut info = ServerInfo::default();
        info.protocol_version = ProtocolVersion::LATEST;
        info.capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        // Not `Implementation::from_build_env()` — that macro-expands inside
        // rmcp, so it reports the SDK's crate name instead of ours.
        info.server_info = Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
            .with_title("Agent MCP bridge");
        info.instructions = Some(format!(
            "Bridges MCP to an external agent service ({}).\n\n\
             Use ask_agent for a single question. For anything multi-turn, call \
             start_session, then send_message with the returned session_id, then \
             end_session when you are finished. Live sessions are listed at \
             {SESSIONS_URI}, and a session's full transcript — including the agent's \
             own tool calls — is at {SESSION_URI_PREFIX}{{session_id}}.",
            self.backend.describe()
        ));
        info
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let mut resources = vec![
            Resource::new(SESSIONS_URI, "Open agent sessions")
                .with_description("Every session currently open on the agent service, as JSON.")
                .with_mime_type("application/json"),
        ];

        // Listing live sessions is a convenience, not a contract. If the
        // upstream is down, still advertise agent://sessions so the caller can
        // read it and get a real error explaining why.
        match self.backend.list_sessions().await {
            Ok(sessions) => {
                for session in sessions {
                    let title = session.title.clone().unwrap_or_else(|| session.id.clone());
                    resources.push(
                        Resource::new(format!("{SESSION_URI_PREFIX}{}", session.id), title)
                            .with_description("Full transcript of this agent session.")
                            .with_mime_type("application/json"),
                    );
                }
            }
            Err(e) => tracing::warn!("could not enumerate sessions for resource list: {e}"),
        }

        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri.as_str();

        let json = if uri == SESSIONS_URI {
            let sessions = self.backend.list_sessions().await.map_err(to_mcp_error)?;
            serde_json::to_string_pretty(&sessions)
        } else if let Some(id) = uri.strip_prefix(SESSION_URI_PREFIX) {
            if id.is_empty() {
                return Err(McpError::invalid_params(
                    format!("{SESSION_URI_PREFIX}{{session_id}} requires a session id"),
                    None,
                ));
            }
            let transcript = self
                .backend
                .transcript(&SessionId(id.to_string()))
                .await
                .map_err(to_mcp_error)?;
            serde_json::to_string_pretty(&transcript)
        } else {
            return Err(McpError::resource_not_found(
                format!(
                    "unknown resource {uri}; this server serves {SESSIONS_URI} and \
                     {SESSION_URI_PREFIX}{{session_id}}"
                ),
                None,
            ));
        }
        .map_err(|e| {
            McpError::internal_error(format!("could not serialize response: {e}"), None)
        })?;

        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(json, uri).with_mime_type("application/json"),
        ])
        .into())
    }
}

/// Resource reads have no `isError` channel, so backend failures do have to
/// become protocol errors here — unlike tool calls, which carry their own.
fn to_mcp_error(e: AgentError) -> McpError {
    match e {
        AgentError::NotFound { kind, ref id } => {
            McpError::resource_not_found(format!("no such {kind}: {id}"), None)
        }
        other => McpError::internal_error(other.user_facing(), None),
    }
}
