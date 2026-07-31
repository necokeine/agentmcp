//! `AgentBackend` over the Hermes-Agent HTTP API.
//!
//! Endpoints used (docs: <https://hermes-agent.nousresearch.com/docs/user-guide/features/api-server>):
//!
//! | Trait method    | Hermes call                          |
//! |-----------------|--------------------------------------|
//! | `health`        | `GET  /health`                       |
//! | `ask`           | `POST /v1/chat/completions`          |
//! | `start_session` | `POST /api/sessions`                 |
//! | `send`          | `POST /api/sessions/{id}/chat`       |
//! | `end_session`   | `DELETE /api/sessions/{id}`          |
//! | `list_sessions` | `GET  /api/sessions`                 |
//! | `transcript`    | `GET  /api/sessions/{id}/messages`   |
//!
//! We deliberately use the Hermes-native Sessions API rather than holding
//! conversation history ourselves: Hermes already persists transcripts, so
//! duplicating them here would mean two sources of truth for the same data.
//!
//! ## Where we are guessing
//!
//! `/v1/chat/completions` is OpenAI-shaped and fully specified, so parsing it is
//! exact. The `/api/sessions/*` responses are documented by example rather than
//! by schema, so field names below are inferred. Everything inferred goes
//! through the tolerant extractors at the bottom of this file, which accept
//! several plausible spellings and fail with a message naming the keys they did
//! see — so a drift shows up as a clear error, not a silent empty string.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};

use super::{
    AgentBackend, AskRequest, Health, Message, Reply, SessionId, SessionInfo, SessionOpts, Usage,
};
use crate::error::{AgentError, Result, from_reqwest, from_status};

/// Everything `HermesBackend` needs to reach a gateway.
///
/// Defined here rather than in `config` so the backend does not depend on the
/// CLI layer — config knows about backends, not the other way round.
#[derive(Debug, Clone)]
pub struct HermesSettings {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub timeout_secs: u64,
    pub connect_timeout_secs: u64,
    /// Sent on every request, including the health probe.
    pub headers: BTreeMap<String, String>,
}

impl Default for HermesSettings {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8642".to_string(),
            api_key: String::new(),
            model: "hermes-agent".to_string(),
            timeout_secs: 300,
            connect_timeout_secs: 10,
            headers: BTreeMap::new(),
        }
    }
}

pub struct HermesBackend {
    http: Client,
    base_url: String,
    api_key: String,
    model: String,
    timeout_secs: u64,
    /// Per-session system prompt.
    ///
    /// The Sessions API has no field to attach a system prompt at creation, so
    /// we hold it here and replay it as `instructions` on every turn. This is
    /// the one piece of state we keep, and it is deliberately not conversation
    /// state — losing it on restart costs a system prompt, not a transcript.
    system_prompts: Mutex<HashMap<String, String>>,
}

impl HermesBackend {
    pub fn new(settings: &HermesSettings) -> Result<Self> {
        // Static headers go on the client so every request carries them —
        // gateways and proxies in front of a remote Hermes tend to want them on
        // the health probe too, not just on the agent calls.
        let mut headers = HeaderMap::new();
        for (name, value) in &settings.headers {
            let name =
                HeaderName::from_bytes(name.as_bytes()).map_err(|e| AgentError::Malformed {
                    detail: format!("invalid header name {name:?} in config: {e}"),
                })?;
            let value = HeaderValue::from_str(value).map_err(|e| AgentError::Malformed {
                detail: format!("invalid value for header {name:?} in config: {e}"),
            })?;
            headers.insert(name, value);
        }

        let http = Client::builder()
            .timeout(Duration::from_secs(settings.timeout_secs))
            // Separate from the turn timeout, so an unreachable host fails in
            // seconds instead of after the full agent-turn budget.
            .connect_timeout(Duration::from_secs(settings.connect_timeout_secs))
            .default_headers(headers)
            .build()
            .map_err(|e| AgentError::Malformed {
                detail: format!("could not build HTTP client: {e}"),
            })?;

        Ok(Self {
            http,
            base_url: settings.base_url.trim_end_matches('/').to_string(),
            api_key: settings.api_key.clone(),
            model: settings.model.clone(),
            timeout_secs: settings.timeout_secs,
            system_prompts: Mutex::new(HashMap::new()),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, self.url(path))
            .bearer_auth(&self.api_key)
    }

    /// Send a request and return the parsed JSON body, mapping transport and
    /// status failures onto `AgentError` on the way through.
    async fn send_json(&self, req: RequestBuilder, url: &str) -> Result<Value> {
        let response = req
            .send()
            .await
            .map_err(|e| from_reqwest(url, self.timeout_secs, e))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| from_reqwest(url, self.timeout_secs, e))?;

        if !status.is_success() {
            return Err(from_status(status.as_u16(), truncate(&body, 500)));
        }

        // A 204 or an empty 200 is a legitimate success for DELETE.
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }

