# gadk — Agent Development Kit for Rust

gadk is an agent development kit for Rust, modelled on Google's
[Agent Development Kit](https://google.github.io/adk-docs/) (ADK). You use it to build, run, serve
and deploy AI agents: LLM agents with tools, multi-agent workflows, live (bidirectional streaming)
sessions, persistent sessions and memory, an ADK REST API server, the Agent2Agent (A2A) protocol, a
launcher and a deploy CLI, OpenTelemetry and BigQuery observability, offline and production
evaluation, a versioned prompt registry and a local web console.

- Rust: edition 2024, MSRV 1.95 (developed on the toolchain in `rust-toolchain.toml`)
- License: Apache-2.0 (see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE))
- Changes: [`CHANGELOG.md`](CHANGELOG.md)

## Quick start

Add gadk from crates.io:

```toml
[dependencies]
gadk = "0.6"   # default features: gemini, gcp, mcp
tokio = { version = "1", features = ["full"] }
futures = "0.3"
```

```rust,ignore
use futures::StreamExt;
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::prelude::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Gemini API key from GOOGLE_API_KEY / GEMINI_API_KEY, or Vertex AI with
    // GOOGLE_GENAI_USE_VERTEXAI, GOOGLE_CLOUD_PROJECT, GOOGLE_CLOUD_LOCATION (`us` or `global`
    // for newer Gemini models) and ADC.
    let model = GeminiModel::new("gemini-3.8-flash", ClientConfig::default()).await?;
    let agent = llm_agent::new(LlmAgentConfig {
        name: "helper".into(),
        description: "Answers questions.".into(),
        model: Some(model),
        instruction: "Answer briefly.".into(),
        ..Default::default()
    })?;

    // In-memory session, artifact and memory services.
    let runner = Runner::in_memory("quickstart", agent)?;
    let msg = Content::from_text("What is the capital of France?", gadk::genai::ROLE_USER);
    let mut events = runner.run("user", "session-1", Some(msg), RunConfig::default(), RunOptions::default());
    while let Some(event) = events.next().await {
        if let Some(content) = &event?.response.content {
            for part in &content.parts {
                print!("{}", part.text);
            }
        }
    }
    runner.close().await?;
    Ok(())
}
```

`gadk::prelude` also brings in tools (`FunctionTool`, `AgentTool`), workflow agents
(`sequential_agent`, `parallel_agent`, `loop_agent`), graph workflows (`workflow_agent`,
`function_node`, `Edge`), planners (`BuiltInPlanner`, `PlanReActPlanner`) and the session,
artifact and memory services. The API follows ADK's
names, so ADK's documentation and samples map directly onto it.

## Façade features

The `gadk` crate re-exports the member crates as modules (`gadk::agent`, `gadk::engine`,
`gadk::session`, …). Optional parts are behind features:

| Feature | Default | Adds |
|---|---|---|
| `gemini` | yes | Gemini API and Vertex AI models (`gadk::gemini`) |
| `gcp` | yes | Google Cloud credentials in `gadk::auth` |
| `mcp` | yes | Model Context Protocol toolsets (`gadk::mcp`) |
| `anthropic` | | Claude models, Anthropic API and Vertex AI (`gadk::anthropic`) |
| `openai` | | OpenAI Responses and Chat Completions models (`gadk::openai`) |
| `database` | | Relational-database sessions: sqlite, or PostgreSQL (`gadk::session_database`) |
| `session-firestore` | | Sessions in Google Cloud Firestore (`gadk::session_firestore`) |
| `gcs` | | Artifacts in Google Cloud Storage (`gadk::artifact_gcs`) |
| `vertexai` | | Sessions and memory in Vertex AI Agent Engine, and a code-execution sandbox tool (`gadk::vertexai`) |
| `memory-bigquery` | | Long-term memory in BigQuery, searched with embeddings and `VECTOR_SEARCH` (`gadk::memory_bigquery`) |
| `decide` | | Typed decisions with probabilities: yes/no, choice and score questions answered by sampling Gemini; `DecisionGuard` guardrails (input, output and tool callbacks) and the `DecisionRouter` agent (`gadk::decide`); with `eval`, also the `gadk::eval::DecideJudge` judge backend |
| `server` | | ADK REST API server with authn/authz (`gadk::server`) |
| `a2a` | | Agent2Agent protocol: serve agents and call remote agents (`gadk::a2a`) |
| `launcher` | | Launcher: console and web (REST, A2A, web UI, triggers) (`gadk::launcher`) |
| `agentengine` | | Agent Engine server and launcher (`gadk::agentengine`) |
| `telemetry` | | OpenTelemetry export (`gadk::telemetry`) |
| `agentregistry` | | Google Cloud Agent Registry client (`gadk::agentregistry`) |
| `bigquery` | | BigQuery toolset: list datasets and tables, read their metadata and run SQL (`gadk::bigquery`) |
| `openapi` | | OpenAPI toolset: one tool per operation of an OpenAPI 3.0 or 3.1 document (`gadk::openapi`) |
| `agentanalytics` | | BigQuery Agent Analytics plugin (`gadk::agentanalytics`) |
| `configurable` | | Agents and workflows from YAML files, with pluggable models, prompts and tools (`gadk::configurable`) |
| `eval` | | Offline agent evaluation: eval sets, scorers, LLM judge (`gadk::eval`) |
| `guard` | | Rollout guards over any `GuardSource` (`gadk::guard`, re-export of `gadk-guard`); not in `default` |
| `prompts` | | Versioned prompt registry with labels (`gadk::prompts`) |
| `prompts-firestore` | | The prompt registry's Firestore store (`gadk::prompts_firestore`) |

