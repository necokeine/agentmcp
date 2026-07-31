//! In-memory `AgentBackend` with no upstream service.
//!
//! Two jobs. It is the fixture the MCP layer is tested against, and it backs
//! `agentmcp --mock`, so the demo is runnable without first standing up a
//! Hermes gateway. Replies are deterministic: same input, same output, so tests
//! can assert on exact strings.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;

use super::{
    AgentBackend, AskRequest, Health, Message, Reply, SessionId, SessionInfo, SessionOpts, Usage,
};
use crate::error::{AgentError, Result};

#[derive(Default)]
struct MockSession {
    title: Option<String>,
    system: Option<String>,
    messages: Vec<Message>,
}

#[derive(Default)]
pub struct MockBackend {
    sessions: Mutex<HashMap<String, MockSession>>,
    next_id: Mutex<u64>,
}

impl MockBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn mint_id(&self) -> String {
        let mut n = self.next_id.lock().expect("next_id mutex poisoned");
        *n += 1;
        format!("mock-session-{n}")
    }
}

/// The stand-in for a model. Deterministic, and echoes enough of the input that
/// a human driving the demo can see their message made the round trip.
fn canned_reply(input: &str, turn: usize) -> String {
    format!("[mock agent, turn {turn}] I received: {input}")
}

#[async_trait]
impl AgentBackend for MockBackend {
    fn describe(&self) -> String {
        "mock agent (in-process, no upstream service)".to_string()
    }

    async fn health(&self) -> Result<Health> {
        Ok(Health {
            reachable: true,
            model: Some("mock".to_string()),
            detail: "mock backend is always healthy".to_string(),
        })
    }

    async fn ask(&self, req: AskRequest) -> Result<Reply> {
        Ok(Reply {
            text: canned_reply(&req.task, 1),
            usage: Some(Usage {
                input_tokens: req.task.len() as u64,
                output_tokens: 16,
            }),
        })
    }

    async fn start_session(&self, opts: SessionOpts) -> Result<SessionId> {
        let id = self.mint_id();
        self.sessions
            .lock()
            .expect("sessions mutex poisoned")
            .insert(
                id.clone(),
                MockSession {
                    title: opts.title,
                    system: opts.system,
                    messages: Vec::new(),
                },
            );
        Ok(SessionId(id))
    }

    async fn send(&self, id: &SessionId, message: &str) -> Result<Reply> {
        let mut sessions = self.sessions.lock().expect("sessions mutex poisoned");
        let session = sessions
            .get_mut(&id.0)
            .ok_or_else(|| AgentError::NotFound {
                kind: "session",
                id: id.0.clone(),
            })?;

        session.messages.push(Message {
            role: "user".to_string(),
            content: message.to_string(),
        });

        // Turn number counts assistant replies, so the first reply is turn 1.
        let turn = session
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .count()
            + 1;
        let mut text = canned_reply(message, turn);
        if let Some(system) = &session.system {
            text.push_str(&format!(" (system: {system})"));
        }

        session.messages.push(Message {
            role: "assistant".to_string(),
            content: text.clone(),
        });

        Ok(Reply {
            text,
            usage: Some(Usage {
                input_tokens: message.len() as u64,
                output_tokens: 16,
            }),
        })
    }

    async fn end_session(&self, id: &SessionId) -> Result<()> {
        // Idempotent: deleting an absent session is the state the caller wanted.
        self.sessions
            .lock()
            .expect("sessions mutex poisoned")
            .remove(&id.0);
        Ok(())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let sessions = self.sessions.lock().expect("sessions mutex poisoned");
        let mut out: Vec<SessionInfo> = sessions
            .iter()
            .map(|(id, s)| SessionInfo {
                id: id.clone(),
                title: s.title.clone(),
                created_at: None,
                message_count: Some(s.messages.len() as u64),
            })
            .collect();

        // HashMap iteration order is unspecified; sort so tests and the
        // `agent://sessions` resource are stable across calls.
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    async fn transcript(&self, id: &SessionId) -> Result<Vec<Message>> {
        let sessions = self.sessions.lock().expect("sessions mutex poisoned");
        sessions
            .get(&id.0)
            .map(|s| s.messages.clone())
            .ok_or_else(|| AgentError::NotFound {
                kind: "session",
                id: id.0.clone(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_round_trip() {
        let backend = MockBackend::new();
        let id = backend
            .start_session(SessionOpts {
                title: Some("demo".into()),
                system: None,
            })
            .await
            .unwrap();

        backend.send(&id, "hello").await.unwrap();
        backend.send(&id, "again").await.unwrap();

        let transcript = backend.transcript(&id).await.unwrap();
        assert_eq!(transcript.len(), 4, "two turns = two user + two assistant");
        assert_eq!(transcript[0].content, "hello");
        assert_eq!(
            transcript[3].content,
            "[mock agent, turn 2] I received: again"
        );
    }

    #[tokio::test]
    async fn send_to_unknown_session_is_not_found() {
        let backend = MockBackend::new();
        let err = backend
            .send(&SessionId("nope".into()), "hi")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            AgentError::NotFound {
                kind: "session",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn end_session_is_idempotent() {
        let backend = MockBackend::new();
        let id = backend.start_session(SessionOpts::default()).await.unwrap();
        backend.end_session(&id).await.unwrap();
        backend.end_session(&id).await.unwrap();
        assert!(backend.list_sessions().await.unwrap().is_empty());
    }
}
