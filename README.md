# agentmcp

Expose an external agent service as an MCP server, so other agents can talk to it.

`agentmcp` runs no model and owns no prompt. It is an adapter: MCP on the side facing
other agents, an agent service's HTTP API on the side facing the agent. The shipped
backend targets [Hermes-Agent](https://hermes-agent.nousresearch.com/docs).

```
 Claude Code / other MCP agents
        │  MCP (stdio | streamable HTTP)
        ▼
 ┌──────────────────────────────┐
 │ agentmcp                     │
 │   4 tools, 2 resources       │
 │        │ AgentBackend trait  │
 │   ┌────┴─────┬────────────┐  │
 │   HermesBackend   MockBackend│
 └───────┼──────────────────────┘
         │ HTTP + Bearer
         ▼
 Hermes-Agent gateway :8642
```

## Try it in ten seconds

No Hermes install required — `--mock` swaps in an in-process agent:

```sh
cargo run -- --mock
```

That serves MCP on stdio. To see it answer, point any MCP client at it, or drive it by
hand:

```sh
printf '%s\n' \
 '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28","capabilities":{},"clientInfo":{"name":"demo","version":"1"}}}' \
 '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
 '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
 | cargo run --quiet -- --mock 2>/dev/null
```

## Against a real Hermes agent

Generate a config file and edit it:

```sh
agentmcp --init-config agentmcp.toml
```

For a **remote** gateway, the minimum is a URL and a key:

```toml
[agent.hermes]
base_url = "https://hermes.example.com"
api_key_env = "HERMES_API_KEY"      # read from the environment, not the file
```

```sh
export HERMES_API_KEY=your-secret-key
agentmcp --config agentmcp.toml
```

For a **local** gateway, enable its API server in `~/.hermes/.env`
(`API_SERVER_ENABLED=true`, `API_SERVER_KEY=...`), run `hermes gateway`, and point
`base_url` at `http://127.0.0.1:8642`.

> Hermes binds `API_SERVER_HOST=127.0.0.1` by default, which refuses remote
> connections. A remote gateway has to be bound and reachable on an external
> interface — that's the most common cause of a connection that times out.

`agentmcp` probes the gateway at startup and refuses to launch if it can't reach it —
a dead upstream is a configuration problem, and configuration problems should be loud.
Pass `--no-health-check` to start anyway.

## Configuration

Settings come from a TOML file, environment variables, and flags. Precedence, highest
first: **flags → environment → config file → defaults**.

The file is looked up at `./agentmcp.toml`, then `~/.config/agentmcp/config.toml`, or
wherever `--config` points. An explicitly named `--config` that doesn't exist is an
error; a missing file at a default location is not.

See [`agentmcp.example.toml`](agentmcp.example.toml) for the annotated full set. In
brief:

| Setting | Flag | Env | Default |
|---|---|---|---|
| `server.transport` | `--stdio` / `--http` | — | `stdio` |
| `server.http_addr` | `--http ADDR` | — | — |
| `server.health_check` | `--no-health-check` | — | `true` |
| `server.allowed_hosts` | `--allow-any-host` | — | loopback only |
| `agent.backend` | `--mock` | — | `hermes` |
| `agent.hermes.base_url` | `--hermes-url` | `HERMES_BASE_URL` | `http://127.0.0.1:8642` |
| `agent.hermes.model` | `--hermes-model` | `HERMES_MODEL` | `hermes-agent` |
| `agent.hermes.timeout_secs` | `--timeout` | `AGENTMCP_TIMEOUT` | `300` |
| `agent.hermes.connect_timeout_secs` | — | — | `10` |
| `agent.hermes.headers` | — | — | none |

An unrecognised key is an error rather than being silently ignored — a setting that
looks applied but isn't is the worst outcome.

### Supplying the API key

Three options, in the file. Pick one:

| Field | Reads from | Best for |
|---|---|---|
| `api_key_env` | an environment variable | containers, CI, the default choice |
| `api_key_file` | a file's contents | secrets managers, mounted secrets |
| `api_key` | the file itself | quick local experiments only |

`api_key_file` resolves relative paths against the **config file**, not the working
directory, so the config keeps working from anywhere. `--hermes-key` and
`HERMES_API_KEY` both override the file.

Two things `agentmcp` warns about at startup: a config file holding a literal
`api_key` that other users can read, and a bearer token about to travel over
plaintext `http://` to a non-loopback host.

### Fronting proxies

If a reverse proxy or API gateway sits in front of a remote Hermes, its headers go on
every request — health probe included:

```toml
[agent.hermes.headers]
X-Tenant-Id = "acme"
CF-Access-Client-Id = "..."
```

## Wiring into Claude Code

```json
{
  "mcpServers": {
    "agentmcp": {
      "command": "/absolute/path/to/agentmcp",
      "args": ["--config", "/absolute/path/to/agentmcp.toml"],
      "env": { "HERMES_API_KEY": "your-secret-key" }
    }
  }
}
```

Use an absolute `--config` path: Claude Code does not launch the server from your
project directory, so a relative path won't resolve the way you expect.

## What it exposes

### Tools

| Tool | Purpose |
|---|---|
| `ask_agent(task, system?)` | One question, one answer. No session created. |
| `start_session(system?, title?)` | Open a conversation; returns a `session_id`. |
| `send_message(session_id, message)` | One turn in an open conversation. |
| `end_session(session_id)` | Close it. Idempotent. |

### Resources

| URI | Contents |
|---|---|
| `agent://sessions` | Every open session, as JSON. |
| `agent://session/{id}` | That session's full transcript, including the agent's own tool calls. |

Backend failures come back as MCP **tool errors**, never protocol faults — a failed
agent call must not tear down the caller's connection. Three cases get specific,
actionable text: gateway unreachable (local and remote get different advice — you
can't `hermes gateway` a host you're only a client of), bad key (names the env var),
and Hermes's concurrent-run cap (says it's retryable).

