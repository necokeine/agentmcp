//! Errors from the upstream agent service, and how they reach an MCP caller.
//!
//! The guiding rule: a failed agent call must never look like a broken MCP
//! server. Everything here becomes an `isError` tool result with text a human
//! can act on, not a JSON-RPC protocol fault that drops the caller's session.

use thiserror::Error;

pub type Result<T> = std::result::Result<T, AgentError>;

#[derive(Debug, Error)]
pub enum AgentError {
    /// Nothing is listening. Almost always "the gateway isn't running".
    #[error("cannot reach the agent service at {url}: {source}")]
    Unreachable {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    /// 401/403 — the bearer token is wrong or absent.
    #[error("the agent service rejected our credentials (HTTP {status})")]
    Unauthorized { status: u16 },

    /// 429 — Hermes caps concurrent runs (default 10). Retryable as-is.
    #[error("the agent service is at capacity: {detail}")]
    Busy { detail: String },

    #[error("no such {kind}: {id}")]
    NotFound { kind: &'static str, id: String },

    /// Any other non-2xx.
    #[error("agent service returned HTTP {status}: {body}")]
    Upstream { status: u16, body: String },

    /// 2xx, but not the shape we expected. Distinct from `Upstream` because the
    /// fix is different: this one means our parser and their API have drifted.
    #[error("could not parse the agent service response: {detail}")]
    Malformed { detail: String },

    #[error("request to the agent service timed out after {seconds}s")]
    Timeout { seconds: u64 },
}

impl AgentError {
    /// Message shown to the calling agent. Where a human has to do something
    /// (start a process, fix a key), say exactly what.
    pub fn user_facing(&self) -> String {
        match self {
            Self::Unreachable { url, .. } => unreachable_advice(url),
            Self::Unauthorized { .. } => "The Hermes agent service rejected our API key.\n\
                 Set HERMES_API_KEY to the value of API_SERVER_KEY from ~/.hermes/.env."
                .to_string(),
            Self::Busy { detail } => format!(
                "The Hermes agent service is at its concurrent-run limit ({detail}).\n\
                 This is retryable — wait for an in-flight run to finish, or raise \
                 gateway.api_server.max_concurrent_runs in config.yaml."
            ),
            Self::Timeout { seconds } => format!(
                "The agent did not respond within {seconds}s.\n\
                 Long-running agent tasks can exceed this; raise --timeout, or split \
                 the task into smaller steps."
            ),
            other => other.to_string(),
        }
    }

    /// Whether the caller can sensibly try the same call again.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Busy { .. }
                | Self::Timeout { .. }
                | Self::Upstream {
                    status: 500..=599,
                    ..
                }
        )
    }
}

/// What to tell someone whose gateway did not answer.
///
/// The useful advice differs entirely by where the gateway lives: locally you
/// probably forgot to start it, while for a remote host the process is someone
/// else's problem and the likely causes are network-shaped.
pub fn unreachable_advice(url: &str) -> String {
    if is_loopback_url(url) {
        format!(
            "Could not reach the Hermes agent service at {url}.\n\
             Start it with `hermes gateway`, and check that API_SERVER_ENABLED=true \
             is set in ~/.hermes/.env."
        )
    } else {
        format!(
            "Could not reach the Hermes agent service at {url}.\n\
             Check that the host is correct and reachable from here (DNS, VPN, \
             firewall), and that the gateway is listening publicly — Hermes binds \
             API_SERVER_HOST=127.0.0.1 by default, which refuses remote connections. \
             If a proxy or API gateway fronts it, its headers go in \
             [agent.hermes.headers]."
        )
    }
}

/// Whether a URL points at this machine.
///
/// Used to choose between local and remote troubleshooting advice, and by the
/// config layer to decide whether plaintext HTTP is worth warning about.
pub fn is_loopback_url(url: &str) -> bool {
    let host = url
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .split(['/', ':'])
        .next()
        .unwrap_or("");
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

/// Classify a reqwest failure. Timeouts and connection failures are the two we
/// can give genuinely useful advice about; everything else is opaque transport.
pub fn from_reqwest(url: &str, timeout_secs: u64, e: reqwest::Error) -> AgentError {
    if e.is_timeout() {
        AgentError::Timeout {
            seconds: timeout_secs,
        }
    } else {
        AgentError::Unreachable {
            url: url.to_string(),
            source: e,
        }
    }
}

/// Map a non-2xx response to the most specific variant we can.
pub fn from_status(status: u16, body: String) -> AgentError {
    match status {
        401 | 403 => AgentError::Unauthorized { status },
        429 => AgentError::Busy { detail: body },
        _ => AgentError::Upstream { status, body },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_detection() {
        assert!(is_loopback_url("http://127.0.0.1:8642"));
        assert!(is_loopback_url("http://localhost:8642/v1"));
        assert!(!is_loopback_url("http://hermes.example.com"));
        assert!(!is_loopback_url("https://hermes.example.com:8642"));
    }

    #[test]
    fn local_gateway_advice_says_how_to_start_it() {
        let msg = unreachable_advice("http://127.0.0.1:8642/health");
        assert!(msg.contains("hermes gateway"), "got {msg}");
    }

    #[test]
    fn remote_gateway_advice_does_not_tell_you_to_start_someone_elses_process() {
        let msg = unreachable_advice("https://hermes.example.com/health");
        assert!(
            !msg.contains("hermes gateway"),
            "you cannot start a process on a host you are only a client of: {msg}"
        );
        assert!(msg.contains("API_SERVER_HOST"), "got {msg}");
    }
}
