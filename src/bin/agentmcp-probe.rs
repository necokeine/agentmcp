//! agentmcp-probe — drive a running agentmcp server and check it behaves.
//!
//! The integration tests construct the MCP handler in-process. This does not:
//! it launches the real binary (or dials a real HTTP server), speaks MCP to it
//! as an ordinary client, and checks what comes back. That covers the seam the
//! tests cannot reach — argument parsing, config resolution, transport wiring,
//! process startup, and whether the thing you actually ship works.
//!
//! Point it at a mock for a fast smoke test, or at a real Hermes gateway to
//! validate a deployment. Content assertions stay structural by default so the
//! same suite passes against a real, non-deterministic agent; `--expect-mock`
//! turns on the exact-echo checks.
//!
//! Exits 0 if every check passed, 1 otherwise — so it drops into CI as-is.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use rmcp::model::{CallToolRequestParams, CallToolResult, ReadResourceRequestParams};
use rmcp::service::{RunningService, ServiceExt};
use rmcp::transport::{
    ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess, streamable_http_client,
};
use rmcp::{RoleClient, model::ResourceContents};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

/// Drive an agentmcp server over MCP and check its behaviour.
#[derive(Debug, Parser)]
#[command(name = "agentmcp-probe", version, about, long_about = None)]
struct Args {
    /// Launch this binary and speak MCP to it over stdio.
    #[arg(long, value_name = "PATH", default_value = "./target/debug/agentmcp")]
    spawn: PathBuf,

    /// Instead of launching anything, connect to an already-running HTTP server,
    /// e.g. http://127.0.0.1:8080/mcp.
    #[arg(long, value_name = "URL", conflicts_with = "spawn_arg")]
    http: Option<String>,

    /// Arguments for the spawned binary, given after `--`, e.g.
    /// `agentmcp-probe -- --config prod.toml`. Defaults to `--mock`.
    ///
    /// A trailing `--` rather than a repeated flag, so the server's own
    /// hyphenated flags pass through untouched.
    #[arg(last = true, value_name = "SERVER_ARGS")]
    spawn_arg: Vec<String>,

    /// Assert the exact replies the mock backend produces. Off by default so the
    /// suite also passes against a real agent, whose wording varies.
    #[arg(long)]
    expect_mock: bool,

    /// Skip checks that spend agent turns — useful against a metered gateway.
    #[arg(long)]
    skip_agent_calls: bool,

    /// Per-request timeout in seconds. Raise it when a real agent is slow.
    #[arg(long, default_value_t = 120)]
    timeout: u64,

    /// Emit JSON instead of a human-readable report.
    #[arg(long)]
    json: bool,

    /// Bearer token for a server that requires OAuth. Obtain one by completing
    /// the authorization flow in a browser, or reuse an existing access token.
    #[arg(long, env = "AGENTMCP_PROBE_TOKEN", value_name = "TOKEN")]
    token: Option<String>,
}

// ---------------------------------------------------------------------------
// Result recording
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Pass,
    Fail(String),
    Skip(String),
}

#[derive(Debug, Clone)]
struct Check {
    name: &'static str,
    outcome: Outcome,
    millis: u128,
}

#[derive(Default)]
struct Report {
    checks: Vec<Check>,
    quiet: bool,
}

impl Report {
    /// Run one check, time it, and print the line as soon as it resolves so a
    /// hang is visible at the check that hung rather than only in a summary.
    async fn run<F, Fut>(&mut self, name: &'static str, f: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let start = Instant::now();
        let outcome = match f().await {
            Ok(()) => Outcome::Pass,
            // `{:#}` so an anyhow context chain survives into the report.
            Err(e) => Outcome::Fail(format!("{e:#}")),
        };
        let millis = start.elapsed().as_millis();

        if !self.quiet {
            print_check(name, &outcome, millis);
        }
        self.checks.push(Check {
            name,
            outcome,
            millis,
        });
    }

    fn skip(&mut self, name: &'static str, why: &str) {
        let outcome = Outcome::Skip(why.to_string());
        if !self.quiet {
            print_check(name, &outcome, 0);
        }
        self.checks.push(Check {
            name,
            outcome,
            millis: 0,
        });
    }

