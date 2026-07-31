//! Wire-contract tests for `HermesBackend` against a mock HTTP server.
//!
//! These pin what we send and what we accept back. If Hermes changes its API,
//! these are what should fail — loudly and with a diff — rather than the
//! failure surfacing as an empty reply in production.
//!
//! `HermesBackend` is reached through the binary's own module tree via
//! `#[path]` includes, so the crate needs no `lib.rs` just to be testable.

// Only part of the module tree is exercised by any one test binary, so the
// unused remainder would otherwise warn.
#[allow(dead_code)]
#[path = "../src/error.rs"]
mod error;

#[allow(dead_code)]
#[path = "../src/backend/mod.rs"]
mod backend;

use backend::hermes::{HermesBackend, HermesSettings};
use backend::{AgentBackend, AskRequest, SessionId, SessionOpts};
use error::AgentError;
use serde_json::json;
use wiremock::matchers::{body_json_string, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn settings_for(base_url: String) -> HermesSettings {
    HermesSettings {
        base_url,
        api_key: "test-key".into(),
        timeout_secs: 5,
        connect_timeout_secs: 2,
        ..Default::default()
    }
}

fn backend_for(server: &MockServer) -> HermesBackend {
    HermesBackend::new(&settings_for(server.uri())).expect("backend constructs")
}

#[tokio::test]
async fn ask_sends_openai_chat_completion_and_reads_the_reply() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .and(body_json_string(
            json!({
                "model": "hermes-agent",
                "messages": [
                    {"role": "system", "content": "Be terse."},
                    {"role": "user", "content": "What is 2+2?"}
                ],
                "stream": false
            })
            .to_string(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-abc",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "4"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 1, "total_tokens": 13}
        })))
        .mount(&server)
        .await;

    let reply = backend_for(&server)
        .ask(AskRequest {
            task: "What is 2+2?".into(),
            system: Some("Be terse.".into()),
        })
        .await
        .expect("ask succeeds");

    assert_eq!(reply.text, "4");
    let usage = reply.usage.expect("usage is reported");
    assert_eq!(usage.input_tokens, 12);
    assert_eq!(usage.output_tokens, 1);
}

#[tokio::test]
async fn session_lifecycle_hits_the_documented_endpoints() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/sessions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "sess_123",
            "title": "review"
        })))
        .mount(&server)
        .await;

    // The stored system prompt must ride along on every turn as `instructions`.
    Mock::given(method("POST"))
        .and(path("/api/sessions/sess_123/chat"))
        .and(body_json_string(
            json!({"input": "hello", "instructions": "You are a reviewer."}).to_string(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "output": "Reviewing now.",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        })))
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/api/sessions/sess_123"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let backend = backend_for(&server);

    let id = backend
        .start_session(SessionOpts {
            system: Some("You are a reviewer.".into()),
            title: Some("review".into()),
        })
        .await
        .expect("session starts");
    assert_eq!(id.0, "sess_123");

    let reply = backend.send(&id, "hello").await.expect("turn succeeds");
    assert_eq!(reply.text, "Reviewing now.");

    backend.end_session(&id).await.expect("session ends");
}

#[tokio::test]
async fn transcript_flattens_typed_content_parts() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/api/sessions/sess_1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "output_text", "text": "hello "},
                    {"type": "output_text", "text": "there"}
                ]}
            ]
        })))
        .mount(&server)
        .await;

    let transcript = backend_for(&server)
        .transcript(&SessionId("sess_1".into()))
        .await
        .expect("transcript reads");

    assert_eq!(transcript.len(), 2);
    assert_eq!(transcript[0].content, "hi");
    assert_eq!(transcript[1].content, "hello there");
}

#[tokio::test]
async fn list_sessions_accepts_a_wrapped_or_bare_array() {
    for body in [
        json!([{"id": "a", "title": "one"}]),
        json!({"sessions": [{"id": "a", "title": "one"}]}),
        json!({"data": [{"id": "a", "title": "one"}]}),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;

        let sessions = backend_for(&server)
            .list_sessions()
            .await
            .unwrap_or_else(|e| panic!("shape {body} should parse, got {e}"));

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "a");
    }
}

#[tokio::test]
async fn concurrent_run_cap_becomes_a_retryable_busy_error() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429).set_body_string("Too many concurrent runs (max 10)"),
        )
        .mount(&server)
        .await;

    let err = backend_for(&server)
        .ask(AskRequest {
            task: "hi".into(),
            system: None,
        })
        .await
        .expect_err("429 is an error");

    assert!(matches!(err, AgentError::Busy { .. }), "got {err:?}");
    assert!(err.is_retryable());
    assert!(
        err.user_facing().contains("max_concurrent_runs"),
        "message should point at the knob: {}",
        err.user_facing()
    );
}

#[tokio::test]
async fn bad_key_becomes_unauthorized_with_actionable_text() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let err = backend_for(&server)
        .ask(AskRequest {
            task: "hi".into(),
            system: None,
        })
        .await
        .expect_err("401 is an error");

    assert!(
        matches!(err, AgentError::Unauthorized { .. }),
        "got {err:?}"
    );
    assert!(!err.is_retryable(), "a wrong key will not fix itself");
    assert!(err.user_facing().contains("HERMES_API_KEY"));
}

#[tokio::test]
async fn missing_session_becomes_not_found_not_a_generic_5xx() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/sessions/ghost/chat"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let err = backend_for(&server)
        .send(&SessionId("ghost".into()), "hi")
        .await
        .expect_err("404 is an error");

    assert!(
        matches!(
            err,
            AgentError::NotFound {
                kind: "session",
                ..
            }
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_dead_gateway_tells_you_how_to_start_it() {
    // Claim a port and release it, so we have an address nothing is bound to.
    // (Dropping a MockServer is not enough — it keeps listening and 404s.)
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("can bind an ephemeral port")
        .local_addr()
        .expect("bound socket has an address");

    let backend = HermesBackend::new(&settings_for(format!("http://{addr}"))).unwrap();
    let err = backend.health().await.expect_err("nothing is listening");

    assert!(matches!(err, AgentError::Unreachable { .. }), "got {err:?}");
    assert!(
        err.user_facing().contains("hermes gateway"),
        "message should name the command: {}",
        err.user_facing()
    );
}

#[tokio::test]
async fn an_unrecognised_response_shape_names_the_keys_it_saw() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/sessions/s1/chat"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"surprise": "value"})))
        .mount(&server)
        .await;

    let err = backend_for(&server)
        .send(&SessionId("s1".into()), "hi")
        .await
        .expect_err("unknown shape is an error");

    assert!(matches!(err, AgentError::Malformed { .. }), "got {err:?}");
    assert!(
        err.to_string().contains("surprise"),
        "a drift should be diagnosable from the message alone: {err}"
    );
}
