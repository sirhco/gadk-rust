# gadk-server

The ADK REST API server for gadk agents, wire-compatible with ADK REST clients such as the ADK
web UI. `rest::Server` serves sessions, runs (`/run`, `/run_sse`, `/run_live`), apps, artifacts,
version and, optionally, the debug trace and agent-graph routes as an `axum::Router` that you
mount on any axum or hyper server. Pub/Sub and Eventarc push-trigger handlers live in
`rest::triggers`.

Inbound requests can be authenticated and authorized:

- `authn`: an `Authenticator` resolves a request to a `Caller` (401 without valid credentials,
  403 for a refused principal). Built-ins: `noop`, `header` (user ID from a header),
  `identity_aware_proxy` (Cloud IAP headers), `google_oidc` (Google-signed ID tokens from
  allowed service accounts) and `custom` (a closure).
- `authz`: an `Authorizer` decides whether the caller may act as the user a request names, and
  whether it may send app state. Built-ins: `noop` (allow all) and `strict` (only as itself, no app
  state).

The `agentengine` module (feature `agentengine`, off by default) is the Vertex AI Agent Engine
server: the `/reasoning_engine` and `/stream_reasoning_engine` handler an Agent Engine
deployment calls. `mux` holds routing plumbing shared with `gadk-launcher` and is not a stable
API.

Most applications get the server through the launcher (`gadk-launcher`, `web api`). To embed it
directly, enable the `server` feature of `gadk` and use `gadk::server`.

## Example

```rust
// Inside an async fn returning Result; `agent` is an `Arc<dyn gadk_agent::Agent>`.
use std::sync::Arc;
use gadk_agent::SingleLoader;
use gadk_server::rest::{LocalAddr, Server, ServerConfig};
use gadk_server::{authn, authz};
use gadk_session::InMemorySessionService;

let mut cfg = ServerConfig::new(Arc::new(InMemorySessionService::new()));
cfg.agent_loader = Some(Arc::new(SingleLoader::new(agent)));
cfg.bind_host = "127.0.0.1:8080".into();
cfg.allowed_origins = vec!["http://localhost:4200".into()];
cfg.authenticator = Some(authn::header("X-User-Id"));
cfg.authorizer = Some(authz::strict());

let server = Server::new(cfg)?;
let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
// The origin guard reads the address each connection was accepted on.
axum::serve(
    listener,
    server.router().into_make_service_with_connect_info::<LocalAddr>(),
)
.await?;
```

## Routes

`S` is `/apps/{app_name}/users/{user_id}/sessions` and `D` is `/dev/apps/{app_name}`.

| Route | Serves |
|---|---|
| `GET /health`, `GET /version` | `{"status":"ok"}` and gadk's version (`language` is `rust`), without authentication |
| `GET /list-apps` | the agent loader's app names |
| `GET`, `POST S`; `GET`, `POST`, `PATCH`, `DELETE S/{session_id}` | list, create, get, update and delete sessions |
| `POST S/{session_id}/rewind` | session rewind (below) |
| `GET S/{session_id}/artifacts`, `GET`, `DELETE …/artifacts/{artifact_name}`, `GET …/{artifact_name}/versions/{version}` | session artifacts (503 without an artifact service) |
| `POST /run`, `POST /run_sse`, `GET /run_live` | a run as one JSON array, as server-sent events, or over a WebSocket |
| `GET /debug/trace/{event_id}`, `GET /debug/trace/session/{session_id}`, `GET S/{session_id}/events/{event_id}/graph` (and their `D/…` forms), `GET D/build_graph`, `GET D/build_graph_image` | debug traces and agent graphs, only with `include_debug_api` |
| `GET D/metrics-info` | an empty eval metrics list |
| `D/builder…`, `D/tests…`, `D/eval_sets…`, `D/eval_results…`, `/apps/{app_name}/eval_sets…`, `/apps/{app_name}/eval_results` | 501 with a body naming the missing feature (`GET D/builder` answers an empty 200); run evals with `gadk-eval` |