    fn failed(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| matches!(c.outcome, Outcome::Fail(_)))
            .count()
    }

    fn passed(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.outcome == Outcome::Pass)
            .count()
    }

    fn skipped(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| matches!(c.outcome, Outcome::Skip(_)))
            .count()
    }

    fn to_json(&self) -> Value {
        json!({
            "passed": self.passed(),
            "failed": self.failed(),
            "skipped": self.skipped(),
            "checks": self.checks.iter().map(|c| {
                let (status, detail) = match &c.outcome {
                    Outcome::Pass => ("pass", None),
                    Outcome::Fail(d) => ("fail", Some(d.clone())),
                    Outcome::Skip(d) => ("skip", Some(d.clone())),
                };
                json!({"name": c.name, "status": status, "detail": detail, "ms": c.millis})
            }).collect::<Vec<_>>(),
        })
    }
}

fn print_check(name: &str, outcome: &Outcome, millis: u128) {
    match outcome {
        Outcome::Pass => println!("  \u{2713} {name:<52} {millis:>5}ms"),
        Outcome::Skip(why) => println!("  \u{2013} {name:<52}   skip  ({why})"),
        Outcome::Fail(detail) => {
            println!("  \u{2717} {name:<52} {millis:>5}ms");
            for line in detail.lines() {
                println!("      {line}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Small helpers over the MCP client
// ---------------------------------------------------------------------------

type Client = RunningService<RoleClient, ()>;

fn args_of(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .expect("tool arguments are always objects")
        .clone()
}

/// First text block of a tool result.
fn text_of(result: &CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

/// Call a tool and fail if the server flagged the result as an error.
async fn call_ok(client: &Client, name: &'static str, args: Value) -> Result<String> {
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new(name).with_arguments(args_of(args)))
        .await
        .with_context(|| format!("calling {name}"))?;

    if result.is_error == Some(true) {
        bail!("{name} returned a tool error: {}", text_of(&result));
    }

    let text = text_of(&result);
    if text.trim().is_empty() {
        bail!("{name} succeeded but returned no text");
    }
    Ok(text)
}

/// Read a resource and return its body as text.
async fn read_text(client: &Client, uri: &str) -> Result<String> {
    let result = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(uri))
        .await
        .with_context(|| format!("reading {uri}"))?;

    match result.contents.first() {
        Some(ResourceContents::TextResourceContents { text, .. }) => Ok(text.clone()),
        Some(other) => bail!("{uri} returned non-text contents: {other:?}"),
        None => bail!("{uri} returned no contents"),
    }
}

// ---------------------------------------------------------------------------
// Connecting
// ---------------------------------------------------------------------------

async fn connect(args: &Args) -> Result<(Client, String, Option<ChildLog>)> {
    if let Some(url) = &args.http {
        let mut config =
            streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url.to_string());
        // The raw token, with no scheme: the transport passes this to reqwest's
        // `bearer_auth`, which adds the "Bearer " prefix itself. Prefixing it
        // here yields `Authorization: Bearer Bearer <token>` and a silent 401.
        config.auth_header = args.token.clone();

        let client =
            ().serve(StreamableHttpClientTransport::from_config(config))
                .await
                .with_context(|| {
                    if args.token.is_none() {
                        format!(
                            "connecting to {url}\n\
                             If the server requires OAuth, pass --token (or set \
                             AGENTMCP_PROBE_TOKEN).\n\
                             If nothing is listening, start a server with:\n  \
                             agentmcp --mock --http 127.0.0.1:8080"
                        )
                    } else {
                        format!(
                            "connecting to {url} with the supplied token\n\
                             A rejected token usually means it expired, or the server's \
                             client_secret changed since it was issued."
                        )
                    }
                })?;
        // Nothing was spawned, so there is no child log to show.
        return Ok((client, format!("HTTP {url}"), None));
    }

    if !args.spawn.exists() {
        bail!(
            "{} does not exist.\nBuild it first: cargo build",
            args.spawn.display()
        );
    }

    // Default to --mock: a probe you can run with nothing else installed is a
    // probe people will actually run.
    let spawn_args = if args.spawn_arg.is_empty() {
        vec!["--mock".to_string()]
    } else {
        args.spawn_arg.clone()
    };

    let binary = args.spawn.clone();
    let command = tokio::process::Command::new(&binary).configure(|cmd| {
        cmd.args(&spawn_args);
    });

    // Capture the child's stderr rather than inheriting it: its log lines would
    // otherwise interleave with the check list and make the report unreadable.
    // We keep the text and print it only when something actually fails, which
    // is the moment it becomes the most useful thing on screen.
    let (transport, stderr) = TokioChildProcess::builder(command)
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning {}", binary.display()))?;

    let log = ChildLog::default();
    if let Some(stderr) = stderr {
        log.drain(stderr);
    }

    let client = match ().serve(transport).await {
        Ok(client) => client,
        Err(e) => {
            // A server that refuses to boot never reaches the handshake, and
            // the reason is always in its stderr — so surface it here rather
            // than reporting an opaque protocol failure.
            let captured = log.text();
            let detail = if captured.trim().is_empty() {
                String::from("(the server produced no output)")
            } else {
                captured
            };
            bail!(
                "{} started but did not complete the MCP handshake: {e}\n\n\
                 Server output:\n{detail}",
                binary.display()
            );
        }
    };

    Ok((
        client,
        format!("spawned {} {}", binary.display(), spawn_args.join(" ")),
        Some(log),
    ))
}

/// Accumulates the spawned server's stderr so it can be shown on failure.
#[derive(Clone, Default)]
struct ChildLog(Arc<Mutex<String>>);

impl ChildLog {
    /// Read the child's stderr in the background. Detached on purpose: the task
    /// ends when the pipe closes, which happens when the child exits.
    fn drain(&self, stderr: tokio::process::ChildStderr) {
        let buffer = self.0.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut buffer = buffer.lock().expect("child log mutex poisoned");
                buffer.push_str(&line);
                buffer.push('\n');
            }
        });
    }

    fn text(&self) -> String {
        self.0.lock().expect("child log mutex poisoned").clone()
    }
}

