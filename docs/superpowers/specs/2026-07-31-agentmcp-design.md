# agentmcp — design

*2026-07-31*

## Problem

Expose an existing agent service over MCP, so that other agents — Claude Code and
anything else speaking the protocol — can use it as a tool, both for one-off questions
and for multi-turn conversations.

The agent is **not ours to implement**. It is an external service (Hermes-Agent). That
constraint shapes everything below: `agentmcp` runs no model, owns no prompt, and holds
no conversation state.

## Shape

An adapter with a trait at its waist.

```
 MCP clients
    │  stdio | streamable HTTP
    ▼
 AgentMcpServer      4 tools, 2 resources
    │  AgentBackend
    ├── HermesBackend   HTTP + Bearer
    └── MockBackend     in-process
```

Everything above `AgentBackend` is written against seven methods and knows nothing
about Hermes. Targeting a different agent service is one new `impl` and one line in
`main.rs`.

## Endpoint mapping

The load-bearing decision. Hermes ships a REST Sessions API that maps almost 1:1 onto
the tool surface, which means we store no conversation state at all:

| MCP surface | Hermes call |
|---|---|
| `ask_agent(task, system?)` | `POST /v1/chat/completions` — stateless, no session created |
| `start_session(system?, title?)` | `POST /api/sessions` |
| `send_message(session_id, message)` | `POST /api/sessions/{id}/chat` |
| `end_session(session_id)` | `DELETE /api/sessions/{id}` |
| `agent://sessions` | `GET /api/sessions` |
| `agent://session/{id}` | `GET /api/sessions/{id}/messages` |

### Why not the alternatives

**`/v1/responses` with `previous_response_id`** also gives server-side state, but caps
at 100 stored responses with LRU eviction, and offers no transcript or session-list
endpoint — we would have to synthesize both resources ourselves.

**Client-side history against `/v1/chat/completions`** is worse still: it re-owns the
state we just decided Hermes should keep, creating two sources of truth for the same
transcript.

The cost of the choice: `/api/sessions/*` is Hermes-specific, not OpenAI-compatible.
That is precisely what the trait absorbs — a future `OpenAiCompatBackend` would emulate
sessions client-side and nothing above the trait would change.

## Configuration

The agent service runs somewhere else, so the things that must be configured are a URL
you actually have to type, a credential that should not sit in shell history, and
possibly headers for whatever fronts it. Flags alone don't cover that, so settings
resolve from a TOML file, environment variables, and flags — in that order of
increasing precedence.

Making the file win over flag *defaults* requires that no flag carry a clap-level
default: with one, "the user passed the default" is indistinguishable from "the user
passed nothing", and the file could never take effect. So every overridable flag is an
`Option<T>` and defaults apply after the merge.

Three decisions worth recording:

- **`deny_unknown_fields`.** A mistyped key is an error, not a silent no-op. A setting
  that looks applied but isn't is the worst failure mode a config system has.
- **Three ways to supply the key** — `api_key_env`, `api_key_file`, and a literal
  `api_key` — so a config file that lives in version control never has to hold a live
  credential. `api_key_file` resolves relative paths against the config file rather
  than the working directory, or the config would only work from one place.
- **`HermesSettings` lives in `backend/hermes.rs`, not `config`.** Config depends on
  the backend; the backend must not depend on the CLI layer.

Two startup warnings exist because the upstream is remote: a config file holding a
literal key that other users can read, and a bearer token about to cross plaintext
`http://` to a non-loopback host.

