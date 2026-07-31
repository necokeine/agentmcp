//! A minimal OAuth 2.1 authorization server, just large enough for Gemini Spark.
//!
//! Spark will not send a plain bearer token: it speaks OAuth 2.1 and expects the
//! MCP server itself to be the authorization server. This module is that server,
//! deliberately scoped to one pre-registered client rather than a general-purpose
//! identity provider.
//!
//! ## Why there is no /oauth/register
//!
//! Dynamic client registration (RFC 7591) is optional for Spark — its "Advanced
//! features" panel accepts credentials you supply. Leaving registration open
//! would let anyone who finds the URL register a client with their own
//! `redirect_uri` and phish an authorization code out of the consent screen.
//! With one pre-registered client, an attacker needs the client secret, which
//! never leaves your config.
//!
//! ## What is reachable without a credential
//!
//! Only the two metadata documents. They list endpoint URLs and nothing else —
//! no secrets, no tool inventory, no agent access. They must answer
//! unauthenticated because Spark reads them *before* it holds any credential;
//! that is protocol, not a choice.
//!
//! ```text
//!   /.well-known/oauth-protected-resource   public   endpoint URLs only
//!   /.well-known/oauth-authorization-server public   endpoint URLs only
//!   GET  /oauth/authorize                   passphrase, and the code only ever
//!                                           goes to the pinned redirect_uri
//!   POST /oauth/token                       client_secret + PKCE verifier
//!   /mcp                                    valid access token
//! ```

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{ConnectInfo, Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// How long an authorization code stays usable. Codes are exchanged within
/// seconds by the client's backend, so this is deliberately tight.
const CODE_TTL: Duration = Duration::from_secs(120);
const ACCESS_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);
const REFRESH_TOKEN_TTL: Duration = Duration::from_secs(60 * 60 * 24 * 30);

/// Failed passphrase attempts allowed per IP before that IP is locked out.
const MAX_ATTEMPTS: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(15 * 60);

/// Resolved OAuth settings. Absent means the HTTP transport serves without
/// authentication, exactly as before this module existed.
#[derive(Debug, Clone)]
pub struct OAuthConfig {
    /// Must match what you enter in Spark's Advanced features.
    pub client_id: String,
    pub client_secret: String,
    /// Typed once in the browser to approve a connection.
    pub passphrase: String,
    /// The externally reachable base URL, e.g. the tunnel hostname. Every URL
    /// published in metadata derives from this, so a wrong value sends Spark to
    /// the wrong host.
    pub public_url: String,
    /// Exact `redirect_uri` values permitted. Empty accepts the first one seen
    /// and logs it, so an undocumented value can be discovered then pinned.
    pub allowed_redirect_uris: Vec<String>,
}

impl OAuthConfig {
    pub(crate) fn issuer(&self) -> String {
        self.public_url.trim_end_matches('/').to_string()
    }

    /// Signing key for tokens, derived from the client secret so that tokens
    /// survive a restart without requiring another configured value. Rotating
    /// the secret invalidates every outstanding token, which is the behaviour
    /// you want from a rotation.
    fn signing_key(&self) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(b"agentmcp/token-signing/v1");
        hasher.update(self.client_secret.as_bytes());
        hasher.finalize().to_vec()
    }
}

/// An issued-but-unredeemed authorization code.
#[derive(Debug, Clone)]
struct PendingCode {
    redirect_uri: String,
    /// PKCE challenge, if the client sent one. OAuth 2.1 requires clients to
    /// use PKCE; we verify whatever we are given rather than assuming.
    code_challenge: Option<String>,
    expires_at: SystemTime,
}

#[derive(Debug, Default)]
struct Attempts {
    failures: u32,
    locked_until: Option<SystemTime>,
}

pub struct AuthState {
    config: OAuthConfig,
    codes: Mutex<HashMap<String, PendingCode>>,
    attempts: Mutex<HashMap<IpAddr, Attempts>>,
    /// Set on the first authorize request when no allow-list was configured, so
    /// the value can be reported and then pinned.
    learned_redirect: Mutex<Option<String>>,
}

