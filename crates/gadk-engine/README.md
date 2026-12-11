# gadk-engine

The gadk runtime. It implements the agents defined by `gadk-agent` and runs them:

- `llm`: the LLM agent (`llm_agent::new` with an `LlmAgentConfig`: model, instruction or
  instruction provider, tools and toolsets, sub-agents and transfer, input and output schemas,
  callbacks) and the flow that drives model calls, tool calls and agent transfer.
- `agents`: workflow agents: `sequential_agent`, `parallel_agent`, `loop_agent` and
  `workflow_agent`, which runs a graph from `workflow` (function, dynamic, agent, tool, nested
  workflow, join and parallel-worker nodes, `Edge`s from `START`, routes, retries, human input
  requests).
- `runner`: `Runner` runs an agent against a session service (plus optional artifact and memory
  services, plugins and context compaction), appends its events to the session and streams them
  back; `run_live` runs a live (bidirectional streaming) session.
- `tool`: `FunctionTool` (a typed async function; input and output schemas come from the
  argument and result types), `StreamingFunctionTool`, `AgentTool` (an agent called as a tool),
  and `exit_loop`.
- `planner`: `Planner`, `BuiltInPlanner` (model-side thinking config) and `PlanReActPlanner`
  (a plan, act and reason prompt whose planning text is marked as thought parts).
- `plugin`: built-in plugins: `logging_plugin`, `new_retry_and_reflect_plugin` and
  `new_function_call_modifier_plugin`.
- `rewind`: rolls a session back to just before one of its invocations (`Runner::rewind`, or
  `rewind::rewind` with your own services).

Dropping a runner stream early unwinds rather than aborts: started work (tool calls, parallel
branches, workflow nodes) finishes before the after-run callbacks, so a tool that ignores
cancellation holds up the after-run callbacks until it returns. Most applications use this
crate through the `gadk` façade (`gadk::engine`, and the common types in `gadk::prelude`).

## Example

```rust
use futures::StreamExt;
use gadk_agent::{Context, RunConfig, ToolError};
use gadk_engine::llm::LlmAgentConfig;
use gadk_engine::tool::{FunctionTool, FunctionToolConfig};
use gadk_engine::{RunOptions, Runner, llm_agent};
use gadk_genai::{Content, ROLE_USER};

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct WeatherInput { city: String }

#[derive(serde::Serialize, schemars::JsonSchema)]
struct WeatherOutput { report: String }

async fn get_weather(_ctx: Context, input: WeatherInput) -> Result<WeatherOutput, ToolError> {
    Ok(WeatherOutput { report: format!("Sunny in {}.", input.city) })
}

// Inside an async fn returning Result; `model` is any `Arc<dyn gadk_model::Llm>`.
let weather = FunctionTool::new(
    FunctionToolConfig::new("get_weather", "Returns the weather in a city."),
    get_weather,
)?;
let agent = llm_agent::new(LlmAgentConfig {
    name: "weather".into(),
    description: "Answers weather questions.".into(),
    model: Some(model),
    instruction: "Use get_weather to answer.".into(),
    tools: vec![weather],
    ..Default::default()
})?;

let runner = Runner::in_memory("weather_app", agent)?;
let msg = Content::from_text("Weather in Paris?", ROLE_USER);
let mut events = runner.run("user", "s1", Some(msg), RunConfig::default(), RunOptions::default());
while let Some(event) = events.next().await {
    let event = event?;
    // event.author, event.response.content, …
}
runner.close().await?;
```

`Runner::in_memory` uses in-memory session, artifact and memory services and creates the
session on its first run; `Runner::new` takes a `RunnerConfig` with your own services.

## Context compaction

`RunnerConfig::compaction` takes a `gadk_session::compaction::Config` (`None` turns it off).
Sliding-window compaction (`compaction_interval`, `overlap_size`) summarizes groups of finished
invocations after each run; tail retention (`token_threshold`, `event_retention_size`)
summarizes all but the most recent events before a model call once the prompt passes the token
budget. A summary is one appended event, so history is never changed. A config without a
`summarizer` uses an `LlmSummarizer` over the root agent's model, so the root agent must then be
an LLM agent (`Runner::new` fails otherwise).

## Tool consent, confirmations and code execution

- A tool that needs the end user's OAuth consent (see `gadk-auth`) answers with an
  `adk_request_credential` call. When the user's next message answers it, the engine stores the
  credential under its `temp:` key and runs every tool call that waited for it again; a call
  that asks again gets its new request in the same step.
- The tools of a toolset wrapped with `gadk_agent::with_confirmation`, and function tools built
  with `require_confirmation` set in their `FunctionToolConfig`, ask with an
  `adk_request_confirmation` call; the user's answer runs the call again with that decision (a
  rejected call returns an error to the model).
- With Gemini's built-in code execution (`gadk_tools::gemini::CodeExecution`) and an artifact
  service on the runner, files in the model's response (charts, CSVs) are saved as artifacts
  named `code_execution_<event id>_<n>.<ext>`, listed in the event's `artifact_delta` and
  replaced by the note `Saved as artifact: <name>.`.

## Rewinding a session

```rust
// `second_turn` is the invocation ID of the turn to undo (every event of that turn carries it).
let rewind_event = runner.rewind("user", "s1", &second_turn).await?;
```

