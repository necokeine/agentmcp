//! The seam between MCP and whatever actually runs the agent.
//!
//! Everything above this trait — tools, resources, transports — is written
//! against these types and knows nothing about Hermes. Swapping in a different
//! agent service means writing one more `impl AgentBackend` and nothing else.

pub mod hermes;
pub mod mock;

use crate::error::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Opaque handle to a conversation held by the upstream service.
///
/// Deliberately not a UUID or an integer: the backend chooses the format, and
/// nothing above this layer is allowed to care.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for SessionId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

/// A single stateless question. No session is created.
#[derive(Debug, Clone)]
pub struct AskRequest {
    pub task: String,
    /// Layered on top of the agent's own system prompt, not a replacement for it.
    pub system: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionOpts {
    pub system: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub text: String,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_count: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Health {
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub detail: String,
}

#[async_trait]
pub trait AgentBackend: Send + Sync {
    /// Human-readable name of the upstream, for logs and `get_info`.
    fn describe(&self) -> String;

    /// Cheap liveness probe. Called once at startup so a misconfigured service
    /// is reported at boot rather than on the caller's first tool call.
    async fn health(&self) -> Result<Health>;

    /// One-shot: ask, answer, forget.
    async fn ask(&self, req: AskRequest) -> Result<Reply>;

    async fn start_session(&self, opts: SessionOpts) -> Result<SessionId>;
    async fn send(&self, id: &SessionId, message: &str) -> Result<Reply>;
    async fn end_session(&self, id: &SessionId) -> Result<()>;

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>>;
    async fn transcript(&self, id: &SessionId) -> Result<Vec<Message>>;
}
