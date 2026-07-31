---
name: agentmcp
description: Use when you need to delegate work to an external Hermes agent through the agentmcp MCP server — one-off questions via ask_agent, or multi-turn work via start_session/send_message/end_session. Also covers reading session transcripts and diagnosing timeouts, 429s, and auth failures from that server.
---

# Delegating to an external agent via agentmcp

`agentmcp` bridges MCP to a Hermes-Agent gateway. Calling its tools hands work to a
**separate agent** with its own model, tools, memory and skills — not to a subprocess
you control. Treat it as asking a colleague, not as calling a function.

## When to use it

Reach for it when the other agent has something you don't: access to a machine or
network you can't reach, its own long-lived memory, tools you lack, or a persona
configured for the task.

Don't reach for it to do something you can already do. A round trip costs seconds to
minutes, the reply is non-deterministic, and you lose the ability to inspect
intermediate steps. If you can read the file yourself, read the file yourself.

## Choosing a tool

| Situation | Use |
|---|---|
| One question, no follow-up | `ask_agent(task, system?)` |
| Work that needs several turns, or where later turns refer back | `start_session` → `send_message`… → `end_session` |

`ask_agent` is stateless — each call is independent and creates no session. A session
costs three extra round trips, so don't open one for a single question.

```
start_session(title: "refactor review")   -> <session_id>
send_message(session_id: <session_id>, message: "...")
send_message(session_id: <session_id>, message: "now do X with what you found")
end_session(session_id: <session_id>)
```

Treat the returned id as opaque — the gateway chooses its format.

**Always close a session when you're done.** It's idempotent, so closing twice is safe,
and an abandoned session stays open on the gateway.

## Writing the task

The agent has no access to your conversation. Anything it needs must be in the message
— file contents, prior findings, constraints. "Fix the bug we discussed" will fail.

Specify the whole task up front rather than building it across turns. These agents are
tuned for autonomy, and a complete brief in one message consistently beats an
underspecified one refined over several.

Use the `system` parameter for instructions that shape *how* it works ("be terse",
"you are reviewing for security only"). It layers on top of the agent's own system
prompt rather than replacing it.

## Reading what actually happened

Two resources, worth using when a reply surprises you:

- `agent://sessions` — every open session, as JSON. Use it to find sessions you forgot
  to close.
- `agent://session/{session_id}` — the full transcript, **including the agent's own tool
  calls**. This is the diagnostic: it shows whether the agent misread the task, ran the
  wrong command, or got a bad result from one of its own tools.

When an answer looks wrong, read the transcript before re-asking. Re-asking a
misunderstood question usually produces a second misunderstanding.

## Failure modes

Errors come back as tool errors with readable text, not as broken connections — the
connection stays usable after a failure, so you can inspect state and retry.

**The call blocks with no progress.** MCP tool calls are request/response and the
gateway's chat endpoint is synchronous, so a long agent run gives you nothing until it
finishes or the timeout fires (300s by default). This is a known limitation, not a
hang. If work genuinely needs longer, the operator raises `timeout_secs`; otherwise
split the task.

**"at its concurrent-run limit" (429).** The gateway caps concurrent runs — default 10.
Marked retryable, and it is: wait for something in flight to finish. Don't retry in a
tight loop; you're queueing behind real work.

**"could not reach the agent service".** The gateway is down or unreachable. The message
distinguishes local from remote and names the likely cause. Nothing you can fix from
the calling side.

**"rejected our API key".** Configuration problem on the server, not something to
retry.

**`no such session`.** The session was closed or expired. Open a new one; don't retry
the same ID.

## Notes for whoever runs the server

- `agentmcp --mock` needs no gateway at all — useful for checking that the wiring works
  before blaming the agent.
- `agentmcp-probe` drives the real binary through all four tools and both resources and
  exits non-zero on failure. Run it first when something looks broken; it isolates
  server problems from agent problems in a couple of seconds.
- Over HTTP without `[server.oauth]`, anything that can reach the port can drive the
  agent. Over a tunnel, configure OAuth.
- On stdio there is no network surface and no token — that path is unaffected by any of
  the auth configuration.

Full documentation: `README.md`. Design rationale and known limitations:
`docs/superpowers/specs/2026-07-31-agentmcp-design.md`.