A rewind appends one event and deletes nothing, so it works on every session service. From then
on prompts, context compaction, agent selection and function-call lookups skip the invocation
and everything after it. The rewind event also restores:

- session state: each session-scoped key (no `app:`, `user:` or `temp:` prefix) changed at or
  after the rewind point gets the value the earlier events left it with, or `null` when none set
  it;
- session artifacts: each file (not `user:`) changed at or after the rewind point is saved again
  with its version at that point, or as an empty part when it did not exist yet. This needs an
  artifact service (`RewindError::NoArtifactService` otherwise).

Errors: `SessionNotFound`, `InvocationNotFound` (also for an empty ID), `AlreadyRewound`,
`NoArtifactService`, `Session`, `Artifact`; all checks run before anything is written.
Limitations: state given at session creation that no event recorded becomes `null` when changed
after the rewind point; `app:`/`user:` state and `user:` artifacts are not restored; a failed
artifact save leaves the versions already saved; code outside the engine (evaluation transcripts,
analytics, the console) still sees hidden events; side effects of the rewound turns are not
undone; memory services keep what they ingested, and a later `add_session` ingests the session's
events including the rewound ones; a remote A2A agent keeps its own conversation context, which a
rewind does not reach (it only stops the rewound turns from being sent to it again).

## Reconnects and GoAway

`run_live` keeps a session going when its connection drops. After a resumable connection error
(a lost socket, close code 1008, …) the flow dials again with the latest session resumption
handle, backing off between attempts. The policy is set per run with
`LiveRunConfig::reconnect` (a `gadk_agent::LiveReconnect`); `None` uses the defaults, the
public constants `gadk_agent::DEFAULT_LIVE_RECONNECT_*`:

| Setting | Default | Meaning |
|---|---|---|
| `initial_backoff` | 250 ms | delay before the first redial; doubles after each attempt |
| `max_backoff` | 2 s | cap on the delay, before jitter |
| `jitter` | 0.2 | each delay is spread over ±20 % |
| `max_attempts` | 5 | consecutive redials that deliver no content before the session fails |
| `max_short_lived` | 20 | connections over the whole run that die within `healthy_uptime` |
| `healthy_uptime` | 5 s | a connection that lived this long spends no budget |

```rust
use std::time::Duration;
use gadk_agent::{LiveReconnect, LiveRunConfig};
use gadk_genai::SessionResumptionConfig;

let cfg = LiveRunConfig {
    session_resumption: Some(SessionResumptionConfig::default()),
    reconnect: Some(
        LiveReconnect::default()
            .with_max_attempts(3)
            .with_max_backoff(Duration::from_secs(5)),
    ),
    ..Default::default()
};
let (session, events) = runner.run_live("user", "s1", cfg, RunOptions::default()).await?;
```

An invalid policy (a jitter that is not finite or outside `0.0..=1.0`, or an initial backoff
above the maximum) makes `run_live` fail before it connects, with
`invalid live reconnect policy: …`. `LiveReconnect::disabled()` turns reconnects off: the first
resumable error ends the session with `live session: reconnect disabled: <cause>`, and a GoAway
triggers no redial.

The Live API sends `goAway` before it closes a connection at its lifetime limit. When reconnects are
on and the session holds a resumption handle, the flow replaces the connection itself: at the first
safe point (no model turn open, no user turn or function response waiting for its reply, no function
response waiting to be sent, no write in flight) or one second before the server's deadline,
whichever comes first. A model turn answers the user turns sent before its first content; a user
turn (content, not realtime audio or video input) sent while the model is answering (a barge-in)
waits for a later model turn to complete or be interrupted. The old connection finishes its current
write and takes no more input (a write still in flight one second after the deadline is cut off, and
that request is lost although `send` returned); a function response not yet sent moves to the new
connection. This planned redial does not back off and does not spend `max_attempts`; if its dial
fails, the flow goes on as for any failed redial. A planned redial after a connection that lived
less than `healthy_uptime` counts as one short-lived connection: past `max_short_lived` the session
ends with `live session: reconnect budget exhausted: <n> short-lived connections in one invocation`
instead of redialing. Without a handle, a GoAway is only logged and the connection is used until it
drops.

Set `session_resumption` (for example `Some(SessionResumptionConfig::default())`): the server
only sends handles when it is set, and the first one only after the session's first turn (a
GoAway before any turn is only logged). Without a handle a redial starts a new server session
(the flow resends the request history). One risk remains on the Gemini API: input written just
before a redial may be missing from the state the server resumes from (Vertex AI resumes
transparently and replays it).

Reconnect activity is logged with `tracing` on target `adk`: `live session: go_away received`
(`time_left`, `has_handle`), `live session: planned redial` (`reason` `safe_point` or
`deadline`, and `short_lived`, the count including this redial), `live session: resumed`
(`planned`, `with_handle`) and the warnings `live session: reconnect attempt` (with its
`cause`) and, with reconnects disabled, `live session: reconnect disabled` (with its `cause`).
Nothing is added to the event stream or the session.

## Features

- `testutil`: test support (`gadk_engine::testutil`): a mock model, stream collection helpers,
  Gemini record/replay helpers and a test agent runner.
