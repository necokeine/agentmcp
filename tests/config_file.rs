//! Config-file behaviour: parsing, precedence, secret indirection, and that a
//! configured value actually reaches the wire.
//!
//! A config system that parses correctly but doesn't affect the outgoing request
//! is worse than none, so the last test here drives a real HTTP call.

#[allow(dead_code)]
#[path = "../src/error.rs"]
mod error;

#[allow(dead_code)]
#[path = "../src/backend/mod.rs"]
mod backend;

#[allow(dead_code)]
#[path = "../src/oauth.rs"]
mod oauth;

#[allow(dead_code)]
#[path = "../src/config.rs"]
mod config;

use std::io::Write;
use std::path::{Path, PathBuf};

use backend::hermes::HermesBackend;
use backend::{AgentBackend, AskRequest};
use config::{BackendKind, Cli, HostPolicy, Settings, Transport};
use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{header, method, path as req_path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Write a config file into a fresh temp dir and return both paths.
fn write_config(contents: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("agentmcp.toml");
    let mut f = std::fs::File::create(&path).expect("create config");
    f.write_all(contents.as_bytes()).expect("write config");
    (dir, path)
}

fn cli_with_config(path: &Path) -> Cli {
    Cli {
        config: Some(path.to_path_buf()),
        ..Default::default()
    }
}

#[test]
fn a_remote_gateway_can_be_configured_entirely_from_the_file() {
    let (_dir, path) = write_config(
        r#"
        [server]
        transport = "http"
        http_addr = "0.0.0.0:9000"

        [agent.hermes]
        base_url = "https://hermes.example.com"
        api_key = "file-secret"
        model = "alice"
        timeout_secs = 600
        connect_timeout_secs = 5

        [agent.hermes.headers]
        X-Tenant-Id = "acme"
        "#,
    );

    let settings = Settings::resolve(&cli_with_config(&path)).expect("config resolves");

    assert_eq!(settings.transport, Transport::Http("0.0.0.0:9000".into()));
    assert_eq!(settings.backend, BackendKind::Hermes);
    assert_eq!(settings.hermes.base_url, "https://hermes.example.com");
    assert_eq!(settings.hermes.api_key, "file-secret");
    assert_eq!(settings.hermes.model, "alice");
    assert_eq!(settings.hermes.timeout_secs, 600);
    assert_eq!(settings.hermes.connect_timeout_secs, 5);
    assert_eq!(
        settings
            .hermes
            .headers
            .get("X-Tenant-Id")
            .map(String::as_str),
        Some("acme")
    );
    assert_eq!(settings.config_path.as_deref(), Some(path.as_path()));
}

#[test]
fn host_validation_is_loopback_only_unless_asked_otherwise() {
    let (_dir, path) = write_config(
        r#"
        [agent]
        backend = "mock"
        "#,
    );

    let settings = Settings::resolve(&cli_with_config(&path)).expect("resolves");
    assert_eq!(
        settings.host_policy,
        HostPolicy::LoopbackOnly,
        "the DNS-rebinding guard must stay on unless it is switched off deliberately"
    );
}

#[test]
fn an_empty_allowed_hosts_list_turns_validation_off() {
    let (_dir, path) = write_config(
        r#"
        [server]
        allowed_hosts = []

        [agent]
        backend = "mock"
        "#,
    );

    let settings = Settings::resolve(&cli_with_config(&path)).expect("resolves");
    assert_eq!(settings.host_policy, HostPolicy::Any);
}

#[test]
fn allowed_hosts_can_name_specific_authorities() {
    let (_dir, path) = write_config(
        r#"
        [server]
        allowed_hosts = ["agentmcp.internal", "10.0.0.7:8080"]

        [agent]
        backend = "mock"
        "#,
    );

    let settings = Settings::resolve(&cli_with_config(&path)).expect("resolves");
    assert_eq!(
        settings.host_policy,
        HostPolicy::Allow(vec![
            "agentmcp.internal".to_string(),
            "10.0.0.7:8080".to_string()
        ])
    );
}

#[test]
fn allow_any_host_flag_beats_a_restrictive_file() {
    let (_dir, path) = write_config(
        r#"
        [server]
        allowed_hosts = ["only.this.one"]

        [agent]
        backend = "mock"
        "#,
    );

    let cli = Cli {
        allow_any_host: true,
        ..cli_with_config(&path)
    };

    let settings = Settings::resolve(&cli).expect("resolves");
    assert_eq!(
        settings.host_policy,
        HostPolicy::Any,
        "flags outrank the file, so the escape hatch works without editing config"
    );
}

#[test]
fn a_flag_overrides_the_file() {
    let (_dir, path) = write_config(
        r#"
        [agent.hermes]
        base_url = "https://from-file.example.com"
        api_key = "k"
        model = "from-file"
        timeout_secs = 100
        "#,
    );

    let cli = Cli {
        hermes_url: Some("https://from-flag.example.com".into()),
        timeout: Some(42),
        ..cli_with_config(&path)
    };

    let settings = Settings::resolve(&cli).expect("config resolves");

    assert_eq!(settings.hermes.base_url, "https://from-flag.example.com");
    assert_eq!(settings.hermes.timeout_secs, 42);
    // Unset flags still fall through to the file.
    assert_eq!(settings.hermes.model, "from-file");
}

#[test]
fn api_key_file_resolves_relative_to_the_config_not_the_cwd() {
    let dir = TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("hermes.key"), "secret-from-file\n").expect("write key");
    std::fs::write(
        dir.path().join("agentmcp.toml"),
        r#"
        [agent.hermes]
        base_url = "https://hermes.example.com"
        api_key_file = "./hermes.key"
        "#,
    )
    .expect("write config");

    // Deliberately resolved from this test's working directory, which is not
    // the temp dir — the relative path must still find the key.
    let settings =
        Settings::resolve(&cli_with_config(&dir.path().join("agentmcp.toml"))).expect("resolves");

    assert_eq!(settings.hermes.api_key, "secret-from-file");
}