impl AuthState {
    pub fn new(config: OAuthConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            codes: Mutex::new(HashMap::new()),
            attempts: Mutex::new(HashMap::new()),
            learned_redirect: Mutex::new(None),
        })
    }

    /// Whether a redirect URI may receive an authorization code.
    ///
    /// Google does not document the value Spark uses with manually supplied
    /// credentials, so an empty allow-list learns the first one rather than
    /// guessing wrong and failing with an opaque error.
    fn redirect_allowed(&self, uri: &str) -> bool {
        if !self.config.allowed_redirect_uris.is_empty() {
            return self
                .config
                .allowed_redirect_uris
                .iter()
                .any(|allowed| allowed == uri);
        }

        let mut learned = self
            .learned_redirect
            .lock()
            .expect("learned mutex poisoned");
        match learned.as_deref() {
            Some(seen) => seen == uri,
            None => {
                tracing::warn!(
                    "accepting redirect_uri {uri:?} because server.oauth.allowed_redirect_uris \
                     is empty. Pin it now:\n\n    \
                     [server.oauth]\n    allowed_redirect_uris = [\"{uri}\"]\n"
                );
                *learned = Some(uri.to_string());
                true
            }
        }
    }

    /// `Some(response)` means the caller should return it and stop.
    fn check_lockout(&self, ip: IpAddr) -> Option<Response> {
        let mut attempts = self.attempts.lock().expect("attempts mutex poisoned");
        let entry = attempts.entry(ip).or_default();

        if let Some(until) = entry.locked_until {
            if SystemTime::now() < until {
                return Some(
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        "Too many failed attempts. Try again later.",
                    )
                        .into_response(),
                );
            }
            // Lockout expired — start over.
            *entry = Attempts::default();
        }
        None
    }

    fn record_failure(&self, ip: IpAddr) {
        let mut attempts = self.attempts.lock().expect("attempts mutex poisoned");
        let entry = attempts.entry(ip).or_default();
        entry.failures += 1;

        if entry.failures >= MAX_ATTEMPTS {
            entry.locked_until = Some(SystemTime::now() + LOCKOUT);
            tracing::warn!(
                "locking out {ip} after {} failed passphrase attempts",
                entry.failures
            );
        }
    }

    fn record_success(&self, ip: IpAddr) {
        self.attempts
            .lock()
            .expect("attempts mutex poisoned")
            .remove(&ip);
    }
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct TokenClaims {
    /// "access" or "refresh" — a refresh token must not be usable as a bearer.
    kind: String,
    client_id: String,
    exp: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the Unix epoch")
        .as_secs()
}

fn sign(key: &[u8], payload: &[u8]) -> String {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(payload);
    B64.encode(mac.finalize().into_bytes())
}

fn mint_token(config: &OAuthConfig, kind: &str, ttl: Duration) -> String {
    let claims = TokenClaims {
        kind: kind.to_string(),
        client_id: config.client_id.clone(),
        exp: now_secs() + ttl.as_secs(),
    };
    let payload = serde_json::to_vec(&claims).expect("claims always serialize");
    let encoded = B64.encode(&payload);
    let signature = sign(&config.signing_key(), encoded.as_bytes());
    format!("{encoded}.{signature}")
}

/// Verify a token's signature, kind and expiry. Returns the client it was issued
/// to, which is checked against the configured client so that rotating
/// `client_id` also invalidates old tokens.
fn verify_token(config: &OAuthConfig, token: &str, expected_kind: &str) -> bool {
    let Some((encoded, signature)) = token.split_once('.') else {
        return false;
    };

    let expected = sign(&config.signing_key(), encoded.as_bytes());
    // Constant time: a byte-by-byte comparison would let an attacker recover a
    // valid signature from response timing.
    if expected.as_bytes().ct_eq(signature.as_bytes()).unwrap_u8() != 1 {
        return false;
    }

    let Ok(payload) = B64.decode(encoded) else {
        return false;
    };
    let Ok(claims) = serde_json::from_slice::<TokenClaims>(&payload) else {
        return false;
    };

    claims.kind == expected_kind && claims.client_id == config.client_id && claims.exp > now_secs()
}

fn random_token() -> String {
    // ThreadRng is a CSPRNG seeded from OS entropy — appropriate for values an
    // attacker must not be able to predict.
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes[..]);
    B64.encode(bytes)
}

// ---------------------------------------------------------------------------
// Endpoints
// ---------------------------------------------------------------------------

