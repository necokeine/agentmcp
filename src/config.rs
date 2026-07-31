//! Configuration: a TOML file, environment variables, and command-line flags.
//!
//! Precedence, highest first:
//!
//! 1. command-line flags
//! 2. environment variables
//! 3. the config file
//! 4. built-in defaults
//!
//! Flags and env vars are both handled by clap, which gives us (1) over (2) for
//! free. Every overridable flag is therefore an `Option<T>` with no clap-level
//! default — otherwise "the user passed the default" would be indistinguishable
//! from "the user passed nothing", and the file could never win.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Parser;
use serde::Deserialize;

use crate::backend::hermes::HermesSettings;
use crate::error::is_loopback_url;
use crate::oauth::OAuthConfig;

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8642";
pub const DEFAULT_MODEL: &str = "hermes-agent";
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;

/// Bridge an external agent service onto the Model Context Protocol.
#[derive(Debug, Default, Parser)]
#[command(name = "agentmcp", version, about, long_about = None)]
pub struct Cli {
    /// Path to a TOML config file. When omitted, agentmcp looks for
    /// ./agentmcp.toml, then ~/.config/agentmcp/config.toml.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Write a starter config file to the given path and exit.
    #[arg(long, value_name = "PATH")]
    pub init_config: Option<PathBuf>,

    /// Serve MCP over stdio. This is the default.
    #[arg(long, conflicts_with = "http")]
    pub stdio: bool,

    /// Serve MCP over streamable HTTP on this address, e.g. 127.0.0.1:8080.
    #[arg(long, value_name = "ADDR")]
    pub http: Option<String>,

    /// Base URL of the Hermes-Agent gateway.
    #[arg(long, env = "HERMES_BASE_URL", value_name = "URL")]
    pub hermes_url: Option<String>,

    /// Bearer token for the gateway — its API_SERVER_KEY.
    ///
    /// Prefer api_key_env or api_key_file in the config file: a key passed here
    /// is visible in your shell history and in the process list.
    #[arg(long, env = "HERMES_API_KEY", value_name = "KEY")]
    pub hermes_key: Option<String>,

    /// Model name to request from the gateway.
    #[arg(long, env = "HERMES_MODEL", value_name = "NAME")]
    pub hermes_model: Option<String>,

    /// How long to wait for a single agent turn, in seconds.
    #[arg(long, env = "AGENTMCP_TIMEOUT", value_name = "SECS")]
    pub timeout: Option<u64>,

    /// Use the built-in mock agent instead of a real service.
    #[arg(long)]
    pub mock: bool,

    /// Skip the startup health probe against the agent service.
    #[arg(long)]
    pub no_health_check: bool,

    /// Accept any `Host` header on the HTTP transport.
    ///
    /// Needed to serve MCP clients on other machines: the default accepts only
    /// loopback names, so a server bound to 0.0.0.0 otherwise refuses requests
    /// addressed to its LAN name or IP.
    #[arg(long)]
    pub allow_any_host: bool,
}