## Transports

```sh
agentmcp                        # stdio (default)
agentmcp --http 127.0.0.1:8080  # streamable HTTP at /mcp
```

Both wrap the same handler; the choice is one `match` in `main.rs`.

### Serving clients on other machines

HTTP mode validates the inbound `Host` header and accepts only loopback names by
default. Binding `0.0.0.0` is therefore not enough on its own: the listener accepts
the connection and the `Host` check then returns `403 Forbidden: Host header is not
allowed`. agentmcp warns at startup when the bind address and the policy disagree.

To serve remote clients, either accept any `Host`:

```sh
agentmcp --http 0.0.0.0:8080 --allow-any-host
```

```toml
[server]
allowed_hosts = []      # empty list = accept any Host
```

or name the authorities the server is reached by, which keeps the guard on:

```toml
[server]
allowed_hosts = ["agentmcp.internal", "10.0.0.7:8080"]
```

The check defends against DNS rebinding — a web page the user visits resolving a name
to 127.0.0.1 and driving their local MCP server. The browser sends the attacker's name
as `Host`, so validating it rejects the request. That threat is browser-specific and
says nothing about a server you deliberately publish; the naming form above is the
middle ground if you want it for a LAN deployment.

Note that turning it off does not add authentication — agentmcp has none, so anything
that can reach the port can drive your agent. Put it behind a reverse proxy, a VPN, or
a firewall rule if the network is not already trusted.

Logs go to stderr on both transports, because on stdio stdout carries the protocol.
Control verbosity with `RUST_LOG=agentmcp=debug`.

## Testing a running server — `agentmcp-probe`

A second binary that launches the real `agentmcp` (or dials a running one) and drives
it over MCP as an ordinary client. The integration tests build the handler in-process;
this doesn't — it covers argument parsing, config resolution, transport wiring, process
startup, and whether the binary you actually ship works.

```sh
cargo build
./target/debug/agentmcp-probe --expect-mock
```

```
agentmcp-probe -> spawned ./target/debug/agentmcp --mock

  OK  server identifies itself                                 0ms
  OK  declares tools and resources capabilities                0ms
  OK  advertises exactly the four expected tools               1ms
  OK  a session carries context across turns                   0ms
  OK  the transcript records both turns                        0ms
  OK  a bad session is a tool error, not a dropped connection  0ms
  ...

14 passed, 0 failed, 0 skipped
```

Exits 0 when everything passes and 1 otherwise, so it drops into CI unchanged.

### Pointing it somewhere

```sh
# spawn with your own config (note the trailing --)
agentmcp-probe -- --config prod.toml

# connect to a server that is already running
agentmcp-probe --http http://127.0.0.1:8080/mcp

# validate a deployment without spending agent turns
agentmcp-probe --skip-agent-calls -- --config prod.toml

# machine-readable
agentmcp-probe --json -- --config prod.toml
```

| Flag | Effect |
|---|---|
| `--spawn PATH` | Binary to launch (default `./target/debug/agentmcp`) |
| `--http URL` | Dial a running server instead of launching one |
| `-- ARGS...` | Arguments for the spawned binary (default `--mock`) |
| `--expect-mock` | Also assert the mock's exact replies |
| `--skip-agent-calls` | Skip checks that cost agent turns |
| `--json` | JSON report instead of the check list |

### Two design notes

Content assertions are **structural by default** — a reply is non-empty, a transcript
grew, turn 2 followed turn 1 — so the same suite passes against a real agent whose
wording varies run to run. `--expect-mock` adds the exact-echo assertions that only
hold for the mock.

The spawned server's stderr is **captured, not inherited**, and printed only when a
check fails. Interleaved log lines would otherwise make the report unreadable; on
failure, that output is usually the most useful thing on screen:

```
$ agentmcp-probe -- --config bad.toml

Server output:
  INFO agentmcp: backend: Hermes-Agent at https://nonexistent.invalid
  Error: Could not reach the Hermes agent service at https://nonexistent.invalid/health.
  Check that the host is correct and reachable from here (DNS, VPN, firewall)...
```

## OAuth — connecting Gemini Spark