## Crates

| Crate | What it is |
|---|---|
| [`gadk`](crates/gadk/README.md) | Façade: re-exports, features, `prelude` |
| [`gadk-genai`](crates/gadk-genai/README.md) | Gemini-compatible content and config types |
| [`gadk-platform`](crates/gadk-platform/README.md) | Time, UUID, task and environment seams; shared helpers |
| [`gadk-model`](crates/gadk-model/README.md) | `Llm` trait, model registry, HTTP seam, REST transport, SSE parser |
| [`gadk-gemini`](crates/gadk-gemini/README.md) | Gemini API / Vertex AI models, live (WebSocket) connections |
| [`gadk-anthropic`](crates/gadk-anthropic/README.md) | Claude models |
| [`gadk-openai`](crates/gadk-openai/README.md) | OpenAI models |
| [`gadk-session`](crates/gadk-session/README.md) | Sessions, events, in-memory session service, compaction config |
| [`gadk-session-database`](crates/gadk-session-database/README.md) | sqlite / PostgreSQL session service |
| [`gadk-session-firestore`](crates/gadk-session-firestore/README.md) | Firestore session service: stale-session rejection, retried transactions, optional TTL |
| [`gadk-artifact`](crates/gadk-artifact/README.md) | Artifact service API and in-memory service |
| [`gadk-artifact-gcs`](crates/gadk-artifact-gcs/README.md) | GCS artifact service |
| [`gadk-memory`](crates/gadk-memory/README.md) | Long-term memory service |
| [`gadk-memory-bigquery`](crates/gadk-memory-bigquery/README.md) | BigQuery memory service: embeddings from gadk or BigQuery ML, semantic search with `VECTOR_SEARCH` |
| [`gadk-decide`](crates/gadk-decide/README.md) | Decisions with probabilities: Decisions-API-style questions, `DecisionBackend`, `SamplingBackend` on Vertex AI; `DecisionGuard` guardrails and the `DecisionRouter` agent |
| [`gadk-vertexai`](crates/gadk-vertexai/README.md) | Vertex AI Agent Engine sessions and Memory Bank, RAG Engine memory, Example Store examples, reasoning-engine client |
| [`gadk-agent`](crates/gadk-agent/README.md) | Agent API: agents, contexts, tools, callbacks, plugins, fibers, cancel causes |
| [`gadk-engine`](crates/gadk-engine/README.md) | LLM agent and flow, workflows, workflow agents, runner, function and agent tools, planners, built-in plugins, session rewind |
| [`gadk-tools`](crates/gadk-tools/README.md) | Built-in tools that need no auth (Gemini tools, artifacts, memory, few-shot examples, tool search, skills) |
| [`gadk-auth`](crates/gadk-auth/README.md) | Credentials, providers, credential store, refresh-and-retry transport, per-user OAuth consent |
| [`gadk-mcp`](crates/gadk-mcp/README.md) | MCP toolset (on `rmcp`) |
| [`gadk-server`](crates/gadk-server/README.md) | ADK REST API server, authn, authz, Agent Engine server |
| [`gadk-a2a`](crates/gadk-a2a/README.md) | Agent2Agent server and remote agent (on the A2A Rust SDK) |
| [`gadk-launcher`](crates/gadk-launcher/README.md) | Console and web launchers, web UI, triggers |
| [`gadk-cli`](crates/gadk-cli/README.md) | `gadk` deploy CLI (Cloud Run, Agent Engine) |
| [`gadk-agentregistry`](crates/gadk-agentregistry/README.md) | Agent Registry client |
| [`gadk-telemetry`](crates/gadk-telemetry/README.md) | OpenTelemetry providers, OTLP and GCP export (Cloud Trace, Cloud Monitoring, Cloud Logging) |
| [`gadk-agentanalytics`](crates/gadk-agentanalytics/README.md) | BigQuery Agent Analytics plugin |
| [`gadk-analytics`](crates/gadk-analytics/README.md) | Typed BigQuery queries over the agent-analytics table: usage and cost, sessions, prompt versions, scores, review queues |
| [`gadk-goyaml`](crates/gadk-goyaml/README.md) | YAML library that reads and writes YAML exactly as ADK does |
| [`gadk-configurable`](crates/gadk-configurable/README.md) | Agents and workflows from YAML files; conformance record/replay and `adkcli` (feature `conformance`) |
| [`gadk-httprr`](crates/gadk-httprr/README.md) | HTTP record/replay for deterministic tests |
| [`gadk-cloudtrace`](crates/gadk-cloudtrace/README.md) | Cloud Trace v1 read client (list and get traces), used by the console and the eval monitors |
| [`gadk-bigquery`](crates/gadk-bigquery/README.md) | BigQuery toolset for agents (read-only by default) and its REST client |
| [`gadk-openapi`](crates/gadk-openapi/README.md) | OpenAPI 3.0 and 3.1 toolset: one tool per REST operation, static credentials, confirmation before changes |
| [`gadk-prompts`](crates/gadk-prompts/README.md) | Versioned, labelled prompt registry: prompt stores, the file store, and prompts as instruction providers |
| [`gadk-firestore`](crates/gadk-firestore/README.md) | Firestore REST client shared by the Firestore backends: configuration, transactions, test fake |
| [`gadk-prompts-firestore`](crates/gadk-prompts-firestore/README.md) | Firestore store for `gadk-prompts` |
| [`gadk-prompts-cli`](crates/gadk-prompts-cli/README.md) | `gadk-prompts` CLI: manage prompt versions and labels in a file or Firestore store |
| [`gadk-console`](crates/gadk-console/README.md) | Local web console: traces from Cloud Trace (with their Cloud Logging entries) or BigQuery, the prompt registry, `gadk-eval-monitor` reports, usage and cost, scores and review, sessions and users, a read-only JSON API |
| [`gadk-console-client`](crates/gadk-console-client/README.md) | Typed async client for the console's JSON API, generated from its OpenAPI document |
| [`gadk-eval`](crates/gadk-eval/README.md) | Offline agent evaluation: YAML eval sets, simulated users, deterministic, tool-trajectory, LLM-judge, grounding and safety scorers, per-variant reports |
| [`gadk-guard`](crates/gadk-guard/README.md) | Rollout guards for the prompt registry: compare a rollout with its label on calls, errors, feedback, cost, latency and eval scores from any `GuardSource`, then advance, abort or wait |
| [`gadk-eval-monitor`](crates/gadk-eval-monitor/README.md) | Production eval monitors: grade logged runs from the BigQuery analytics table or Cloud Trace with gadk-eval scorers; the `gadk-eval` CLI |