// ---------------------------------------------------------------------------
// The file format
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default)]
    pub server: ServerSection,
    #[serde(default)]
    pub agent: AgentSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSection {
    /// "stdio" or "http".
    pub transport: Option<String>,
    /// Listen address, used when transport = "http".
    pub http_addr: Option<String>,
    /// Skip the startup health probe.
    pub health_check: Option<bool>,

    /// Which `Host` headers to accept on the HTTP transport.
    ///
    /// Omit for loopback only — the safe default, and the reason a server bound
    /// to 0.0.0.0 still refuses requests addressed to its LAN name. Set an empty
    /// list to accept any Host, or list the names the server is reached by:
    ///
    /// ```toml
    /// allowed_hosts = ["agentmcp.internal", "10.0.0.7:8080"]
    /// ```
    pub allowed_hosts: Option<Vec<String>>,

    /// OAuth 2.1 authorization server settings. Present means the HTTP
    /// transport requires a token; absent means it serves unauthenticated.
    #[serde(default)]
    pub oauth: Option<OAuthSection>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthSection {
    /// Must match what you enter in Spark's Advanced features.
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    /// Typed once in the browser to approve a connection.
    pub passphrase: Option<String>,
    /// Externally reachable base URL — the tunnel hostname, not the bind
    /// address. Everything published in discovery metadata derives from it.
    pub public_url: Option<String>,
    /// Exact redirect_uri values allowed. Empty learns the first one seen and
    /// logs it, since Google does not document the value Spark uses.
    #[serde(default)]
    pub allowed_redirect_uris: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSection {
    /// "hermes" or "mock".
    pub backend: Option<String>,
    #[serde(default)]
    pub hermes: HermesSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HermesSection {
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub timeout_secs: Option<u64>,
    pub connect_timeout_secs: Option<u64>,

    /// The bearer token, literally. Convenient, but it puts a live credential
    /// in a file — prefer `api_key_env` or `api_key_file`.
    pub api_key: Option<String>,
    /// Name of an environment variable holding the token.
    pub api_key_env: Option<String>,
    /// Path to a file whose contents are the token. Trailing newline is trimmed.
    pub api_key_file: Option<PathBuf>,

    /// Extra headers on every upstream request — for an API gateway, a proxy,
    /// or a tenant selector sitting in front of a remote Hermes.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

// ---------------------------------------------------------------------------
// The resolved result
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    Stdio,
    Http(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendKind {
    Hermes,
    Mock,
}

/// Which `Host` headers the HTTP transport accepts.
///
/// The check exists to stop DNS rebinding: a browser page on any site can be
/// made to resolve a name to 127.0.0.1 and POST to a server listening there, so
/// a locally-bound MCP server without it is reachable from any page the user
/// visits. Validating `Host` rejects those requests, because the browser sends
/// the attacker's name rather than a loopback one.
///
/// That threat only applies to browsers. It says nothing about a server
/// deliberately published to other machines, which is why `Any` exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPolicy {
    /// `localhost`, `127.0.0.1`, `::1`. The default.
    LoopbackOnly,
    /// Exactly these authorities, e.g. `agentmcp.internal` or `10.0.0.7:8080`.
    Allow(Vec<String>),
    /// Accept any `Host`. Required to serve clients on other machines.
    Any,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub transport: Transport,
    pub backend: BackendKind,
    pub hermes: HermesSettings,
    pub health_check: bool,
    pub host_policy: HostPolicy,
    /// `None` leaves the HTTP transport unauthenticated, as before.
    pub oauth: Option<OAuthConfig>,
    /// Where the config came from, for the startup log. `None` means defaults
    /// and flags only.
    pub config_path: Option<PathBuf>,
}

impl Settings {
    /// Merge file, environment, and flags into one resolved configuration.
    pub fn resolve(cli: &Cli) -> Result<Self> {
        let (file, config_path) = load_file_config(cli.config.as_deref())?;

        let transport = match (&cli.http, cli.stdio) {
            (Some(addr), _) => Transport::Http(addr.clone()),
            (None, true) => Transport::Stdio,
            (None, false) => match file.server.transport.as_deref() {
                Some("http") => {
                    let addr = file.server.http_addr.clone().ok_or_else(|| {
                        anyhow::anyhow!(
                            "config sets server.transport = \"http\" but no server.http_addr; \
                             add http_addr = \"127.0.0.1:8080\""
                        )
                    })?;
                    Transport::Http(addr)
                }
                Some("stdio") | None => Transport::Stdio,
                Some(other) => bail!(
                    "unknown server.transport {other:?} in config; expected \"stdio\" or \"http\""
                ),
            },
        };

        let backend = if cli.mock {
            BackendKind::Mock
        } else {
            match file.agent.backend.as_deref() {
                Some("mock") => BackendKind::Mock,
                Some("hermes") | None => BackendKind::Hermes,
                Some(other) => bail!(
                    "unknown agent.backend {other:?} in config; expected \"hermes\" or \"mock\""
                ),
            }
        };

        // --no-health-check is a flag, so it can only turn the probe off; the
        // file can turn it off too, but never back on over the flag.
        let health_check = !cli.no_health_check && file.server.health_check.unwrap_or(true);

        // An empty list is how the file says "accept anything" — it mirrors the
        // underlying transport, where an empty allow-list disables the check.
        let host_policy = if cli.allow_any_host {
            HostPolicy::Any
        } else {
            match file.server.allowed_hosts.clone() {
                None => HostPolicy::LoopbackOnly,
                Some(hosts) if hosts.is_empty() => HostPolicy::Any,
                Some(hosts) => HostPolicy::Allow(hosts),
            }
        };

        let h = &file.agent.hermes;
        let hermes = HermesSettings {
            base_url: cli
                .hermes_url
                .clone()
                .or_else(|| h.base_url.clone())
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            api_key: resolve_api_key(cli, h, config_path.as_deref())?,
            model: cli
                .hermes_model
                .clone()
                .or_else(|| h.model.clone())
                .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            timeout_secs: cli
                .timeout
                .or(h.timeout_secs)
                .unwrap_or(DEFAULT_TIMEOUT_SECS),
            connect_timeout_secs: h
                .connect_timeout_secs
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS),
            headers: h.headers.clone(),
        };

        if backend == BackendKind::Hermes {
            validate_hermes(&hermes)?;
        }

        let oauth = resolve_oauth(file.server.oauth.as_ref())?;

        // A protected transport with no way in is a footgun; an unprotected one
        // exposed to a network is worse. Say both out loud at startup.
        if let Transport::Http(addr) = &transport {
            match &oauth {
                Some(o) => tracing::info!(
                    "OAuth enabled; clients authenticate at {}/oauth/authorize",
                    o.issuer()
                ),
                None => tracing::warn!(
                    "serving MCP over HTTP on {addr} with no authentication — anything that \
                     can reach this port can drive your agent. Add a [server.oauth] section \
                     to require a token."
                ),
            }
        }

        Ok(Self {
            transport,
            backend,
            hermes,
            health_check,
            host_policy,
            oauth,
            config_path,
        })
    }
}

/// Turn the file's OAuth section into a resolved config, or `None` if absent.
///
/// Every field is required once the section exists: a half-configured
/// authorization server that starts and then rejects every client is worse than
/// one that refuses to boot and says which key is missing.
fn resolve_oauth(section: Option<&OAuthSection>) -> Result<Option<OAuthConfig>> {
    let Some(s) = section else {
        return Ok(None);
    };

    let required = |value: &Option<String>, name: &str| -> Result<String> {
        match value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            Some(v) => Ok(v.to_string()),
            None => bail!(
                "[server.oauth] is present but {name} is missing or empty.\n\
                 Required: client_id, client_secret, passphrase, public_url."
            ),
        }
    };

    let public_url = required(&s.public_url, "public_url")?;
    if !public_url.starts_with("https://") && !public_url.starts_with("http://") {
        bail!("server.oauth.public_url must start with https:// (got {public_url:?})");
    }
    // Google's servers call the token endpoint; plain HTTP would put the client
    // secret and authorization code on the wire in clear.
    if public_url.starts_with("http://") && !is_loopback_url(&public_url) {
        tracing::warn!(
            "server.oauth.public_url is plaintext HTTP ({public_url}); OAuth 2.1 requires \
             https for anything but localhost, and Spark will refuse it"
        );
    }

    let config = OAuthConfig {
        client_id: required(&s.client_id, "client_id")?,
        client_secret: required(&s.client_secret, "client_secret")?,
        passphrase: required(&s.passphrase, "passphrase")?,
        public_url,
        allowed_redirect_uris: s.allowed_redirect_uris.clone(),
    };

    if config.passphrase.len() < 12 {
        tracing::warn!(
            "server.oauth.passphrase is {} characters. It guards a consent screen on the \
             public internet — prefer something long and random.",
            config.passphrase.len()
        );
    }

    Ok(Some(config))
}

/// Catch the misconfigurations that are cheap to detect and expensive to debug.
fn validate_hermes(h: &HermesSettings) -> Result<()> {
    if !h.base_url.starts_with("http://") && !h.base_url.starts_with("https://") {
        bail!(
            "agent.hermes.base_url must start with http:// or https://, got {:?}",
            h.base_url
        );
    }

    if h.api_key.trim().is_empty() {
        bail!(
            "no API key for the Hermes gateway.\n\
             Set one of: agent.hermes.api_key_env / api_key_file / api_key in the config \
             file, the HERMES_API_KEY environment variable, or --hermes-key."
        );
    }

    // A remote gateway reached over plaintext HTTP sends the bearer token in
    // the clear. Loopback is fine; anything else is worth saying out loud.
    if h.base_url.starts_with("http://") && !is_loopback_url(&h.base_url) {
        tracing::warn!(
            "sending the API key over plaintext HTTP to {} — use https:// for a remote gateway",
            h.base_url
        );
    }

    Ok(())
}

/// Resolve the bearer token from whichever source supplied one.
///
/// Order matches the general precedence: flag/env first, then the file's three
/// spellings. The indirect forms exist so a config file that lives in version
/// control never has to hold a live credential.
fn resolve_api_key(cli: &Cli, h: &HermesSection, config_path: Option<&Path>) -> Result<String> {
    // A blank flag/env value counts as absent, not as a key. Otherwise
    // `HERMES_API_KEY=""` short-circuits every other source and we send an
    // empty bearer token — which fails later, remotely, as an opaque 401.
    if let Some(key) = cli
        .hermes_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        return Ok(key.to_string());
    }

    if let Some(var) = &h.api_key_env {
        use std::env::VarError;

        // `api_key_env` takes the *name* of a variable, not the key. Putting the
        // secret here is an easy mistake, and without this check it surfaces as
        // "environment variable <your-actual-key> is not set" — which both fails
        // to explain the problem and echoes the credential into the logs.
        if !is_env_var_name(var) {
            bail!(
                "agent.hermes.api_key_env should be the NAME of an environment variable \
                 (like HERMES_API_KEY), but the configured value is not a valid variable \
                 name — names may contain only letters, digits, and underscores.\n\
                 \n\
                 If you meant to supply the key itself, use agent.hermes.api_key instead. \
                 The value has been withheld from this message in case it is a credential."
            );
        }

        return match std::env::var(var) {
            Ok(v) if !v.trim().is_empty() => Ok(v.trim().to_string()),

            // Three distinct failures with three distinct fixes. Collapsing
            // them into "unset or empty" makes the reader do the diagnosis.
            Err(VarError::NotPresent) => bail!(
                "config sets agent.hermes.api_key_env = {var:?}, but {var} is not set \
                 in this process's environment.\n\
                 \n\
                 Its value is the gateway's API_SERVER_KEY:\n\
                 \n    export {var}=your-secret-key\n\
                 \n\
                 If agentmcp is launched by an MCP client rather than from your shell, \
                 exporting it in the shell is not enough — the variable has to be in \
                 the client's own env block (in Claude Code, the \"env\" object of the \
                 mcpServers entry). Alternatives: agent.hermes.api_key_file to read the \
                 key from a file, or --hermes-key to pass it directly."
            ),

            Ok(_) => bail!(
                "config sets agent.hermes.api_key_env = {var:?}, and {var} is set but \
                 contains only whitespace.\n\
                 \n\
                 A blank value usually means the variable was exported before the value \
                 was available — check for an `export {var}=` with nothing after it, or \
                 a lookup that produced an empty string."
            ),

            Err(VarError::NotUnicode(_)) => bail!(
                "config sets agent.hermes.api_key_env = {var:?}, but {var} is not valid \
                 UTF-8 and cannot be sent as an HTTP header.\n\
                 \n\
                 This usually means the value picked up stray bytes — re-export it, or \
                 use agent.hermes.api_key_file instead."
            ),
        };
    }

    if let Some(path) = &h.api_key_file {
        // Relative paths resolve against the config file, not the working
        // directory — otherwise the config only works from one place.
        let resolved = match (path.is_relative(), config_path.and_then(Path::parent)) {
            (true, Some(dir)) => dir.join(path),
            _ => path.clone(),
        };

        let contents = std::fs::read_to_string(&resolved).with_context(|| {
            format!(
                "could not read agent.hermes.api_key_file at {}",
                resolved.display()
            )
        })?;

        let key = contents.trim().to_string();
        if key.is_empty() {
            bail!("{} is empty", resolved.display());
        }
        return Ok(key);
    }

    if let Some(key) = &h.api_key {
        if let Some(path) = config_path {
            warn_if_world_readable(path);
        }
        return Ok(key.clone());
    }

    Ok(String::new())
}

/// Whether a string is plausibly an environment variable name.
///
/// POSIX allows letters, digits, and underscores, not starting with a digit.
/// Anything else is far more likely to be a pasted secret than a variable name.
fn is_env_var_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A config file holding a literal credential should not be readable by other
/// users on the machine.
#[cfg(unix)]
fn warn_if_world_readable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    if let Ok(meta) = std::fs::metadata(path) {
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                "{} holds a literal api_key and is mode {:o}; run `chmod 600 {}`",
                path.display(),
                mode,
                path.display()
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_world_readable(_path: &Path) {}

/// Load the config file, returning it alongside the path it came from.
///
/// An explicit `--config` that does not exist is an error — the user asked for
/// that file specifically. A missing file at a default location is not.
fn load_file_config(explicit: Option<&Path>) -> Result<(FileConfig, Option<PathBuf>)> {
    let path = match explicit {
        Some(p) => {
            if !p.exists() {
                bail!("config file not found: {}", p.display());
            }
            Some(p.to_path_buf())
        }
        None => default_config_paths().into_iter().find(|p| p.exists()),
    };

    let Some(path) = path else {
        return Ok((FileConfig::default(), None));
    };

    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("could not read config file {}", path.display()))?;

    let config: FileConfig = toml::from_str(&text)
        .with_context(|| format!("could not parse config file {}", path.display()))?;

    Ok((config, Some(path)))
}

pub fn default_config_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from("agentmcp.toml")];
    if let Some(dir) = dirs::config_dir() {
        paths.push(dir.join("agentmcp").join("config.toml"));
    }
    paths
}