pub fn router(state: Arc<AuthState>) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata),
        )
        .route(
            "/oauth/authorize",
            get(authorize_form).post(authorize_submit),
        )
        .route("/oauth/token", post(token))
        .with_state(state)
}

/// RFC 9728. Tells a client which authorization server guards this resource.
async fn protected_resource_metadata(State(state): State<Arc<AuthState>>) -> impl IntoResponse {
    let issuer = state.config.issuer();
    Json(json!({
        "resource": format!("{issuer}/mcp"),
        "authorization_servers": [issuer],
        "bearer_methods_supported": ["header"],
    }))
}

/// RFC 8414. Advertises the endpoints below.
async fn authorization_server_metadata(State(state): State<Arc<AuthState>>) -> impl IntoResponse {
    let issuer = state.config.issuer();
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/oauth/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["client_secret_post", "client_secret_basic"],
        // Deliberately absent: registration_endpoint. Registration is closed,
        // and advertising it would invite clients to try.
    }))
}

#[derive(Debug, Deserialize)]
pub struct AuthorizeQuery {
    client_id: Option<String>,
    redirect_uri: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    response_type: Option<String>,
}

/// Reject anything malformed *before* rendering a passphrase prompt, so an
/// attacker with a bad client_id never sees a form worth attacking.
//
// clippy::result_large_err: the Err *is* the HTTP response we are about to
// return, so boxing it would allocate on the way to being dropped.
#[allow(clippy::result_large_err)]
fn validate_authorize(
    state: &AuthState,
    q: &AuthorizeQuery,
) -> Result<(String, Option<String>), Response> {
    let bad =
        |msg: &str| -> Response { (StatusCode::BAD_REQUEST, msg.to_string()).into_response() };

    if q.response_type.as_deref() != Some("code") {
        return Err(bad("unsupported response_type; only \"code\" is supported"));
    }
    if q.client_id.as_deref() != Some(state.config.client_id.as_str()) {
        return Err(bad("unknown client_id"));
    }

    let Some(redirect_uri) = q.redirect_uri.clone() else {
        return Err(bad("redirect_uri is required"));
    };
    if !state.redirect_allowed(&redirect_uri) {
        tracing::warn!("refused authorize with unlisted redirect_uri {redirect_uri:?}");
        return Err(bad("redirect_uri is not allowed"));
    }

    // OAuth 2.1 removes `plain`; accepting it would silently weaken PKCE.
    if let Some(method) = &q.code_challenge_method
        && method != "S256"
    {
        return Err(bad("only S256 is supported for code_challenge_method"));
    }

    Ok((redirect_uri, q.code_challenge.clone()))
}