Remoteness also changes the unreachable-gateway message. "Start it with `hermes
gateway`" is useless advice for a host you are only a client of, so the message
branches on whether the URL is loopback; the remote form points at DNS, firewalls, and
Hermes's `API_SERVER_HOST=127.0.0.1` default, which is the likeliest cause.

## The one piece of state we keep

The Sessions API has no field for attaching a system prompt at session creation, so
`HermesBackend` holds a `session_id → system_prompt` map and replays it as
`instructions` on every turn.

This is deliberately not conversation state. Losing it on restart costs a system
prompt, not a transcript.

## Where we were guessing

`/v1/chat/completions` is OpenAI-shaped and fully specified, so parsing is exact. The
`/api/sessions/*` responses are documented by example rather than by schema, so those
field names were inferred.

**Since confirmed:** `agentmcp-probe` ran the full suite against a live Hermes gateway
and every inferred field name resolved correctly. The tolerant parsing below stays as
insurance against future drift, not as cover for a guess.

Everything inferred goes through tolerant extractors that accept several plausible
spellings and, on failure, report the keys they actually saw. A schema drift is
therefore diagnosable from the error text alone. `tests/hermes_backend.rs` pins the
whole contract against `wiremock`, so a Hermes API change fails there with a diff
rather than surfacing as an empty reply in production.

## Error handling

Backend failures become MCP **tool errors** (`isError` content), never protocol faults.
A failed agent call is scoped to the one call; a protocol fault would tear down the
caller's entire connection over a single upstream hiccup.

The exception is resource reads, which have no `isError` channel — those do map to
protocol errors, with `NotFound` distinguished from everything else.

Three failures get specific, actionable text rather than a status code:

| Condition | Message names |
|---|---|
| Connection refused (loopback) | `hermes gateway`, and `API_SERVER_ENABLED` |
| Connection refused (remote) | DNS/VPN/firewall, and `API_SERVER_HOST` |
| 401 / 403 | `HERMES_API_KEY` and where to find its value |
| 429 | Hermes's concurrent-run cap, and that it is retryable |

A startup health probe fails fast rather than deferring the discovery to the caller's
first tool call. `--no-health-check` opts out.

## Transports

`--stdio` (default) and `--http ADDR` wrap the identical handler; the swap is one
`match` in `main.rs`. stdio is the default because it needs no ports and no
configuration beyond a path, which is what most MCP clients expect.

Logs go to stderr on both, because on stdio stdout carries the protocol.

## Testing

Four binaries, each pinning a different boundary:

- `tests/hermes_backend.rs` — the Hermes wire contract, via `wiremock`.
- `tests/mcp_surface.rs` — a real MCP client over an in-memory pipe: tool schemas,
  resources, error channel, and that a failed tool call leaves the connection usable.
- `tests/http_transport.rs` — the same over a real socket, so a transport-wiring
  mistake cannot hide behind the in-memory tests.
- `tests/config_file.rs` — parsing, precedence, and secret indirection, ending with a
  test that a configured header actually reaches the wire.

`MockBackend` does double duty as the fixture and as `--mock`, so the demo runs with
nothing else installed. A demo that requires standing up someone else's service first
is not much of a demo.

The crate has no `lib.rs`; tests reach the module tree through `#[path]` includes rather
than growing a library target purely to be testable.

## Second binary: `agentmcp-probe`

The integration tests construct `AgentMcpServer` in-process, which leaves a real seam
untested: argument parsing, config resolution, transport wiring, and process startup.
`agentmcp-probe` closes it by launching the shipped binary (or dialling a running one)
and speaking MCP to it as an ordinary client.

Three decisions:

- **Structural assertions by default.** A reply is non-empty, a transcript grew, turn 2
  followed turn 1. That lets the same suite run against a real agent whose wording
  varies; `--expect-mock` adds the exact-echo checks that only hold for the mock.
- **Child stderr captured, not inherited**, and printed only on failure. Inherited logs
  interleave with the check list and make the report unreadable — but on failure that
  output is usually the most useful thing on screen, so it is kept rather than dropped.
- **Exit 1 on any failure**, so it works as a CI step with no wrapper.

It also earns its keep as a deployment check: `--skip-agent-calls` validates
connectivity, the tool surface, and the error paths against a live gateway without
spending agent turns.

**It retired the design's biggest risk.** Run against a real Hermes gateway, all 14
checks passed — including the session lifecycle and transcript reads whose field names
were inferred from documentation-by-example. Those inferences are now confirmed against
the live API rather than merely defended by tolerant parsing.

## OAuth 2.1 authorization server

Added because Gemini Spark will not send a plain bearer token: it speaks OAuth 2.1 and
expects the MCP server to *be* the authorization server. A validation layer would not
have been enough.

Research settled two things that shaped the build. Spark requires StreamableHTTP and
rejects SSE — already what agentmcp serves. And dynamic client registration is
**optional**: Spark's "Advanced features" panel accepts manually supplied credentials.
That second finding is what makes "only Spark" enforceable rather than aspirational.

**No `/oauth/register`.** With open registration, anyone reaching the URL could register
a client with their own `redirect_uri` and phish an authorization code out of the
consent screen — the passphrase never leaks and it still ends in compromise. One
pre-registered client means an attacker needs `client_secret`, which never leaves the
config.

**The passphrase is the security boundary**, not the token check on `/mcp`. The token
check is only as strong as what issues tokens. Hence per-IP lockout, and a consent page
that shows the `redirect_uri` prominently.

**Tokens are HMAC-signed with a key derived from `client_secret`.** No token store, no
persistence, and they survive a restart — while rotating the secret becomes an effective
revocation of everything outstanding.

**The redirect URI is learned, not guessed.** Google does not document what Spark sends
with manual credentials, so an empty allow-list accepts the first value, logs it, and
refuses anything else. Better than guessing wrong and failing opaquely.

Two metadata documents stay public because Spark reads them before holding any
credential — protocol, not choice. They disclose endpoint URLs only.

## Known limitation: no streaming progress

MCP tool calls are request/response and `POST /api/sessions/{id}/chat` is synchronous,
so a long agent run blocks the tool call and the caller sees no progress. `--timeout`
(default 300s) is the only guard.

The proper fix is Hermes's Runs API — `POST /v1/runs`, an SSE event stream, and
relaying progress as MCP notifications. That is a substantially larger build and was
explicitly deferred rather than half-built.

## Deferred

- `fork_session` → `POST /api/sessions/{id}/fork`. One method; left out to keep the
  surface tight.
- Runs API + progress notifications (above).
- A second backend (`OpenAiCompatBackend`) to demonstrate the trait's portability.

## References

- [Hermes Agent API Server](https://hermes-agent.nousresearch.com/docs/user-guide/features/api-server)
- [rmcp](https://docs.rs/rmcp) 3.0.1 — the official Rust MCP SDK