Paths are relative to where the router is mounted; the launcher's `api` sublauncher puts it under
`/api` by default (`-path_prefix`). The Pub/Sub and Eventarc controllers in `rest::triggers` are
not in this table: the launcher mounts them at `POST /apps/{app_name}/trigger/pubsub` and
`…/trigger/eventarc`, also under `/api` by default (each trigger sublauncher has its own
`-path_prefix`).

## App state

State keys that start with `app:` are shared by every user of an app. A request that brings one, in
the `state` or an event (`actions.stateDelta`) of a create-session body or in the `stateDelta` of
`/run` or `/run_sse`, needs the authorizer's `can_write_app_state`. Without it the answer is `403`
with a text that names the keys, and nothing is stored or run. `authz::strict()` refuses every
caller; without an authorizer, and with `authz::noop()`, every caller may. A custom `Authorizer`
allows it unless it implements the method, also when it wraps `strict()`. State that the agent's own
tools and callbacks write is not checked.

`PATCH` of a session never writes `app:`, `user:` or `temp:` keys: it answers `400` when one differs
from the stored value. The Agent Engine server has no authorizer, so its `async_create_session`
stores the state it gets.

So `strict()` closes the direct ways through the REST API, and is not complete protection of `app:`
state. What remains:

- A caller talks to the agent. If a tool or callback writes an `app:` key, or an `output_key` is
  one, the caller can influence the value through the conversation, or through history sent with a
  create-session request. Check in the tool who may change what.
- The Agent Engine server, as above.
- Code of your own that writes to the session service, and other programs on the same database.
- Values stored before `strict()` refused them. Review the `app:` state of a running app once.

Do not put an `app:` key into an instruction (`{app:policy}`) if any of these can write it.

## Events in a create-session request

A create-session body can bring `events`, for example to recreate a session from exported history.
The caller can write anything in them, also in the agent's name, so they are history for the model
and nothing more. Compaction records, rewind markers, credential requests and calls of
`adk_request_confirmation` are dropped, and the other events do not decide which agent, step, node
or tool runs. A run therefore starts at the root agent, also where a sub-agent had the conversation,
and tool confirmations, task delegations and workflow pauses that were still open in the history
cannot be answered; ask again in the new session. The model does read the events and can be misled by
them, and so can your own tools, callbacks and agents if they read `Session::events`: use
`gadk_session::history::deciding` where they decide what to do.

## Session rewind

`POST /apps/{app_name}/users/{user_id}/sessions/{session_id}/rewind` with the body
`{"invocationId": "<id>"}` rolls the session back to just before that invocation
(`gadk_engine::rewind`): it appends one rewind event and answers it as JSON (`200`). It answers
`400` when the body is not JSON or `invocationId` is missing or empty, `404` when the session or
the invocation does not exist, `409` when the invocation was already rewound and `500` otherwise
(for example, session artifacts changed after the rewind point and the server has no artifact
service). It applies the same authorizer check as the other session routes. In session
responses, a rewind event carries `actions.rewindBeforeInvocationId`; an event sent in cannot
set it.

## Configuration notes

- `ServerConfig::new` sets the session service and leaves every other field at its default.
  Without an artifact service, the artifact routes answer 503.
- `bind_host` set to a loopback address turns on the DNS-rebinding Host check;
  `allowed_origins` lists the browser origins allowed to call the server (`*` turns the origin
  checks off).
- `max_payload_size` limits request bodies (zero or negative: 10 MiB).
- `debug_api_config.include_debug_api` serves the debug and agent-graph routes, which expose
  tool arguments and responses; do not enable it in production. Install `Server::debug_layer`
  in your `tracing` subscriber to feed them.

## Features

| Feature | Default | Adds |
|---|---|---|
| `agentengine` | no | `agentengine`: the Agent Engine server |
| `testutil` | no | Test fixtures (internal) |
