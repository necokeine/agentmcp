//! agentmcp — expose an external agent service as an MCP server.
//!
//! ```text
//!  MCP clients (Claude Code, other agents)
//!         │  stdio | streamable HTTP
//!         ▼
//!    AgentMcpServer   ── tools + resources
//!         │  AgentBackend
//!         ▼
//!  HermesBackend ──HTTP──▶ Hermes-Agent gateway
//!  MockBackend   (in-process, for --mock and tests)
//! ```

mod backend;
mod config;
mod error;
mod mcp;

use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use tokio_util::sync::CancellationToken;

use backend::{AgentBackend, hermes::HermesBackend, mock::MockBackend};
use config::{BackendKind, Cli, HostPolicy, Settings, Transport};
use mcp::AgentMcpServer;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    init_tracing();

    if let Some(path) = &cli.init_config {
        config::write_starter_config(path)?;
        println!("Wrote {}", path.display());
        println!("Edit it, then run: agentmcp --config {}", path.display());
        return Ok(());
    }

    let settings = Settings::resolve(&cli)?;

    match &settings.config_path {
        Some(path) => tracing::info!("config: {}", path.display()),
        None => tracing::info!(
            "config: none found (looked for {}); using defaults and flags",
            config::default_config_paths()
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }

    let backend: Arc<dyn AgentBackend> = match settings.backend {
        BackendKind::Mock => Arc::new(MockBackend::new()),
        BackendKind::Hermes => Arc::new(
            HermesBackend::new(&settings.hermes)
                .context("could not construct the Hermes backend")?,
        ),
    };

    tracing::info!("backend: {}", backend.describe());

    if settings.health_check {
        // Fail at boot rather than on the caller's first tool call. A dead
        // upstream is a config problem, and config problems should be loud.
        match backend.health().await {
            Ok(health) => tracing::info!(
                model = health.model.as_deref().unwrap_or("unknown"),
                "agent service reachable: {}",
                health.detail
            ),
            Err(e) => {
                anyhow::bail!(
                    "{}\n\n(Pass --no-health-check to start anyway, or --mock to run \
                     without an agent service.)",
                    e.user_facing()
                );
            }
        }
    }

    match &settings.transport {
        Transport::Http(addr) => serve_http(backend, addr, &settings.host_policy).await,
        Transport::Stdio => serve_stdio(backend).await,
    }
}

/// stdio is the default transport: the MCP client owns our lifetime, and the
/// protocol runs over the pipes it gave us.
async fn serve_stdio(backend: Arc<dyn AgentBackend>) -> Result<()> {
    tracing::info!("serving MCP over stdio");

    let service = AgentMcpServer::new(backend)
        .serve(stdio())
        .await
        .context("could not start the MCP server on stdio")?;

    service
        .waiting()
        .await
        .context("MCP server stopped with an error")?;
    Ok(())
}

async fn serve_http(
    backend: Arc<dyn AgentBackend>,
    addr: &str,
    host_policy: &HostPolicy,
) -> Result<()> {
    let ct = CancellationToken::new();

    let mut http_config = StreamableHttpServerConfig::default();
    match host_policy {
        // The transport treats an empty allow-list as "accept anything".
        HostPolicy::Any => {
            http_config = http_config.disable_allowed_hosts();
            tracing::info!("Host header validation disabled — any Host is accepted");
        }
        HostPolicy::Allow(hosts) => {
            http_config = http_config.with_allowed_hosts(hosts.clone());
            tracing::info!("accepting Host headers: {}", hosts.join(", "));
        }
        HostPolicy::LoopbackOnly => {
            // Whatever the listener binds, only loopback Hosts are served — so
            // say so when those two disagree, rather than letting it look like
            // a network fault from the client side.
            if !addr.starts_with("127.0.0.1") && !addr.starts_with("localhost") {
                tracing::warn!(
                    "bound to {addr} but only loopback Host headers are accepted, so clients \
                     on other machines will be refused. Pass --allow-any-host, or list the \
                     names this server is reached by in server.allowed_hosts."
                );
            }
        }
    }

    // One AgentMcpServer per HTTP session; they all share the one backend, so
    // sessions opened by one client are visible to another.
    let service = StreamableHttpService::new(
        {
            let backend = backend.clone();
            move || Ok(AgentMcpServer::new(backend.clone()))
        },
        Arc::new(LocalSessionManager::default()),
        http_config,
    );

    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("could not bind {addr}"))?;

    tracing::info!("serving MCP over streamable HTTP at http://{addr}/mcp");

    let shutdown = {
        let ct = ct.clone();
        async move {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("shutting down");
            ct.cancel();
        }
    };

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
        .context("HTTP server stopped with an error")?;

    Ok(())
}

/// On stdio, stdout carries the MCP protocol — logging there would corrupt the
/// stream, so every log line goes to stderr regardless of transport.
fn init_tracing() {
    use tracing_subscriber::{EnvFilter, fmt};

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("agentmcp=info,rmcp=warn"));

    fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}