        serde_json::from_str(&body).map_err(|e| AgentError::Malformed {
            detail: format!("expected JSON from {url}, got: {e}"),
        })
    }

    fn system_prompt_for(&self, id: &SessionId) -> Option<String> {
        self.system_prompts
            .lock()
            .expect("system_prompts mutex poisoned")
            .get(&id.0)
            .cloned()
    }
}

#[async_trait]
impl AgentBackend for HermesBackend {
    fn describe(&self) -> String {
        format!("Hermes-Agent at {} (model: {})", self.base_url, self.model)
    }

    async fn health(&self) -> Result<Health> {
        // /health is unauthenticated; send the key anyway so a 401 here is a
        // clear early signal rather than a surprise on the first tool call.
        let url = self.url("/health");
        let value = self
            .send_json(self.request(Method::GET, "/health"), &url)
            .await?;

        let detail = value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("ok")
            .to_string();

        // Best-effort model discovery — a failure here is not a health failure.
        let model = match self
            .send_json(
                self.request(Method::GET, "/v1/models"),
                &self.url("/v1/models"),
            )
            .await
        {
            Ok(v) => v
                .get("data")
                .and_then(Value::as_array)
                .and_then(|models| models.first())
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string),
            Err(e) => {
                tracing::debug!("model discovery failed (non-fatal): {e}");
                None
            }
        };