async fn authorize_form(
    State(state): State<Arc<AuthState>>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    Query(q): Query<AuthorizeQuery>,
) -> Response {
    if let Some(rejection) = state.check_lockout(peer.ip()) {
        return rejection;
    }

    let (redirect_uri, _) = match validate_authorize(&state, &q) {
        Ok(v) => v,
        Err(rejection) => return rejection,
    };

    Html(consent_page(
        &state.config.client_id,
        &redirect_uri,
        &q,
        None,
    ))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct AuthorizeSubmit {
    passphrase: String,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    response_type: Option<String>,
}

async fn authorize_submit(
    State(state): State<Arc<AuthState>>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    Form(form): Form<AuthorizeSubmit>,
) -> Response {
    if let Some(rejection) = state.check_lockout(peer.ip()) {
        return rejection;
    }

    let q = AuthorizeQuery {
        client_id: form.client_id,
        redirect_uri: form.redirect_uri,
        state: form.state,
        code_challenge: form.code_challenge,
        code_challenge_method: form.code_challenge_method,
        response_type: form.response_type,
    };

    let (redirect_uri, code_challenge) = match validate_authorize(&state, &q) {
        Ok(v) => v,
        Err(rejection) => return rejection,
    };

    let supplied = form.passphrase.as_bytes();
    let expected = state.config.passphrase.as_bytes();
    // Length must be compared separately; ct_eq requires equal-length inputs.
    let ok = supplied.len() == expected.len() && supplied.ct_eq(expected).unwrap_u8() == 1;

    if !ok {
        state.record_failure(peer.ip());
        tracing::warn!("failed passphrase attempt from {}", peer.ip());
        return Html(consent_page(
            &state.config.client_id,
            &redirect_uri,
            &q,
            Some("Incorrect passphrase."),
        ))
        .into_response();
    }

    state.record_success(peer.ip());

    let code = random_token();
    state.codes.lock().expect("codes mutex poisoned").insert(
        code.clone(),
        PendingCode {
            redirect_uri: redirect_uri.clone(),
            code_challenge,
            expires_at: SystemTime::now() + CODE_TTL,
        },
    );

    tracing::info!("issued authorization code to {redirect_uri}");

    let mut location = format!(
        "{}{}code={}",
        redirect_uri,
        if redirect_uri.contains('?') { '&' } else { '?' },
        urlencoding::encode(&code)
    );
    if let Some(s) = &q.state {
        location.push_str(&format!("&state={}", urlencoding::encode(s)));
    }

    Redirect::to(&location).into_response()
}

#[derive(Debug, Deserialize)]
pub struct TokenRequest {
    grant_type: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
}

fn token_error(status: StatusCode, code: &str, description: &str) -> Response {
    (
        status,
        Json(json!({ "error": code, "error_description": description })),
    )
        .into_response()
}

async fn token(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    Form(req): Form<TokenRequest>,
) -> Response {
    // Credentials may arrive in the body or as HTTP Basic; both are advertised.
    let (client_id, client_secret) = match basic_auth(&headers) {
        Some(pair) => pair,
        None => (
            req.client_id.clone().unwrap_or_default(),
            req.client_secret.clone().unwrap_or_default(),
        ),
    };

    let id_ok = client_id
        .as_bytes()
        .ct_eq(state.config.client_id.as_bytes());
    let secret_ok = client_secret.len() == state.config.client_secret.len()
        && client_secret
            .as_bytes()
            .ct_eq(state.config.client_secret.as_bytes())
            .unwrap_u8()
            == 1;

    if id_ok.unwrap_u8() != 1 || !secret_ok {
        tracing::warn!("token request with bad client credentials");
        return token_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "client authentication failed",
        );
    }

    match req.grant_type.as_deref() {
        Some("authorization_code") => authorization_code_grant(&state, &req),
        Some("refresh_token") => refresh_token_grant(&state, &req),
        other => token_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            &format!("unsupported grant_type {other:?}"),
        ),
    }
}

fn authorization_code_grant(state: &AuthState, req: &TokenRequest) -> Response {
    let Some(code) = req.code.as_deref() else {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code is required",
        );
    };

    // Removed on first use: an authorization code is single-use, and replaying
    // one must not yield a second token.
    let pending = state
        .codes
        .lock()
        .expect("codes mutex poisoned")
        .remove(code);

    let Some(pending) = pending else {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "unknown, expired, or already-used code",
        );
    };

    if SystemTime::now() > pending.expires_at {
        return token_error(StatusCode::BAD_REQUEST, "invalid_grant", "code has expired");
    }

    // The redirect_uri must match the one the code was issued for.
    if let Some(sent) = req.redirect_uri.as_deref()
        && sent != pending.redirect_uri
    {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "redirect_uri does not match the authorization request",
        );
    }

    if let Some(challenge) = &pending.code_challenge {
        let Some(verifier) = req.code_verifier.as_deref() else {
            return token_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "code_verifier is required because the authorization request used PKCE",
            );
        };

        let digest = Sha256::digest(verifier.as_bytes());
        if B64
            .encode(digest)
            .as_bytes()
            .ct_eq(challenge.as_bytes())
            .unwrap_u8()
            != 1
        {
            return token_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "code_verifier does not match code_challenge",
            );
        }
    }

    tracing::info!("issued access token");
    issue_tokens(&state.config)
}

fn refresh_token_grant(state: &AuthState, req: &TokenRequest) -> Response {
    let Some(token) = req.refresh_token.as_deref() else {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "refresh_token is required",
        );
    };

    if !verify_token(&state.config, token, "refresh") {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token is invalid or expired",
        );
    }

    tracing::info!("refreshed access token");
    issue_tokens(&state.config)
}

fn issue_tokens(config: &OAuthConfig) -> Response {
    Json(json!({
        "access_token": mint_token(config, "access", ACCESS_TOKEN_TTL),
        "token_type": "Bearer",
        "expires_in": ACCESS_TOKEN_TTL.as_secs(),
        "refresh_token": mint_token(config, "refresh", REFRESH_TOKEN_TTL),
    }))
    .into_response()
}