Binaries: `gadk` (the deploy CLI, [README](crates/gadk-cli/README.md)), `gadk-console` (the
local web console, [README](crates/gadk-console/README.md)), `gadk-eval` (production eval
monitors, [README](crates/gadk-eval-monitor/README.md)), `gadk-prompts` (the prompt registry
CLI, [README](crates/gadk-prompts-cli/README.md)) and `adkcli` (the conformance CLI in
`gadk-configurable`).

Not included: ADK's experimental (`exp`) packages, the deprecated A2A v1 packages and the symbols
ADK marks deprecated.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p gadk-engine --no-default-features --all-targets -- -D warnings
cargo clippy -p gadk-server --no-default-features --all-targets -- -D warnings
cargo test --workspace --all-features
cargo deny check
cargo +1.95 build --workspace --all-features     # MSRV
python3 scripts/check-workspace-deps.py && python3 scripts/check_workspace_deps_test.py
python3 scripts/check-go-refs.py && python3 scripts/check_go_refs_test.py
python3 scripts/gen-console-client.py --check && python3 scripts/gen_console_client_test.py
RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links -D rustdoc::private_intra_doc_links" \
  cargo doc --workspace --no-deps --all-features
```

Conventions:
- Every source file has the Apache-2.0 header, and a file with code derived from ADK carries a
  `Portions derived from` line.
- Non-test code uses no `unsafe`, `unwrap`, `expect` or `panic`.
- Dependencies come from `[workspace.dependencies]`, and `scripts/check-workspace-deps.py`
  enforces the allowed crate-to-crate edges.
- Tests that depend on time use Tokio's paused clock.

## License

Apache-2.0. gadk contains code derived from ADK-Go and the Google Gen AI Go SDK (both Apache-2.0)
and vendors the ADK web UI and googleapis protocol buffers; see [`NOTICE`](NOTICE).