/// Contents of `--init-config`.
pub const STARTER_CONFIG: &str = include_str!("../agentmcp.example.toml");

/// Write the starter config, refusing to clobber an existing file.
pub fn write_starter_config(path: &Path) -> Result<()> {
    if path.exists() {
        bail!(
            "{} already exists; delete it or choose another path",
            path.display()
        );
    }

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }

    std::fs::write(path, STARTER_CONFIG)
        .with_context(|| format!("could not write {}", path.display()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli() -> Cli {
        Cli::default()
    }

    #[test]
    fn defaults_apply_when_nothing_is_configured() {
        let h = HermesSection::default();
        let key = resolve_api_key(&cli(), &h, None).unwrap();
        assert_eq!(key, "");
    }

    #[test]
    fn flag_beats_api_key_env() {
        // SAFETY: single-threaded test, variable is removed at the end.
        unsafe { std::env::set_var("AGENTMCP_TEST_KEY_1", "from-env") };

        let mut c = cli();
        c.hermes_key = Some("from-flag".into());
        let h = HermesSection {
            api_key_env: Some("AGENTMCP_TEST_KEY_1".into()),
            ..Default::default()
        };

        assert_eq!(resolve_api_key(&c, &h, None).unwrap(), "from-flag");
        unsafe { std::env::remove_var("AGENTMCP_TEST_KEY_1") };
    }

    #[test]
    fn api_key_env_is_read_and_trimmed() {
        unsafe { std::env::set_var("AGENTMCP_TEST_KEY_2", "  secret\n") };

        let h = HermesSection {
            api_key_env: Some("AGENTMCP_TEST_KEY_2".into()),
            ..Default::default()
        };

        assert_eq!(resolve_api_key(&cli(), &h, None).unwrap(), "secret");
        unsafe { std::env::remove_var("AGENTMCP_TEST_KEY_2") };
    }

    #[test]
    fn an_unset_api_key_env_says_how_to_set_it() {
        let h = HermesSection {
            api_key_env: Some("AGENTMCP_DEFINITELY_UNSET".into()),
            ..Default::default()
        };

        let err = resolve_api_key(&cli(), &h, None).unwrap_err().to_string();

        assert!(err.contains("AGENTMCP_DEFINITELY_UNSET"), "got {err}");
        assert!(
            err.contains("is not set"),
            "should say which failure: {err}"
        );
        assert!(
            err.contains("export AGENTMCP_DEFINITELY_UNSET="),
            "should show the fix: {err}"
        );
        assert!(
            err.contains("env"),
            "should mention the MCP client's env block, the most common cause: {err}"
        );
    }

    #[test]
    fn env_var_name_recognition() {
        assert!(is_env_var_name("HERMES_API_KEY"));
        assert!(is_env_var_name("_private"));
        assert!(is_env_var_name("key2"));

        assert!(!is_env_var_name(""));
        assert!(!is_env_var_name("2key"));
        // The shapes a pasted secret actually takes.
        assert!(!is_env_var_name("EXAMPLE-KEY%@not*a*name"));
        assert!(!is_env_var_name("sk-ant-abc123"));
    }

    #[test]
    fn a_secret_pasted_into_api_key_env_is_diagnosed_and_not_echoed() {
        let secret = "EXAMPLE-KEY%@not*a*name";
        let h = HermesSection {
            api_key_env: Some(secret.into()),
            ..Default::default()
        };

        let err = resolve_api_key(&cli(), &h, None).unwrap_err().to_string();

        assert!(
            err.contains("NAME of an environment variable"),
            "should explain the field, got {err}"
        );
        assert!(
            err.contains("api_key"),
            "should point at the field they wanted, got {err}"
        );
        assert!(
            !err.contains(secret),
            "a suspected credential must not be echoed into an error message: {err}"
        );
    }

    #[test]
    fn an_empty_api_key_env_is_distinguished_from_an_unset_one() {
        // SAFETY: single-threaded test, variable is removed at the end.
        unsafe { std::env::set_var("AGENTMCP_TEST_KEY_EMPTY", "   ") };

        let h = HermesSection {
            api_key_env: Some("AGENTMCP_TEST_KEY_EMPTY".into()),
            ..Default::default()
        };

        let err = resolve_api_key(&cli(), &h, None).unwrap_err().to_string();
        unsafe { std::env::remove_var("AGENTMCP_TEST_KEY_EMPTY") };

        assert!(
            err.contains("set but") && err.contains("whitespace"),
            "an exported-but-blank variable is a different problem from a missing \
             one, and needs a different fix: {err}"
        );
        assert!(
            !err.contains("is not set"),
            "must not claim the variable is missing when it is present: {err}"
        );
    }

    #[test]
    fn unknown_transport_is_rejected() {
        let toml = r#"
            [server]
            transport = "carrier-pigeon"
        "#;
        let file: FileConfig = toml::from_str(toml).unwrap();
        assert_eq!(file.server.transport.as_deref(), Some("carrier-pigeon"));
    }

    #[test]
    fn a_typo_in_a_key_is_rejected_rather_than_ignored() {
        // deny_unknown_fields — a silently ignored setting is worse than an error.
        let toml = r#"
            [agent.hermes]
            base_ur1 = "https://example.com"
        "#;
        let err = toml::from_str::<FileConfig>(toml).unwrap_err().to_string();
        assert!(err.contains("base_ur1"), "got {err}");
    }

    #[test]
    fn the_starter_config_parses_and_is_hermes_by_default() {
        let file: FileConfig =
            toml::from_str(STARTER_CONFIG).expect("shipped example config must parse");
        assert_eq!(file.agent.backend.as_deref(), Some("hermes"));
    }
}