// ---------------------------------------------------------------------------
// The suite
// ---------------------------------------------------------------------------

const EXPECTED_TOOLS: [&str; 4] = ["ask_agent", "end_session", "send_message", "start_session"];

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let (client, how, child_log) = connect(&args).await?;
    // Checks that own their future need a handle each, so share one client.
    let client = std::sync::Arc::new(client);

    let mut report = Report {
        quiet: args.json,
        ..Default::default()
    };

    if !args.json {
        println!("\nagentmcp-probe → {how}\n");
    }

    // --- handshake ------------------------------------------------------
    report
        .run("server identifies itself", || async {
            let info = client
                .peer_info()
                .context("no serverInfo after initialize")?;
            let server = info
                .server_info
                .as_ref()
                .context("initialize returned no serverInfo")?;

            if server.name.trim().is_empty() {
                bail!("serverInfo.name is empty; clients list servers by this name");
            }
            Ok(())
        })
        .await;

    report
        .run("declares tools and resources capabilities", || async {
            let info = client.peer_info().context("no serverInfo")?;
            if info.capabilities.tools.is_none() {
                bail!("no tools capability — clients will not call any tool");
            }
            if info.capabilities.resources.is_none() {
                bail!("no resources capability — clients will not read agent://");
            }
            Ok(())
        })
        .await;

    report
        .run("instructions explain the session flow", || async {
            let info = client.peer_info().context("no serverInfo")?;
            let instructions = info.instructions.as_deref().unwrap_or("");
            if !instructions.contains("start_session") {
                bail!(
                    "instructions do not mention start_session; a calling agent has \
                     nothing to go on"
                );
            }
            Ok(())
        })
        .await;

    // --- tool surface ---------------------------------------------------
    report
        .run("advertises exactly the four expected tools", || async {
            let tools = client.peer().list_tools(None).await.context("list_tools")?;
            let mut names: Vec<&str> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
            names.sort_unstable();

            if names != EXPECTED_TOOLS {
                bail!("expected {EXPECTED_TOOLS:?}, got {names:?}");
            }
            Ok(())
        })
        .await;

    report
        .run("every tool has a usable description", || async {
            let tools = client.peer().list_tools(None).await.context("list_tools")?;
            for tool in &tools.tools {
                let description = tool.description.as_deref().unwrap_or("").trim();
                if description.len() < 30 {
                    bail!(
                        "{} has description {description:?}; a calling agent decides \
                         whether to use a tool from this text alone",
                        tool.name
                    );
                }
            }
            Ok(())
        })
        .await;

    report
        .run("send_message declares its required arguments", || async {
            let tools = client.peer().list_tools(None).await.context("list_tools")?;
            let tool = tools
                .tools
                .iter()
                .find(|t| t.name == "send_message")
                .context("send_message is not advertised")?;

            let schema = serde_json::to_value(&tool.input_schema)
                .context("input_schema is not serializable")?;
            let required = schema["required"]
                .as_array()
                .context("input_schema has no required[]")?;

            for field in ["session_id", "message"] {
                if !required.iter().any(|v| v == field) {
                    bail!("{field} is not marked required; callers will omit it");
                }
            }
            Ok(())
        })
        .await;

    // --- resources ------------------------------------------------------
    report
        .run("agent://sessions is listed and reads as JSON", || async {
            let resources = client
                .peer()
                .list_resources(None)
                .await
                .context("list_resources")?;

            if !resources
                .resources
                .iter()
                .any(|r| r.uri == "agent://sessions")
            {
                bail!("agent://sessions is not advertised");
            }

            let body = read_text(&client, "agent://sessions").await?;
            let parsed: Value =
                serde_json::from_str(&body).context("agent://sessions is not valid JSON")?;
            if !parsed.is_array() {
                bail!("agent://sessions should be a JSON array, got {parsed}");
            }
            Ok(())
        })
        .await;

    report
        .run("an unknown resource URI is rejected", || async {
            let result = client
                .peer()
                .read_resource(ReadResourceRequestParams::new("agent://no-such-thing"))
                .await;

            if result.is_ok() {
                bail!("reading a nonexistent resource succeeded; it must be an error");
            }
            Ok(())
        })
        .await;

    // --- agent behaviour ------------------------------------------------
    if args.skip_agent_calls {
        for name in [
            "ask_agent answers a one-shot question",
            "a session carries context across turns",
            "the transcript records both turns",
            "an open session appears as a resource",
            "end_session closes it, twice over",
        ] {
            report.skip(name, "--skip-agent-calls");
        }
    } else {
        report
            .run("ask_agent answers a one-shot question", || async {
                let answer =
                    call_ok(&client, "ask_agent", json!({"task": "probe: say ok"})).await?;
                if args.expect_mock && !answer.contains("probe: say ok") {
                    bail!("--expect-mock: the mock echoes its input, got {answer:?}");
                }
                Ok(())
            })
            .await;

        // The session checks share state, so run them as one unit: a failure
        // partway through would otherwise cascade into misleading later
        // failures about a session that was never created.
        let session_id = std::sync::Arc::new(std::sync::Mutex::new(String::new()));

        let id_for_check = session_id.clone();
        let c = client.clone();
        report
            .run("a session carries context across turns", || async move {
                let client = c;
                let id = call_ok(&client, "start_session", json!({"title": "probe"})).await?;
                if id.trim().is_empty() {
                    bail!("start_session returned an empty session id");
                }
                *id_for_check.lock().unwrap() = id.clone();

                let first = call_ok(
                    &client,
                    "send_message",
                    json!({"session_id": id, "message": "first"}),
                )
                .await?;
                let second = call_ok(
                    &client,
                    "send_message",
                    json!({"session_id": id, "message": "second"}),
                )
                .await?;

                if args.expect_mock {
                    if !first.contains("turn 1") {
                        bail!("--expect-mock: first reply should be turn 1, got {first:?}");
                    }
                    if !second.contains("turn 2") {
                        bail!(
                            "--expect-mock: second reply should be turn 2, got {second:?} — \
                             the agent is not remembering the session"
                        );
                    }
                }
                Ok(())
            })
            .await;

        let id_for_check = session_id.clone();
        let c = client.clone();
        report
            .run("the transcript records both turns", || async move {
                let client = c;
                let id = id_for_check.lock().unwrap().clone();
                if id.is_empty() {
                    bail!("no session was opened; the previous check failed");
                }

                let body = read_text(&client, &format!("agent://session/{id}")).await?;
                let messages: Value = serde_json::from_str(&body)
                    .context("the transcript resource is not valid JSON")?;
                let messages = messages
                    .as_array()
                    .context("the transcript should be a JSON array")?;

                // Two turns in, two out. A real agent may interleave tool
                // activity, so require at least — not exactly — four.
                if messages.len() < 4 {
                    bail!(
                        "expected at least 4 messages after two turns, got {}",
                        messages.len()
                    );
                }
                if !messages.iter().any(|m| m["role"] == "assistant") {
                    bail!("the transcript has no assistant messages");
                }
                Ok(())
            })
            .await;

        let id_for_check = session_id.clone();
        let c = client.clone();
        report
            .run("an open session appears as a resource", || async move {
                let client = c;
                let id = id_for_check.lock().unwrap().clone();
                if id.is_empty() {
                    bail!("no session was opened; an earlier check failed");
                }

                let resources = client
                    .peer()
                    .list_resources(None)
                    .await
                    .context("list_resources")?;
                let wanted = format!("agent://session/{id}");

                if !resources.resources.iter().any(|r| r.uri == wanted) {
                    bail!(
                        "{wanted} is not in the resource list: {:?}",
                        resources
                            .resources
                            .iter()
                            .map(|r| r.uri.as_str())
                            .collect::<Vec<_>>()
                    );
                }
                Ok(())
            })
            .await;

        let id_for_check = session_id.clone();
        let c = client.clone();
        report
            .run("end_session closes it, twice over", || async move {
                let client = c;
                let id = id_for_check.lock().unwrap().clone();
                if id.is_empty() {
                    bail!("no session was opened; an earlier check failed");
                }

                call_ok(&client, "end_session", json!({"session_id": id.clone()})).await?;
                // Documented as idempotent, so closing again must still succeed.
                call_ok(&client, "end_session", json!({"session_id": id})).await?;
                Ok(())
            })
            .await;
    }

    // --- error handling -------------------------------------------------
    report
        .run(
            "a bad session is a tool error, not a dropped connection",
            || async {
                let result =
                    client
                        .peer()
                        .call_tool(CallToolRequestParams::new("send_message").with_arguments(
                            args_of(json!({"session_id": "probe-nonexistent", "message": "hi"})),
                        ))
                        .await
                        .context(
                            "the call failed at the protocol level; a backend failure must \
                         come back as a tool error instead",
                        )?;

                if result.is_error != Some(true) {
                    bail!("sending to a nonexistent session was not flagged as an error");
                }

                // The point of the tool-error channel: the connection survives.
                client
                    .peer()
                    .list_tools(None)
                    .await
                    .context("the connection did not survive a failed tool call")?;
                Ok(())
            },
        )
        .await;

    // --- report ---------------------------------------------------------
    let failed = report.failed();

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report.to_json())?);
    } else {
        // Only on failure: when everything passed, the server's log is noise.
        if failed > 0
            && let Some(log) = &child_log
        {
            {
                let text = log.text();
                if !text.trim().is_empty() {
                    println!("\nServer output:");
                    for line in text.lines() {
                        println!("  {line}");
                    }
                }
            }
        }
        println!(
            "\n{} passed, {} failed, {} skipped\n",
            report.passed(),
            failed,
            report.skipped()
        );
    }

    // Best-effort shutdown; the child is killed when the transport drops anyway.
    if let Some(client) = std::sync::Arc::into_inner(client) {
        let _ = tokio::time::timeout(Duration::from_secs(5), client.cancel()).await;
    }

    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}