        Ok(Health {
            reachable: true,
            model,
            detail,
        })
    }

    async fn ask(&self, req: AskRequest) -> Result<Reply> {
        let mut messages = Vec::new();
        if let Some(system) = req.system {
            messages.push(json!({ "role": "system", "content": system }));
        }
        messages.push(json!({ "role": "user", "content": req.task }));

        let url = self.url("/v1/chat/completions");
        let value = self
            .send_json(
                self.request(Method::POST, "/v1/chat/completions")
                    .json(&json!({
                        "model": self.model,
                        "messages": messages,
                        "stream": false,
                    })),
                &url,
            )
            .await?;

        // OpenAI shape — specified, so parse it exactly.
        let text = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| AgentError::Malformed {
                detail: format!(
                    "no choices[0].message.content in chat completion response; top-level keys: {}",
                    keys_of(&value)
                ),
            })?
            .to_string();

        Ok(Reply {
            text,
            usage: parse_usage(value.get("usage")),
        })
    }

    async fn start_session(&self, opts: SessionOpts) -> Result<SessionId> {
        let mut body = json!({});
        if let Some(title) = &opts.title {
            body["title"] = json!(title);
        }

        let url = self.url("/api/sessions");
        let value = self
            .send_json(
                self.request(Method::POST, "/api/sessions").json(&body),
                &url,
            )
            .await?;

        let id = extract_session_id(&value)?;

        if let Some(system) = opts.system {
            self.system_prompts
                .lock()
                .expect("system_prompts mutex poisoned")
                .insert(id.clone(), system);
        }

        Ok(SessionId(id))
    }

    async fn send(&self, id: &SessionId, message: &str) -> Result<Reply> {
        let mut body = json!({ "input": message });
        if let Some(system) = self.system_prompt_for(id) {
            body["instructions"] = json!(system);
        }

        let path = format!("/api/sessions/{id}/chat");
        let url = self.url(&path);
        let value = match self
            .send_json(self.request(Method::POST, &path).json(&body), &url)
            .await
        {
            Err(AgentError::Upstream { status, .. }) if status == StatusCode::NOT_FOUND => {
                return Err(AgentError::NotFound {
                    kind: "session",
                    id: id.0.clone(),
                });
            }
            other => other?,
        };

        Ok(Reply {
            text: extract_reply_text(&value)?,
            usage: parse_usage(value.get("usage")),
        })
    }

    async fn end_session(&self, id: &SessionId) -> Result<()> {
        let path = format!("/api/sessions/{id}");
        let url = self.url(&path);

        match self
            .send_json(self.request(Method::DELETE, &path), &url)
            .await
        {
            Ok(_) => {}
            // Already gone is the outcome the caller wanted.
            Err(AgentError::Upstream { status, .. }) if status == StatusCode::NOT_FOUND => {}
            Err(e) => return Err(e),
        }

        self.system_prompts
            .lock()
            .expect("system_prompts mutex poisoned")
            .remove(&id.0);

        Ok(())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let url = self.url("/api/sessions");
        let value = self
            .send_json(self.request(Method::GET, "/api/sessions"), &url)
            .await?;

        // Paginated list endpoints vary on whether items sit at the top level
        // or under a wrapper key.
        let items = value
            .as_array()
            .or_else(|| value.get("sessions").and_then(Value::as_array))
            .or_else(|| value.get("data").and_then(Value::as_array))
            .or_else(|| value.get("items").and_then(Value::as_array))
            .ok_or_else(|| AgentError::Malformed {
                detail: format!(
                    "expected a session array in /api/sessions; top-level keys: {}",
                    keys_of(&value)
                ),
            })?;

        Ok(items
            .iter()
            .filter_map(|item| {
                Some(SessionInfo {
                    id: first_str(item, &["id", "session_id"])?,
                    title: first_str(item, &["title", "name"]),
                    created_at: first_str(item, &["created_at", "createdAt"]),
                    message_count: item
                        .get("message_count")
                        .or_else(|| item.get("messageCount"))
                        .and_then(Value::as_u64),
                })
            })
            .collect())
    }

    async fn transcript(&self, id: &SessionId) -> Result<Vec<Message>> {
        let path = format!("/api/sessions/{id}/messages");
        let url = self.url(&path);
        let value = match self.send_json(self.request(Method::GET, &path), &url).await {
            Err(AgentError::Upstream { status, .. }) if status == StatusCode::NOT_FOUND => {
                return Err(AgentError::NotFound {
                    kind: "session",
                    id: id.0.clone(),
                });
            }
            other => other?,
        };

        let items = value
            .as_array()
            .or_else(|| value.get("messages").and_then(Value::as_array))
            .or_else(|| value.get("data").and_then(Value::as_array))
            .ok_or_else(|| AgentError::Malformed {
                detail: format!(
                    "expected a message array in {path}; top-level keys: {}",
                    keys_of(&value)
                ),
            })?;

        Ok(items
            .iter()
            .map(|item| Message {
                role: first_str(item, &["role"]).unwrap_or_else(|| "unknown".into()),
                content: extract_content_text(item),
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Tolerant extractors for the doc-by-example parts of the API.
//
// Each accepts the spellings Hermes plausibly uses and, on failure, reports the
// keys it actually found — so a schema drift is diagnosable from the error text
// alone, without reaching for a packet capture.
// ---------------------------------------------------------------------------

fn keys_of(value: &Value) -> String {
    match value.as_object() {
        Some(map) => {
            let names: Vec<&str> = map.keys().map(String::as_str).collect();
            if names.is_empty() {
                "(empty object)".to_string()
            } else {
                names.join(", ")
            }
        }
        None => format!("(not an object: {})", type_name_of(value)),
    }
}

fn type_name_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn first_str(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| value.get(*k).and_then(Value::as_str))
        .map(str::to_string)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}… ({} bytes total)", s.len())
}

fn extract_session_id(value: &Value) -> Result<String> {
    first_str(value, &["id", "session_id", "sessionId"])
        .or_else(|| {
            value
                .get("session")
                .and_then(|s| first_str(s, &["id", "session_id"]))
        })
        .ok_or_else(|| AgentError::Malformed {
            detail: format!(
                "no session id in POST /api/sessions response; top-level keys: {}",
                keys_of(value)
            ),
        })
}

/// Pull assistant text out of a session-chat response.
///
/// Handles the plain-string forms, and the Responses-API `output` array (where
/// the assistant message is the last `message` item and the earlier items are
/// tool calls we intentionally drop — the caller asked for an answer, not a
/// trace; the full trace is available via the `agent://session/{id}` resource).
fn extract_reply_text(value: &Value) -> Result<String> {
    if let Some(text) = first_str(value, &["output", "reply", "text", "content", "message"]) {
        return Ok(text);
    }

    // OpenAI chat-completion shape, in case this endpoint returns one.
    if let Some(text) = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    {
        return Ok(text.to_string());
    }

    // Nested: {"message": {"content": ...}} or {"output": {"text": ...}}
    for key in ["message", "output", "result", "response"] {
        if let Some(nested) = value.get(key) {
            let text = extract_content_text(nested);
            if !text.is_empty() {
                return Ok(text);
            }
        }
    }

    // Responses-API `output` array.
    if let Some(items) = value.get("output").and_then(Value::as_array) {
        let assistant_text: Vec<String> = items
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
            .map(extract_content_text)
            .filter(|t| !t.is_empty())
            .collect();

        if !assistant_text.is_empty() {
            return Ok(assistant_text.join("\n"));
        }
    }

    Err(AgentError::Malformed {
        detail: format!(
            "no assistant text in session chat response; top-level keys: {}",
            keys_of(value)
        ),
    })
}

/// Flatten a `content` field that may be a string, a list of typed parts, or a
/// wrapper object around either.
fn extract_content_text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return s.to_string();
    }

    if let Some(s) = first_str(value, &["text", "content", "output"]) {
        return s;
    }

    let parts = value
        .get("content")
        .and_then(Value::as_array)
        .or_else(|| value.as_array());

    match parts {
        Some(parts) => parts
            .iter()
            .filter_map(|p| {
                p.as_str()
                    .map(str::to_string)
                    .or_else(|| first_str(p, &["text", "output_text"]))
            })
            .collect::<Vec<_>>()
            .join(""),
        None => String::new(),
    }
}