#[test]
fn a_missing_api_key_is_an_error_that_lists_the_options() {
    let (_dir, path) = write_config(
        r#"
        [agent.hermes]
        base_url = "https://hermes.example.com"
        "#,
    );

    let err = Settings::resolve(&cli_with_config(&path))
        .expect_err("a hermes backend with no key cannot work")
        .to_string();

    assert!(err.contains("api_key_env"), "got {err}");
    assert!(err.contains("HERMES_API_KEY"), "got {err}");
}

#[test]
fn the_mock_backend_needs_no_credentials() {
    let (_dir, path) = write_config(
        r#"
        [agent]
        backend = "mock"
        "#,
    );

    let settings = Settings::resolve(&cli_with_config(&path)).expect("mock needs no key");
    assert_eq!(settings.backend, BackendKind::Mock);
}

#[test]
fn a_base_url_without_a_scheme_is_rejected() {
    let (_dir, path) = write_config(
        r#"
        [agent.hermes]
        base_url = "hermes.example.com"
        api_key = "k"
        "#,
    );

    let err = Settings::resolve(&cli_with_config(&path))
        .expect_err("a schemeless URL would fail confusingly at request time")
        .to_string();

    assert!(err.contains("http://"), "got {err}");
}

#[test]
fn http_transport_without_an_address_is_rejected_at_startup() {
    let (_dir, path) = write_config(
        r#"
        [server]
        transport = "http"

        [agent]
        backend = "mock"
        "#,
    );

    let err = Settings::resolve(&cli_with_config(&path))
        .expect_err("http with no address cannot bind")
        .to_string();

    assert!(err.contains("http_addr"), "got {err}");
}

#[test]
fn a_typo_in_a_setting_is_reported_rather_than_ignored() {
    let (_dir, path) = write_config(
        r#"
        [agent.hermes]
        base_url = "https://hermes.example.com"
        api_key = "k"
        timeout_seconds = 600
        "#,
    );

    let err = Settings::resolve(&cli_with_config(&path))
        .expect_err("an ignored setting is worse than an error");

    // `{:#}` walks the anyhow chain; the root cause names the offending key.
    // (Plain `.to_string()` shows only "could not parse config file <path>",
    // which is what the user sees first — the cause follows under "Caused by".)
    let chain = format!("{err:#}");
    assert!(
        chain.contains("timeout_seconds"),
        "the error should name the offending key, got: {chain}"
    );
}

#[test]
fn an_explicitly_named_config_that_does_not_exist_is_an_error() {
    let cli = Cli {
        config: Some(PathBuf::from("/nonexistent/agentmcp.toml")),
        ..Default::default()
    };

    let err = Settings::resolve(&cli)
        .expect_err("a --config the user typed must not be silently ignored")
        .to_string();

    assert!(err.contains("not found"), "got {err}");
}

#[tokio::test]
async fn configured_headers_reach_the_upstream_request() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(req_path("/v1/chat/completions"))
        .and(header("x-tenant-id", "acme"))
        .and(header("authorization", "Bearer configured-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}}]
        })))
        .mount(&server)
        .await;

    let (_dir, path) = write_config(&format!(
        r#"
        [agent.hermes]
        base_url = "{}"
        api_key = "configured-key"

        [agent.hermes.headers]
        X-Tenant-Id = "acme"
        "#,
        server.uri()
    ));

    let settings = Settings::resolve(&cli_with_config(&path)).expect("resolves");
    let backend = HermesBackend::new(&settings.hermes).expect("backend builds");

    let reply = backend
        .ask(AskRequest {
            task: "hi".into(),
            system: None,
        })
        .await
        .expect("the mock only matches if both headers were sent");

    assert_eq!(reply.text, "ok");
}