Spark will not send a plain bearer token. It speaks OAuth 2.1 and expects the MCP
server itself to be the authorization server, so agentmcp implements one — scoped to a
single pre-registered client rather than a general-purpose identity provider.

```toml
[server]
transport = "http"
http_addr = "127.0.0.1:8080"

[server.oauth]
client_id     = "gemini-spark"
client_secret = "a-long-random-string"      # paste the same pair into Spark
passphrase    = "another-long-random-string" # typed once in the browser
public_url    = "https://your-tunnel.example"
```

Then in the Gemini app: **Settings → Connected Apps → Custom apps for Spark → Add a
custom app**, enter `https://your-tunnel.example/mcp`, and under **Advanced features →
Show more** enter the same `client_id` and `client_secret`.

`public_url` is the externally reachable address — your tunnel hostname, *not* the bind
address. Everything published in discovery metadata derives from it, so a wrong value
sends Spark to the wrong host.

### What is and isn't protected

| Path | Who can use it |
|---|---|
| `/mcp` | valid access token only |
| `POST /oauth/token` | requires `client_secret` |
| `GET /oauth/authorize` | requires the passphrase; the code only ever goes to the pinned redirect URI |
| `POST /oauth/register` | **does not exist** |
| `/.well-known/*` | public — endpoint URLs only |

The two metadata documents must answer unauthenticated, because Spark reads them
before it holds any credential. They disclose endpoint URLs and nothing else — no
secrets, no tool inventory, no agent access.

**There is deliberately no dynamic client registration.** Leaving it open would let
anyone who finds the URL register a client with their own `redirect_uri` and phish an
authorization code out of the consent screen. Spark accepts manually supplied
credentials, so the open path is unnecessary.

### The redirect URI

Google does not document the value Spark uses with manual credentials. Rather than
guess, agentmcp accepts the first one it sees, logs it, and refuses anything else
afterwards. Connect once, then pin it:

```toml
[server.oauth]
allowed_redirect_uris = ["https://vertexaisearch.cloud.google.com/oauth-redirect"]
```

### Security properties

The passphrase is the real boundary — the token check on `/mcp` is only as strong as
the thing that issues tokens. Five failed attempts locks that source IP out for fifteen
minutes, and the consent page shows the `redirect_uri` prominently so a request that
didn't come from your own client is visible.

Access tokens last an hour, refresh tokens thirty days, and both are HMAC-signed with a
key derived from `client_secret` — so they survive a restart, and **rotating
`client_secret` immediately invalidates every outstanding token.** Authorization codes
are single-use and expire in two minutes. PKCE is verified when the client sends a
challenge; only `S256` is accepted, since OAuth 2.1 removes `plain`.

Omit `[server.oauth]` entirely and the HTTP transport serves unauthenticated, as
before — fine on loopback, not through a tunnel. agentmcp warns at startup in that case.

### Testing it

`agentmcp-probe` takes a token, so you can exercise the whole MCP surface through a
protected server:

```sh
agentmcp-probe --http https://your-tunnel.example/mcp --token "$ACCESS_TOKEN"
```

## Targeting a different agent service

Implement `AgentBackend` (`src/backend/mod.rs`) — seven methods — and construct it in
`main.rs`. Nothing above the trait knows what Hermes is, so no other file changes.
`MockBackend` is the smallest worked example.

## Known limitation: no streaming progress

MCP tool calls are request/response and Hermes's session-chat endpoint is synchronous,
so a long agent run blocks the tool call and the caller sees nothing until it finishes.
The `--timeout` is the only guard.

Fixing this properly means moving to Hermes's Runs API (`POST /v1/runs` plus an SSE
event stream) and relaying progress as MCP notifications. That's a substantially larger
build and deliberately out of scope here.

## Development

```sh
cargo test      # 64 distinct tests
cargo clippy --all-targets
cargo fmt
```

(The shared unit tests are compiled into each test binary via the `#[path]` includes,
so `cargo test` reports more executions than distinct tests.)

Four test binaries, each pinning a different boundary:

- `tests/hermes_backend.rs` — the Hermes wire contract, via `wiremock`. If Hermes
  changes its API, these fail with a diff instead of the breakage surfacing as an
  empty reply in production.
- `tests/mcp_surface.rs` — a real MCP client over an in-memory pipe: tool schemas,
  resources, and the error channel.
- `tests/http_transport.rs` — the same, over a real socket, so a transport-wiring
  mistake can't hide behind the in-memory tests.
- `tests/config_file.rs` — parsing, precedence, and secret indirection, ending with a
  test that a configured header actually reaches the wire. A config system that parses
  correctly but doesn't affect the request is worse than none.

A skill file for agents that call this server — when to use `ask_agent` versus a
session, how to read transcripts, and what its failure modes mean — is in
[`SKILL.md`](SKILL.md). Copy it to `~/.claude/skills/agentmcp/SKILL.md` to install it.

Design notes and the reasoning behind the endpoint mapping:
[`docs/superpowers/specs/2026-07-31-agentmcp-design.md`](docs/superpowers/specs/2026-07-31-agentmcp-design.md).