fn parse_usage(value: Option<&Value>) -> Option<Usage> {
    let value = value?;
    let get = |names: &[&str]| -> Option<u64> {
        names
            .iter()
            .find_map(|n| value.get(*n).and_then(Value::as_u64))
    };

    Some(Usage {
        input_tokens: get(&["input_tokens", "prompt_tokens"])?,
        output_tokens: get(&["output_tokens", "completion_tokens"])?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_text_from_flat_string() {
        let v = json!({ "output": "done" });
        assert_eq!(extract_reply_text(&v).unwrap(), "done");
    }

    #[test]
    fn reply_text_from_responses_output_array_skips_tool_calls() {
        let v = json!({
            "output": [
                { "type": "function_call", "name": "terminal", "arguments": "{}" },
                { "type": "function_call_output", "output": "README.md src/" },
                { "type": "message", "role": "assistant",
                  "content": [{ "type": "output_text", "text": "Your project has..." }] }
            ]
        });
        assert_eq!(extract_reply_text(&v).unwrap(), "Your project has...");
    }

    #[test]
    fn reply_text_from_chat_completion_shape() {
        let v = json!({ "choices": [{ "message": { "content": "hi" } }] });
        assert_eq!(extract_reply_text(&v).unwrap(), "hi");
    }

    #[test]
    fn malformed_reply_names_the_keys_it_saw() {
        let v = json!({ "unexpected": 1, "shape": 2 });
        let err = extract_reply_text(&v).unwrap_err().to_string();
        assert!(err.contains("unexpected"), "error should name keys: {err}");
        assert!(err.contains("shape"), "error should name keys: {err}");
    }

    #[test]
    fn session_id_from_either_spelling() {
        assert_eq!(extract_session_id(&json!({ "id": "a" })).unwrap(), "a");
        assert_eq!(
            extract_session_id(&json!({ "session_id": "b" })).unwrap(),
            "b"
        );
    }

    #[test]
    fn usage_accepts_both_vocabularies() {
        let openai =
            parse_usage(Some(&json!({ "prompt_tokens": 5, "completion_tokens": 7 }))).unwrap();
        assert_eq!((openai.input_tokens, openai.output_tokens), (5, 7));

        let hermes = parse_usage(Some(&json!({ "input_tokens": 1, "output_tokens": 2 }))).unwrap();
        assert_eq!((hermes.input_tokens, hermes.output_tokens), (1, 2));
    }
}