fn basic_auth(headers: &HeaderMap) -> Option<(String, String)> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = value.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (id, secret) = decoded.split_once(':')?;
    Some((
        urlencoding::decode(id).ok()?.into_owned(),
        urlencoding::decode(secret).ok()?.into_owned(),
    ))
}

// ---------------------------------------------------------------------------
// Guarding /mcp
// ---------------------------------------------------------------------------

/// Whether a request carries a valid access token.
pub fn authorize_request(state: &AuthState, headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(token) = value.strip_prefix("Bearer ") else {
        return false;
    };
    verify_token(&state.config, token.trim(), "access")
}

/// The 401 a client gets when it has no usable token. The `resource_metadata`
/// hint is what lets Spark discover how to authenticate rather than simply fail.
pub fn unauthorized(state: &AuthState) -> Response {
    let issuer = state.config.issuer();
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            format!(
                "Bearer realm=\"agentmcp\", resource_metadata=\"{issuer}/.well-known/oauth-protected-resource\""
            ),
        )],
        Json(json!({ "error": "invalid_token" })),
    )
        .into_response()
}

fn consent_page(
    client_id: &str,
    redirect_uri: &str,
    q: &AuthorizeQuery,
    error: Option<&str>,
) -> String {
    let hidden = |name: &str, value: &Option<String>| -> String {
        match value {
            Some(v) => format!(
                r#"<input type="hidden" name="{name}" value="{}">"#,
                html_escape(v)
            ),
            None => String::new(),
        }
    };

    let error_html = match error {
        Some(message) => format!(r#"<p class="error">{}</p>"#, html_escape(message)),
        None => String::new(),
    };

    // The redirect_uri is shown prominently: it is where the authorization code
    // will be delivered, and therefore the one detail that reveals a request
    // that did not come from your own client.
    format!(
        r#"<!doctype html>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Authorize access — agentmcp</title>
<style>
  body {{ font-family: system-ui, sans-serif; max-width: 34rem; margin: 4rem auto;
         padding: 0 1.5rem; line-height: 1.5; color: #1a1a1a; }}
  dl {{ background: #f5f5f4; padding: 1rem 1.25rem; border-radius: .5rem; }}
  dt {{ font-size: .8rem; text-transform: uppercase; letter-spacing: .04em; color: #666; }}
  dd {{ margin: .15rem 0 .9rem; font-family: ui-monospace, monospace; word-break: break-all; }}
  dd:last-child {{ margin-bottom: 0; }}
  input[type=password] {{ width: 100%; padding: .6rem; font-size: 1rem;
                          border: 1px solid #bbb; border-radius: .35rem; }}
  button {{ margin-top: 1rem; padding: .6rem 1.4rem; font-size: 1rem; border: 0;
            border-radius: .35rem; background: #1a1a1a; color: #fff; cursor: pointer; }}
  .error {{ color: #b00020; font-weight: 600; }}
  .warn {{ font-size: .9rem; color: #666; border-left: 3px solid #ddd; padding-left: .8rem; }}
</style>
<h1>Authorize access</h1>
<p>A client is asking to use your agent.</p>
<dl>
  <dt>Client</dt><dd>{client}</dd>
  <dt>Authorization code will be sent to</dt><dd>{redirect}</dd>
</dl>
<p class="warn">If you did not start this, or that address is not your client, close this page.</p>
{error_html}
<form method="post">
  {c_id}{r_uri}{st}{cc}{ccm}{rt}
  <label for="p">Passphrase</label>
  <input id="p" type="password" name="passphrase" autocomplete="off" autofocus required>
  <button type="submit">Approve</button>
</form>
"#,
        client = html_escape(client_id),
        redirect = html_escape(redirect_uri),
        c_id = hidden("client_id", &q.client_id),
        r_uri = hidden("redirect_uri", &q.redirect_uri),
        st = hidden("state", &q.state),
        cc = hidden("code_challenge", &q.code_challenge),
        ccm = hidden("code_challenge_method", &q.code_challenge_method),
        rt = hidden("response_type", &q.response_type),
    )
}

/// Escape values that reach the consent page. `redirect_uri` in particular is
/// attacker-controlled, and reflecting it raw would be a stored XSS on the one
/// page where a passphrase is typed.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> OAuthConfig {
        OAuthConfig {
            client_id: "gemini-spark".into(),
            client_secret: "shhh".into(),
            passphrase: "open sesame".into(),
            public_url: "https://tunnel.example".into(),
            allowed_redirect_uris: vec![],
        }
    }

    #[test]
    fn a_minted_access_token_verifies() {
        let c = config();
        let token = mint_token(&c, "access", ACCESS_TOKEN_TTL);
        assert!(verify_token(&c, &token, "access"));
    }

    #[test]
    fn a_refresh_token_is_not_accepted_as_a_bearer() {
        let c = config();
        let refresh = mint_token(&c, "refresh", REFRESH_TOKEN_TTL);
        assert!(
            !verify_token(&c, &refresh, "access"),
            "a refresh token used as a bearer would bypass the shorter access lifetime"
        );
    }

    #[test]
    fn an_expired_token_is_rejected() {
        let c = config();
        let token = mint_token(&c, "access", Duration::from_secs(0));
        assert!(!verify_token(&c, &token, "access"));
    }

    #[test]
    fn a_tampered_payload_is_rejected() {
        let c = config();
        let token = mint_token(&c, "access", ACCESS_TOKEN_TTL);
        let (_, signature) = token.split_once('.').unwrap();

        // Re-sign nothing: swap the payload but keep the original signature.
        let forged_payload = B64.encode(
            serde_json::to_vec(&TokenClaims {
                kind: "access".into(),
                client_id: "gemini-spark".into(),
                exp: now_secs() + 99999,
            })
            .unwrap(),
        );
        let forged = format!("{forged_payload}.{signature}");
        assert!(!verify_token(&c, &forged, "access"));
    }

    #[test]
    fn rotating_the_client_secret_invalidates_old_tokens() {
        let c = config();
        let token = mint_token(&c, "access", ACCESS_TOKEN_TTL);

        let rotated = OAuthConfig {
            client_secret: "different".into(),
            ..config()
        };
        assert!(
            !verify_token(&rotated, &token, "access"),
            "rotating the secret must be an effective revocation"
        );
    }

    #[test]
    fn html_escaping_neutralises_a_hostile_redirect_uri() {
        let hostile = "https://evil.example/\"><script>alert(1)</script>";
        let escaped = html_escape(hostile);
        assert!(!escaped.contains("<script>"), "got {escaped}");
        assert!(!escaped.contains('"'), "got {escaped}");
    }

    #[test]
    fn an_empty_allow_list_learns_one_redirect_then_pins_it() {
        let state = AuthState::new(config());
        assert!(state.redirect_allowed("https://a.example/cb"));
        assert!(
            state.redirect_allowed("https://a.example/cb"),
            "the learned value keeps working"
        );
        assert!(
            !state.redirect_allowed("https://evil.example/cb"),
            "a second, different redirect must not be accepted"
        );
    }

    #[test]
    fn a_configured_allow_list_admits_only_listed_uris() {
        let state = AuthState::new(OAuthConfig {
            allowed_redirect_uris: vec!["https://good.example/cb".into()],
            ..config()
        });
        assert!(state.redirect_allowed("https://good.example/cb"));
        assert!(!state.redirect_allowed("https://good.example/cb2"));
        assert!(!state.redirect_allowed("https://evil.example/cb"));
    }

    #[test]
    fn lockout_engages_after_repeated_failures() {
        let state = AuthState::new(config());
        let ip: IpAddr = "203.0.113.9".parse().unwrap();

        for _ in 0..MAX_ATTEMPTS {
            assert!(state.check_lockout(ip).is_none());
            state.record_failure(ip);
        }
        assert!(
            state.check_lockout(ip).is_some(),
            "a public passphrase prompt must not allow unlimited guessing"
        );
    }

    #[test]
    fn a_success_clears_earlier_failures() {
        let state = AuthState::new(config());
        let ip: IpAddr = "203.0.113.10".parse().unwrap();

        state.record_failure(ip);
        state.record_failure(ip);
        state.record_success(ip);

        for _ in 0..MAX_ATTEMPTS - 1 {
            state.record_failure(ip);
        }
        assert!(
            state.check_lockout(ip).is_none(),
            "the counter should have restarted after the success"
        );
    }
}
