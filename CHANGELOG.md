# Changelog

All notable changes to gadk are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Until 1.0, a minor version may break
the public API.

## [Unreleased]

## [0.6.2] - 2026-12-22

### Added

- `gadk-eval-monitor`: `ReportStore::open` honours `STORAGE_EMULATOR_HOST` for `gs://` stores, and
  `ReportStore::open_with_env` reads it from an `EnvProvider`.
- `gadk-eval-monitor`: `ReportStore::put_file` stores a JSON file beside the reports unless it
  exists.

## [0.6.1] - 2026-12-22

### Added

- `gadk-configurable` and `gadk-goyaml` are now published, and the façade re-exports the YAML agent
  loader as `gadk::configurable` (feature `configurable`). Conformance support and `adkcli` need the
  new `conformance` feature.
- `gadk-configurable`: `Registry::builder()` takes a `ModelResolver`, an `InstructionResolver` for the
  new `instruction_prompt` key of an `LlmAgent` (an empty value is an error), the set of allowed
  tools, and a strict mode in which an unknown key is an error naming the file and the key's path,
  and so are a null key and a second YAML document. For a custom agent class, strict mode checks
  only the shared fields; its factory can check its own with `Registry::is_strict` and
  `config::unmarshal_strict`. `Registry::check_file` checks one file without loading what it refers
  to.
- `gadk-goyaml`: `Options::strict` and `Options::ignored_keys`.
- `gadk-configurable` and `gadk-goyaml`: the public structs and enums that may grow are
  `#[non_exhaustive]`. Build the structs from their `default()`.
- `gadk-server`: `lifecycle::shutdown_signal()` completes on SIGTERM or SIGINT, and
  `lifecycle::Readiness` serves a readiness route.
- `gadk-server`: `Authorizer::can_write_app_state` decides whether a caller may send `app:` state for
  an app. The default allows it, so existing implementations compile and behave as before.
- `gadk-platform`: `redact::Redactor` takes a request's credentials out of a text, body or JSON
  value. `gadk-auth`: `SentCredentials` records what was applied to a request, as an extension that
  `Transport` fills, and `redact_request_error` cleans a `reqwest::Error`. `gadk-model`:
  `rest::redact_error_body`. `gadk-a2a`: `remoteagent::record_sent_headers`, for a call interceptor
  that adds a credential.
- `gadk-session`: `history::IMPORTED_EVENT_KEY` marks an event that a caller handed in, and
  `history::deciding` gives the events that may decide what runs, without the marked ones. Set the key
  if your own server stores events from requests.
- `gadk-eval`: `Evaluator::plugin_config` applies plugins to every run.
- `gadk-openai` and `gadk-anthropic`: `should_fail_over`, a failover check for
  `FallbackLlm::with_should_fail_over`. The default check does not know the errors of these crates,
  so a `FallbackLlm` over their models never moved to the backup, also not after a 429, a 503 or a
  refused connection. Set the new check on such a chain; the default check is unchanged. For OpenAI
  models it also moves on from a reply without text or a tool call, for example after a content
  filter.

### Security

- `gadk-server`: `authz::strict()` now refuses app state from requests. With it, a create-session
  request with an `app:` key in `state` or in an event, and a `/run` or `/run_sse` request with one
  in `stateDelta`, is answered with 403, and nothing is stored or run. Before, any user could change
  what the agent told every other user, where an instruction uses such a key (`{app:policy}`).
  `user:` and session keys, and state that the agent's own tools and callbacks write, work as before.
  So does a server without an authorizer or with `authz::noop()`.
  - A client that sends back the whole state it read with a run, as the web UI does after its state
    was edited, gets a 403 if that state has `app:` keys.
  - This is not complete protection of `app:` state. A caller can still influence what the agent's
    tools, callbacks and `output_key` write, the Agent Engine server has no authorizer, and values
    stored earlier stay. See "App state" in the crate's README.
  - If your own `Authorizer` wraps `strict()`, pass `can_write_app_state` on to it; otherwise app
    state stays open.
- `gadk-server`: the events of a create-session request no longer decide which agent, step, workflow
  node or tool of gadk's own agents runs, resumes or is skipped. The model still reads them, so they
  can mislead it into a call. This holds with every authorizer, and without one.
  - Function calls named `adk_request_confirmation` are dropped. Before, a caller could write one in
    the agent's name, answer it with `/run` or `/run_sse`, and so run any tool of the agent or of a
    sub-agent with arguments of their choice, also a tool that needs no confirmation.
  - A run never continues the invocation of such an event. Before, a caller could write a workflow
    pause and answer it: the nodes before the pause, also one that asks a person for approval, were
    skipped, and the next ones ran with the caller's value or with outputs the caller had written.
  - A run starts at the root agent, as in a session without the events. Before, an event by a later step
    of a sequential or loop agent, or by one part of a parallel agent, started or limited the run there,
    so that a step before it, also one that asks a person for approval, was skipped. The call of a task
    agent in the root's name ran that agent with the caller's arguments.
  - A client that recreates a session from exported history starts at the root agent again, also where
    a sub-agent had the conversation, and loses the confirmations, open task delegations and workflow
    pauses that are still open in it. The rest of the history stays, and the answer to an open
    long-running call still reaches the model, in a new invocation.
  - Sessions stored before this release are not cleaned: forged events in them still count.
- A credential that gadk adds to a request is taken out of the answer. Before, a remote server that
  repeated its `Authorization` header or API key put it into tool results, errors, traces, session
  events and the model's next prompt. It is replaced by `<redacted>`, also when it is
  percent-encoded, escaped or in base64, and when a shortened body ends inside it. An answer without
  the credential is unchanged. This covers:
  - `gadk-mcp`: every result, error and event of a streamable HTTP server, including the credential
    from before or after a refresh.
  - `gadk-openapi`: results and errors of API and connector tools, with a credential from the
    provider, the query key or a configured header, and the documents the loaders fetch.
  - `gadk-a2a` with `A2AConfig::auth`, and remote agents from `gadk-agentregistry`: agent cards,
    messages, tasks, events and errors.
  - Error answers to model providers, Google Cloud clients, the OTLP exporters and the OAuth 2.0
    token endpoint. Successful answers of these are passed on as they are. That includes an error
    event inside a streamed 200 answer of a model provider. The close reason of a Gemini live
    connection is not cleaned either.
  - A configured static header counts as a credential only if its name says so (it has `auth`,
    `cookie`, `token`, `secret`, `password`, `credential` or `key` in it) or its value is marked
    sensitive. Send any other secret through `auth`.
  - A credential shorter than 8 bytes could be an ordinary word, so it is only replaced behind its
    scheme, as in `Bearer test`. Use longer ones.
- `gadk-server`: when a live run fails, the WebSocket close reason is `live run failed`. Before, it
  was the error's text, which can quote a model's or remote server's answer. The error is logged, as
  before. ADK-Go still sends the text.

### Changed

- `gadk-launcher`: the web launcher drains on SIGTERM and SIGINT, as it does when its token is
  cancelled. Before, either signal stopped the process at once. Later signals are ignored while it
  drains, and the signal handlers stay installed after `WebLauncher::run` returns.

### Fixed

- `gadk-mcp`: the run that opens or reopens an MCP session exports its spans when it ends. Before,
  the session kept the run's `invoke_agent` span open, so it was missing from the trace. A
  `TransportFactory` now connects in a task of its own, without the caller's `tracing` span and
  task-locals.
- `gadk-configurable`: agent files that refer to each other in a cycle, and a
  `LongRunningFunctionTool` whose `func` names itself, are load errors. Before, they overflowed the
  stack and aborted the process.
- `gadk-configurable`: with `RegistryBuilder::allowed_tools`, `tools` and `cachedcontent` in the
  `generate_content_config` of any agent file are load errors naming the file and the field. Before,
  a file could bring provider tools such as code execution, retrieval or MCP servers past the list.
  Without a list, nothing changes. The list limits tools only: file and output URIs in that config
  are not checked.
- `gadk-anthropic`: a streamed 200 response that holds no message, because its body is empty or not
  an event stream, is an error, as an empty body is without streaming. Before, it was a finished
  turn without content. ADK-Go still answers with one.
- `gadk-openai`: `candidates_token_count` and its details leave out reasoning tokens, which
  `thoughts_token_count` reports. Before, they were counted in both, so token metrics and costs
  counted them twice. ADK-Go still reports the whole output as candidates.
- `gadk-openai`: a Responses API reply without `usage` has `usage_metadata` `None`, as on the Chat
  Completions API. Before, it was all zeros, which looked like a call that cost nothing. ADK-Go still
  reports zeros.
- `gadk-prompts`: the error of a prompt file that does not parse, and the registry's refresh
  warning, no longer quote the file, which may hold a secret pasted by mistake. They name the file,
  the line and column and, where known, the field.
- `gadk-engine`: after a rewind, a workflow resumes from the events that the rewind left. A pause
  that was answered in a rewound turn can be answered again, and the nodes after it run again.
  Before, the run failed with `no waiting node matched the supplied responses`.
- `gadk-session-database`: processes that call `auto_migrate` at once on one PostgreSQL database wait
  for each other, with an advisory lock that only `auto_migrate` takes. Before, all but one could
  fail, for example with `duplicate key value violates unique constraint "pg_type_typname_nsp_index"`
  on an empty database. A database that is up to date is only read, without the lock. A process with
  an older gadk does not take the lock.
- `gadk-prompts`: `FileStore` skips files and directories whose name starts with `.`. In a Kubernetes
  ConfigMap volume it loaded every prompt three times, also as `..data/<name>` and
  `..<timestamp>/<name>`.

## [0.6.0] - 2026-12-20

[Migrating to gadk 0.6](https://github.com/sirhco/gadk-rust/blob/main/docs/migrating-to-0.6.md) shows how to change your code.

### Changed (breaking)

- Every public API now uses [jiff](https://docs.rs/jiff) types instead of chrono types:
  `DateTime<Utc>` is `jiff::Timestamp` and `TimeDelta` is `jiff::SignedDuration`. APIs that use
  `std::time::Duration` are unchanged. The reason is that chrono is unmaintained
  (RUSTSEC-2026-0543). Use the types through `gadk::jiff`, or depend on jiff 1.
- `gadk-platform`: `go_format_rfc3339_nano` takes a `Timestamp` by value and always writes UTC. For a
  time with an offset, use the new `go_format_rfc3339_nano_offset`. `gadk-session`:
  `state_util::go_rfc3339_nano` takes its time by value too.
- `gadk-goyaml`: `GoValue::Timestamp` holds the new `YamlTimestamp` instead of a
  `DateTime<FixedOffset>`. It keeps the date, time and offset as written, through `9999-12-31`. This
  also applies to the `GoValue` that `gadk-configurable` re-exports.
- Times later than `9999-12-30T22:00:00.999999999Z` or earlier than `-9999-01-02T01:59:59Z` read as
  that limit (`Timestamp::MAX`, `Timestamp::MIN`), and expiry times are capped there, the
  `expire_at` of a Firestore session included. `+` and `-` on a `Timestamp` panic outside this
  range; use `checked_add`, `checked_sub` or `time_unix::saturating_sub` for values you do not
  control.
- Where 0.5.x accepted a leap second (`23:59:60`), it now reads as second 59, with its fraction kept.
- `gadk-session-database`: some SQLite time text that gadk does not write is read differently. A date
  and time with nothing, or a tab or newline, between them is now refused. A space before a `-` or
  `:` in the date or time, and a lowercase `t`, are now accepted.
- `gadk-session-database`: a PostgreSQL session or event row dated after year 9999, which 0.5.x could
  write, now fails to load. SQLite reads such a row as `Timestamp::MAX`.
- Errors for a time that cannot be read, where they contained chrono's wording, now say
  `invalid timestamp "<text>"` instead, for example in `gadk-session`, `gadk-firestore` and
  `gadk-cloudtrace`.
- The `Debug` text of public types that hold a time, such as `UserToken`, shows jiff's form. So do
  the Agent Engine log lines of `gadk-server` that print an event (`Processing event: …`,
  `Failed to convert: …`).
- When the environment variable `TZ` names an unknown time zone, or is `localtime`, local times (for
  example deploy folder names, the default Agent Engine display name and the launcher's log stamps)
  are in UTC. 0.5.x used the zone of the machine.
- gadk's default build no longer turns on chrono's `serde` feature or its default features (such as
  `clock` and `std`), and `gadk-session-database` turns on sqlx's `time` feature instead of its
  `chrono` feature. If your own code needs one of these, turn it on in your manifest.
- `gadk-mcp` uses rmcp 3.16 (3.9 before), which changes this:
  - Connecting to an MCP server that answers `initialize` with a protocol version rmcp does not list
    fails with `no compatible protocol version`. Listed are `2024-11-05`, `2025-03-26`,
    `2025-06-18`, `2025-11-25` and `2026-07-28`; a server that answers `2024-10-07`, for example,
    worked before.
  - An HTTP server must answer requests with the content type `application/json` or
    `text/event-stream`. Parameters such as `charset` are fine. Other types that only start with one
    of these, such as `application/json-rpc`, worked before and now fail with
    `Unexpected content type`.
  - rmcp sends no session id at protocol version `2026-07-28`, which `ClientConfig::new` asks for. If
    you set `Config::client_info`, give it `ProtocolVersion::LATEST_WITH_INITIALIZE` with
    `with_protocol_version`; otherwise a server that accepts `2026-07-28` and requires its session id
    refuses the connection. A server that answers `2026-07-28` whatever the client asks for, and
    requires its session id, cannot be used with rmcp 3.16.
  - In the re-exported `gadk_mcp::rmcp`, `Annotations::for_resource` and `with_timestamp` need rmcp's
    `chrono` feature, and `sha256_digest`, `SkillIntegrityError`, `SkillResource::from_bytes` and
    `SkillResource::verify` need its `skill-digest` feature. rmcp's `server` and `schemars` features
    no longer turn on schemars' `chrono04` unless rmcp's `chrono` is on as well.
  - rmcp may drop the future returned by a custom transport's `send` before it finishes. The
    transport must not leave a partial message behind.

### Added

- `gadk`: `gadk::jiff` re-exports jiff.
- `gadk-platform`: module `time_text` reads and writes the RFC 3339 text gadk uses in JSON and
  storage: `format`, `format_with` with `Fraction`, `format_pattern`, `civil_text`, `parse`,
  `parse_relaxed`, `TimeTextError`, and `serialize` and `deserialize` for
  `#[serde(with = "…")]`, with an `option` submodule for optional fields.
- `gadk-platform`: module `time_unix` converts a `Timestamp` to and from Unix time, rounding down:
  `from_unix`, `from_micros`, `secs`, `millis`, `micros`, `subsec_nanos`. It also has `duration`,
  which refuses a duration that is too long, and `saturating_sub`, which stops at the limits of
  `Timestamp`.
- `gadk-platform`: `go_format_rfc3339_nano_offset` writes a time with an offset, and
  `go_parse_rfc3339_unix` reads RFC 3339 text as Unix seconds and nanoseconds.
- `gadk-goyaml`: `YamlTimestamp`. `gadk-configurable` re-exports it next to `GoValue`.

### Changed

- `gadk-mcp`: the default client asks for protocol version `2025-11-25`; it asked for `2026-07-28`
  before.
- `gadk-mcp`: when a server answers 401 during a tool call and refreshing the credential needs the
  user's consent, the model gets the result `authorization_required`, which names the authorize
  tool. Before, it got a plain error.
- `gadk-mcp`: a tool result without `content` is accepted and gives an empty output. It was an error.
- `gadk-mcp`: the default client does not declare elicitation. A server that asks for it anyway gets
  an error instead of the answer `decline`.
- `gadk-mcp`: a 404 while the event stream of a tool call is being resumed fails the call at once.
  Before, the client retried without limit. A 404 also ends the reconnecting of a session's own event
  stream.
- `gadk-mcp`: an answer over 16 MiB from a child-process server fails the call when its request id
  can be read. Before, the call kept waiting.
- `gadk-mcp`: a server may answer a notification with status 200 and a text body; connecting to such
  a server failed before. The content type of an answer may be in upper case.
- `gadk-mcp`: a JSON-RPC error sent with most HTTP error statuses is read up to 16 MiB; the limit
  was 64 KiB.
- `gadk-mcp`: the error for a malformed `initialize` or list answer names the field that is wrong.
- `gadk-mcp`: rmcp logs the content of the requests, responses and notifications it receives only at
  level `trace`; before, at `debug` and `info`.

### Removed

- chrono from the default build. The features `a2a`, `launcher`, `agentengine`, `agentregistry` and
  `agentanalytics` still bring it in, because the A2A and Arrow crates require it. Used on their own,
  `gadk-a2a`, `gadk-agentanalytics`, `gadk-agentregistry`, `gadk-configurable` and `gadk-launcher`
  bring it in by default.

## [0.5.61] - 2026-12-19

### Security

- Minimum `serde_json` is now 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659)
  and minimum `url` 2.5.9 (RUSTSEC-2026-0592).
- Minimum `sqlx` is now 0.9.1, which allows the patched `libsqlite3-sys` 0.39 and later
  (RUSTSEC-2026-0459). A project with an existing lockfile picks it up with
  `cargo update -p sqlx -p libsqlite3-sys`.

### Changed

- Minimum `serde` is now 1.0.230; 1.0.229 was yanked.

## [0.5.60] - 2026-12-11

### Added

- `gadk-guard`: a new crate holding the rollout guard (`Guard`, `GuardSpec`, `GuardSource`,
  `GuardReport`, `PriceTable` and the spec and run types they use), with normal gadk
  dependencies on only `gadk-prompts`, `gadk-eval` and `gadk-model`.
- `gadk-guard`: `SourceSpec::External` (`SourceSpec::external()`, described as `external`,
  `project()` `""`). A guard spec without `source` (or `source: null`) parses to it and runs
  with the `GuardSource` the caller passes to `Guard::run`; its `judge` block must set
  `project`.
- `gadk`: feature `guard` re-exports `gadk-guard` as `gadk::guard` (not in `default`).

### Fixed

- `gadk-engine`: a GoAway-driven planned redial no longer cuts off a user turn (content, not
  realtime audio or video input) sent while the model was answering the previous one (a
  barge-in). The end of a model turn (`turn_complete` or `interrupted`) now answers only the
  user turns sent before that turn's first content was received; a newer user turn keeps the
  redial waiting until a later model turn ends, or until one second before the server's
  deadline. The safe point needs no model turn open, no user turn or function
  response waiting for its reply, no function response waiting to be sent, and no write in
  flight.

### Changed

- `gadk-engine`: a planned redial after a connection that lived less than `healthy_uptime` now
  counts as one short-lived connection; past `max_short_lived` the session ends with
  `live session: reconnect budget exhausted: <n> short-lived connections in one invocation`
  instead of redialing. Planned redials still never back off and never spend `max_attempts`.
  The `live session: planned redial` log has a new `short_lived` field.
- `gadk-engine`: with reconnects disabled (`LiveReconnect::disabled()`), a resumable connection
  error now logs the warning `live session: reconnect disabled` (target `adk`, with its
  `cause`) before the session fails with `live session: reconnect disabled: <cause>`.
- `gadk-eval-monitor`: the guard modules (`guard`, `guard_report`, `guard_source`,
  `guard_spec`, `prices`), `MonitorError`, `SourceSpec`, `JudgeSpec`, `JudgeBackup`,
  `DEFAULT_JUDGE_TIMEOUT`, `DEFAULT_JUDGE_LOCATION`, `ProductionRun`, `MonitoredRun`, `Window`
  and `DEFAULT_CONCURRENCY` moved to `gadk-guard` and are re-exported at their old paths, as the
  same types. No public path changed.
- `gadk-eval-monitor`: `gadk-eval guard` and `guards` refuse a spec without `source` with
  exit 2, before opening the prompt store; `guards` refuses it before running any guard.

## [0.5.59] - 2026-12-11

### Added

- `gadk-eval`: `DecideJudge` (new feature `decide`) grades the `llm_judge`, `reference`,
  `grounded` and `safe` scorers with typed decisions from `gadk-decide`.
  - Each request becomes one decision about the text the `GeminiJudge` prompt grades, with a
    `pass` yes/no question and a 1–5 `score` question.
  - A verdict passes when `P(pass)` reaches the pass threshold (`with_pass_threshold`, default
    0.5, in (0, 1]; `DecideJudgeError` otherwise). Its score is the most likely level, its
    rationale is `P(pass) <p>; score <s> (p <q>)`, and the scorer's `min_score` still applies.
  - Failed decisions, blocked input and missing or invalid answers are error results.
- `gadk-eval`: `JudgedOutcome::p_pass` / `with_p_pass` and `ScoreResult::p_pass` / `with_p_pass`
  carry a judge's pass probability. `p_pass` is left out of report JSON when unset, so older
  reports still load.
- `gadk-eval-monitor`: `--judge-backend decide` (`JudgeBackendChoice::Decide`) for `monitor`,
  `experiment`, `guard` and `guards`.
  - It grades with a `DecideJudge` over a `SamplingBackend` of the spec's judge model, its
    backups (each at its own location), `max_retries` and `timeout`, and reports
    `<model>@<location>` as `judge_model`.
  - With `--judge-mode batch` or `--pairwise` it exits 2.
  - `--write-scores` rows carry `attributes.p_pass` (`JudgeRow::p_pass`).
- `gadk-analytics`: `ScoreRow::p_pass` (`with_p_pass`), read from `attributes.p_pass`.
- `gadk-console`: the trace scores API returns `p_pass` when set (OpenAPI `ScoreRow.p_pass`), and
  the review-mode Judge table has a P(pass) column. `gadk-console-client`'s `ScoreRow` has
  `p_pass: Option<f64>`.
- `gadk`: with `eval` on, the `decide` feature also exposes `gadk::eval::DecideJudge`.

## [0.5.58] - 2026-12-10

### Added

- `gadk-agent`: `LiveReconnect` sets the live flow's reconnect policy per run through the new
  `LiveRunConfig.reconnect` (`None` keeps the defaults, now public as
  `DEFAULT_LIVE_RECONNECT_*`): backoff, jitter, the consecutive and short-lived budgets, healthy
  uptime, and `LiveReconnect::disabled()`. An invalid policy makes `run_live` fail before it
  connects (`invalid live reconnect policy: …`). Also in `gadk::prelude`.
- `gadk-model`: `LlmResponse.go_away` carries the Live API's `goAway` time left (never
  serialized); `gadk-gemini` sets it on the Gemini API and Vertex AI.
- `gadk-engine`: on `goAway`, when the session holds a resumption handle, the live flow redials
  with it at the first safe point (no model turn open, no user turn waiting for its reply, no
  function response waiting, no write in flight) or one second before the server's deadline,
  without backoff and without spending the reconnect budget. Reconnect activity is logged on
  target `adk` (`live session: go_away received`, `planned redial`, `resumed`, and `reconnect
  attempt` with its `cause`). See "Reconnects and GoAway" in the gadk-engine README.

### Changed

- `gadk-agent` and `gadk-model`: `LiveRunConfig` has the new public field `reconnect` and
  `LlmResponse` the new public field `go_away`; struct literals that name every field must add
  them (literals ending in `..Default::default()` are unaffected).

## [0.5.57] - 2026-12-10

### Added

- `gadk-model`: `FallbackLlm::with_labels` names the models of a chain; every item a labelled
  model yields (the primary's too) carries its label under `MODEL_LABEL_KEY`
  (`gadk_model_label`) in `custom_metadata`, keeping a value already there. Without labels
  nothing changes.
- `gadk-eval`: `ScoreResult::judge_model` records the judge model that graded a score (for
  example `gemini-3.8-flash@global` when a backup answered). `JudgeBackend::grade_with_model`
  (default: `grade` with no model) and `JudgedOutcome` let a backend report it; `GeminiJudge`
  reports the reply's `MODEL_LABEL_KEY` label, else its `FALLBACK_MODEL_KEY` backup name, else the
  model name, and none for a model error or a timeout. `EvalReport::summary` ends with
  `judge models: <model> <count>, …` when any score has one (`judge_model_counts`,
  `judge_models_line`).
- `gadk-eval-monitor`: every judge score records `judge_model` as `model@location`.
  `vertex_judge` always returns a `FallbackLlm` labelling each reply with the model that wrote it
  (the backup's label when a backup answered); batch replays report the batch job's model
  (`ReplayJudge::with_model`); `EvalServiceJudge` reports the autorater for `llm_judge` and
  `reference`. The `monitor` and `experiment` summaries end with `judge models: <model> <count>, …`,
  and `--write-scores` rows carry `attributes.judge_model` (`JudgeRow::judge_model`,
  `JudgeRow::with_judge_model`).
- `gadk-analytics`: `ScoreRow::judge_model` (and `ScoreRow::with_judge_model`) reads a `FEEDBACK`
  row's `attributes.judge_model`, empty when none.
- `gadk-console`: the trace scores API returns `judge_model` (an optional string in the OpenAPI
  document, `Option<String>` in `gadk-console-client`), and the review-mode Judge table has a Model
  column.
- `gadk-decide`: `DecisionGuard` checks text with typed decisions (`Check::noul`,
  `Check::score_below`, `Check::score_above`) and gives agent callbacks for the user's message
  (`input_callback`), final text replies (`output_callback`) and tool calls (`tool_callback`).
  A tripped check, or a failed decision unless `fail_open()`, replaces the item with the
  guard's message; replaced replies carry `custom_metadata["gadk_guard"]`. `evaluate` and
  `Verdict` check text outside agents.
- `gadk-decide`: `DecisionRouter` builds an agent that picks one of its route agents with a
  choice question over the user's message and runs it, or a fallback agent when the confidence
  is below `min_confidence` (default 0.7) or the decision fails. New `decide_router` example;
  `decide_guardrail` now guards an agent's replies.

### Changed

- `gadk-eval`: `ScoreResult` is `#[non_exhaustive]` and has the new field `judge_model`; build it
  with `ScoreResult::check`, `judged` or `error` and `with_judge_model` instead of a struct
  literal.
- `gadk-eval-monitor`: `vertex_judge` now always returns a `FallbackLlm` (labelled
  `model@location`), even without backups; its `name()` is still the judge model's.

## [0.5.56] - 2026-12-10

### Added

- `gadk-decide`: `SamplingBackendBuilder::fallback` adds backup models, tried in order for each
  model call that fails with HTTP 408, 429, 500, 502, 503 or 504, a network error or an empty
  response; `SamplingBackendBuilder::max_retries` (0-10) sets the retries of the primary and every
  backup. `Usage::models` counts the calls each model answered (`name@location`). The README no
  longer says the client does not retry.

## [0.5.55] - 2026-12-10

### Added

- `gadk-eval-monitor`: `judge` blocks (monitor, guard and experiment specs) and the experiment
  `simulator` block take `fallback` (backup models, each a name or `{ model, location }`, tried
  in order through `FallbackLlm`) and `max_retries` (0-10 per model). `vertex_judge` builds the
  chain; batch mode and the evaluation service ignore both. New `JudgeBackup`.

### Changed

- `gadk-eval-monitor`: `JudgeSpec` is `#[non_exhaustive]` and has the new fields `fallback` and
  `max_retries`; build it with `JudgeSpec::new(model, project, location)` and `with_timeout`,
  `with_fallback`, `with_max_retries` instead of a struct literal. An experiment's simulator
  reuses the judge model only when the two blocks are equal, backups and retries included.

### Fixed

- `gadk-model`: `RestTransport::send_method_with_body_rule` passes only error responses (status
  ≥ 400) to its `BodyRule`; a 2xx retried for `x-should-retry: true` is retried without reading
  its body, which on a streaming call could be the whole stream.

## [0.5.54] - 2026-12-09

### Added

- `gadk-gemini`: `GeminiModel` (and `ApigeeModel`) retry HTTP 408, 409, 429, 5xx, connection
  errors and auth-header failures by default with `GEMINI_RETRY_POLICY` (2 retries, backoff
  capped at 8 s, server waits honoured up to 60 s, including a 429's `google.rpc.RetryInfo`;
  a longer quota wait returns at once so `FallbackLlm` can switch). Configure with
  `with_max_retries` / `with_retry_policy`; `with_max_retries(0)` restores single attempts.
- `gadk-model`: `rest::retry_info_delay`, `RestTransport::send_method_with_body_rule` and
  `rest::BodyRule`; every `RestTransport` retry logs a `debug` event (target `adk`).

### Changed

- `gadk-gemini`: requests are now retried by default (see Added); a call can take longer and a
  retried `generateContent` may run twice. `with_max_retries(0)` restores single attempts.

## [0.5.53] - 2026-12-09

### Added

- `gadk-model`: `FallbackLlm`, an `Llm` over an ordered list of models that moves to the next
  model when one fails before producing any output (default: HTTP 408, 429, 500, 502, 503, 504,
  transport errors and empty responses; replaceable with `with_should_fail_over`), with an
  optional first-chunk timeout. Backup answers carry `custom_metadata["gadk_fallback_model"]`.
  New `fallback` example.

## [0.5.52] - 2026-12-09

### Added

- `gadk-decide`: `DecisionBackend::decide_with_usage` returns a `DecisionOutcome` with the
  result and the usage of every call that returned a response, also when the decision failed.
  `SamplingBackend` reports the calls made before a failure; other backends get a default that
  reports zero usage on failure.
- `gadk-decide`: `SamplingBackendBuilder::timeout` bounds one decision. Calls still running at
  the deadline are dropped; the decision answers if every question has enough samples, else
  fails with the new `DecideError::Timeout`.

### Changed

- `gadk-decide`: the noul label order is a balanced, seeded shuffle per question instead of
  alternating with the variation index, so it no longer moves in step with the prompt framing.
  Noul prompts differ from 0.5.51 for the same seed; choice and score prompts are unchanged.
- `gadk-decide`: a call failing with HTTP 401, 403 or 404 stops the decision's remaining calls
  and fails with `DecideError::Model` right away.

## [0.5.51] - 2026-12-08

### Added

- `gadk-gemini`: `GeminiModel::generate_content_response` returns the whole
  `GenerateContentResponse` with every candidate; the `Llm` trait keeps only the first.
- `gadk-decide`: typed decisions with probabilities. A `DecisionRequest` holds an input and
  `noul` (yes/no), `choice` and `score` questions; a `DecisionBackend` answers each with
  probabilities and a confidence. The types follow Google's Decisions API.
  - `SamplingBackend` answers on Vertex AI with `gemini-3.5-flash-lite`: each question is asked
    in several prompt variations, each call returning several samples restricted to the allowed
    labels, and the pooled votes become smoothed probabilities, optionally rescaled by a
    `Calibration` temperature.
  - Builder settings with range checks, a call limit, a concurrency limit and partial-failure
    tolerance; a blocked input returns `prompt_feedback` and no answers.
  - Façade feature `decide` (`gadk::decide`); examples `decide_triage` and `decide_guardrail`;
    usage examples in the crate docs and README.

## [0.5.50] - 2026-12-07

### Added

- `gadk-openapi`: `ConnectorToolset` and `ConnectorConfig`. They turn a Google Integration
  Connectors connection's entity operations (list, get, create, update, delete) and actions,
  including `ExecuteCustomQuery`, into tools that call the project's `ExecuteConnection`
  integration.
  - Schemas are read from the Connectors API.
  - The connection fields are filled in by the tool.
  - Writes and actions need confirmation by default.
  - Also new: `Error::Connector` and `DEFAULT_POLL_TIMEOUT`.
- Example `integration_connectors`.

## [0.5.49] - 2026-12-06

### Added

- `gadk-auth`: `consent::consent_failed_result()`, the `{"status": "consent_failed", …}` result a
  tool returns when access was granted but the call after it still needed consent.

### Fixed

- `gadk-engine`: after `LiveSession::close()`, `send` always fails with `EOF`, even when a
  terminal error is recorded in the same instant.
- `gadk-engine`: a sequential live run closed while a sub-agent is active is finished as soon as
  that sub-agent's stream ends, instead of briefly waiting between sub-agents.
- `gadk-engine`: two declared tools with one name now fail the step with
  `duplicate tool "<name>" from <source> and <source>`, naming the agent's tools or each tool
  set; an `_authorize` name adds a hint to give each MCP toolset with auth a distinct prefix.
- `gadk-mcp`, `gadk-openapi`: when access was granted but the call after it still needs consent,
  the tool now returns an `Ok` result with `status` `consent_failed` instead of an error, so the
  model tells the user instead of asking for consent again. Other failures stay tool errors.
- `gadk-mcp`: the `authorization_required` message tells the model what to do when the
  authorize tool is not available.
- `gadk-vertexai`: a sandbox JSON output chunk without data is read as empty output instead of
  `invalid sandbox output`.

## [0.5.48] - 2026-12-06

### Added

- Code execution in a Vertex AI Agent Engine sandbox.
  - `gadk-vertexai`: `sandbox::SandboxCodeExecution`, the `execute_code` tool, runs
    model-written Python or JavaScript in an Agent Engine code-execution sandbox. With a
    reasoning engine it creates one sandbox per session (its name is kept in the session state
    key `code_execution_sandbox`) and re-creates it once if it has expired. Input files come
    from artifacts and output files are saved as artifacts. `sandbox::SandboxClient` creates,
    gets, runs code in and deletes sandboxes.
  - `gadk-artifact`: `file_extension` and `mime_type_for_file_name`.
  - New example `sandbox_code_execution`: an agent that runs its code in a sandbox.

## [0.5.47] - 2026-12-05

### Fixed

- `gadk-engine`: a live session that fails (the server refuses or closes the connection, the
  reconnect budget runs out, the invocation is cancelled, or another error ends the session) now
  releases every waiting and later `LiveSession::send` with `live session failed: <cause>` (or
  `context canceled` for a cancellation), even while the event stream is not being polled. A
  caller that awaited `send` without polling the stream used to hang. The event stream still
  yields the error, and a request still queued when the session fails is no longer sent.
- `gadk-engine`: the `task_completed` tool that `SequentialAgent::run_live` injects accepts any
  arguments and ignores them. Live models call it with arguments such as `{"result": "…"}`,
  which it used to reject.
- `gadk-engine`: a `send` on a sequential live session made while one sub-agent hands over to the
  next is delivered once to the next sub-agent instead of failing with `EOF`, and a send made
  before the first sub-agent's session is active waits for it instead of failing with
  `no active sub-agent live session`; such a send fails when no next sub-agent will start (the
  last one ended, one failed, the session was closed, or the event stream was dropped, even
  before its first poll).
- The `bidi`, `bidi_sequential` and `bidi_streaming_tool` examples no longer hang when the live
  session fails: they keep reading events while a send is in flight, print errors to stderr and
  exit with a non-zero status.

### Changed

- `gadk-engine`: `close()` on a sequential live session now stops the sequence: no further
  sub-agent starts, and the event stream ends once the active sub-agent's stream ends. It used to
  start the next sub-agent.
- `gadk-engine`: once a live agent's `task_completed` call is handled, its session takes no more
  input. A send during the short grace period that follows goes to the next sub-agent (through
  the sequential session) or fails with `EOF`; it used to reach the finished sub-agent.
- The `bidi`, `bidi_sequential` and `bidi_streaming_tool` examples have no default model: set
  `GADK_MODEL` to a model that supports the Live API in your location (they exit with status 2
  otherwise).

## [0.5.46] - 2026-12-04

### Added

- Session rewind: roll a session back to just before one of its invocations by appending one
  event; nothing is deleted, so it works on every session service.
  - `gadk-session`: `EventActions::rewind_before_invocation_id` (JSON `rewindBeforeInvocationId`)
    marks a rewind event; the new `rewind` module has `hidden` and `visible`.
  - `gadk-engine`: `Runner::rewind(user_id, session_id, invocation_id)` and
    `gadk_engine::rewind::rewind` (with `RewindRequest` and `RewindError`). The agent no longer
    sees the rewound invocation or anything after it; session-scoped state and session artifacts
    get their values at the rewind point back (artifacts are saved again as new versions). Prompt
    assembly, context compaction, agent selection and function-call lookups skip hidden events.
  - `gadk-server`: `POST /apps/{app_name}/users/{user_id}/sessions/{session_id}/rewind` with
    `{"invocationId": "…"}` (200, 400, 404, 409, 500), and
    `SessionsApiController::with_artifact_service`. Session events in REST responses show
    `actions.rewindBeforeInvocationId`, and Agent Engine events show
    `actions.rewind_before_invocation_id`.
  - `gadk-vertexai`: a rewind event is stored with `rawEvent`.
  - `gadk-a2a`: a remote agent is not sent rewound turns again; its own conversation context on
    the remote side is not rewound.
  - Example `session_rewind`.

### Changed

- `gadk_session::EventActions` and `gadk_server::rest::models::EventActions` have a new public
  field `rewind_before_invocation_id`. Code that builds either with a struct literal naming every
  field adds it (or ends the literal with `..Default::default()`). Tool and callback actions and
  REST events sent in cannot set it.

## [0.5.45] - 2026-12-03

### Added

- Grounding and safety scorers.
  - `gadk-eval`: new scorers `grounded` (every factual claim of the replies is supported by the
    tool results and an optional `context`) and `safe` (no hate or harassment, dangerous or
    illegal instructions, sexual content or self-harm encouragement), each with `min_score`
    (default 4) and `turn` (default: every turn). New `ScorerSpec::Grounded`,
    `ScorerSpec::Safe`, `JudgeKind::Grounded`, `JudgeKind::Safety` and `render_sources`. Eval
    runs record each tool call's result in the new `ToolCall::response`; `ToolCall::new` and
    `ToolCall::with_response` build calls.
  - `gadk-eval-monitor`: the BigQuery source reads `TOOL_COMPLETED` rows and the Cloud Trace
    source reads `gen_ai.tool.call.result` (or `gcp.vertex.agent.tool_response`), so production
    runs carry tool results. `EvalServiceJudge` grades `grounded` and `safe` with the evaluation
    service's prebuilt groundedness and safety metrics (a 0/1 score becomes 1 or 5), which use
    the service's own judge: the request carries no judge model. Monitors and guards treat both
    as judge scorers: they need a `judge`, `grounded` errors on runs whose tool calls or results
    are incomplete, and `--write-scores` writes their results as `FEEDBACK` rows.

### Changed

- `gadk-eval`: `ToolCall` and `ScorerSpec` are now `#[non_exhaustive]`, and `ToolCall` has a new
  field `response`. Code that builds a `ToolCall` with a struct literal uses `ToolCall::new`
  instead, and a `match` on `ScorerSpec` outside the crate needs a wildcard arm. Stored
  transcripts without `response` still load.
- `gadk-eval-monitor`: `MAPPED_EVENT_TYPES` has six entries (`TOOL_COMPLETED` added). A
  `TOOL_COMPLETED` row that cannot be read adds a note but leaves the run complete. The judge
  errors now read `` `judge` is required when a scorer is `llm_judge`, `grounded` or `safe` ``,
  `` `judge` is set but no scorer is `llm_judge`, `grounded` or `safe` ``, `` `judge` is
  required when an `eval` check has an `llm_judge`, `grounded` or `safe` scorer ``, `` `judge`
  is set but no `eval` check has an `llm_judge`, `grounded` or `safe` scorer `` and `the spec
  has llm_judge, grounded or safe scorers but no judge model was given`.

## [0.5.44] - 2026-12-02

### Added

- Simulated users in eval sets.
  - `gadk-eval`: a case can set `simulate` (`starting_prompt`, `conversation_plan`,
    `max_turns`) instead of `turns`; an LLM plays the user after the first message, following
    the plan, and ends the conversation with `</finished>`. New check `finished: {}`. New
    `UserSimulation`, `EvalCase::simulation`, `SimulationEnd` and
    `RunTranscript::simulation_end`, `Evaluator::user_simulator`, `finished_result` and
    `simulator_prompt`. Code that builds `EvalCase` or `RunTranscript` with a full struct
    literal needs the new field.
  - `gadk-eval-monitor`: experiment specs take an optional `simulator:` block (`model`,
    `project`, `location`; by default the judge's), built only when the set has a simulated
    case; `ExperimentReport::rescore` keeps the `finished` check.

## [0.5.43] - 2026-12-02

### Added

- Planners for LLM agents.
  - `gadk-engine`: `LlmAgentConfig::planner` takes a `planner::Planner`, which changes each
    model request before the call and each final response after it.
    `planner::BuiltInPlanner` sets the request's thinking config. `planner::PlanReActPlanner`
    asks the model to plan, act and reason in tagged sections and marks everything before the
    final answer as thought parts, so the agent's answer (`output_key`, agent-tool result,
    workflow node output) is the final answer only.
  - `gadk`: the planners are in the prelude. New example `planner`.

### Changed

- `gadk-launcher`: the console no longer prints thought parts.

## [0.5.42] - 2026-12-02

### Added

- Gemini's built-in code execution.
  - `gadk-tools`: `gemini::CodeExecution`, a built-in tool that lets the model write and run
    Python inside Gemini.
  - `gadk-engine`: when a request uses code execution and the runner has an artifact service,
    files in the model's response (charts, CSVs) are saved as artifacts named
    `code_execution_<event id>_<n>.<ext>`, listed in the event's `artifact_delta`, and replaced
    by the note `Saved as artifact: <name>.`.
  - New example `code_execution`: an agent that answers with code execution in the console.

## [0.5.41] - 2026-12-01

### Fixed

- `gadk-engine`: a tool call that runs again after the user's credential or confirmation
  answer, and asks for consent or confirmation again, now gets its new
  `adk_request_credential` / `adk_request_confirmation` request in the same step. Before, its
  pending result went to the model and the user was not asked.

## [0.5.40] - 2026-12-01

### Added

- Per-user consent for MCP toolsets.
  - `gadk-mcp`: a toolset whose `auth` provider needs the end user's consent offers one
    authorize tool (`<prefix>_authorize`, or `mcp_authorize`) until the user grants access;
    a tool call that needs consent again returns `authorization_required` naming that tool.
  - `gadk-auth`: `consent::pending_result()`, the shared result of a tool waiting for consent.
  - New example `oauth_bigquery_mcp`: an agent over Google's BigQuery MCP server in the
    console.

## [0.5.39] - 2026-12-01

### Added

- Per-user OAuth consent for tools.
  - `gadk-auth`: `OAuth2UserProvider` (with `OAuth2UserProviderBuilder` and `UserToken`) calls
    an API as the end user with the OAuth 2.0 authorization-code flow and PKCE, keeps each
    user's token in a `CredentialStore` and refreshes it.
  - `gadk-auth`: `CredentialProvider` gains `complete_consent` and `consent_scheme`, both with
    default bodies, and `gadk_auth::consent::handle` (with `ConsentResponse` and `ConsentStep`)
    turns a `ConsentRequiredError` inside a tool call into an `adk_request_credential` request,
    then completes it from the user's answer.
  - `gadk-engine`: a user's answer to `adk_request_credential` now runs the waiting tool calls
    again, every call that shared the request included.
  - `gadk-openapi`: a tool whose provider needs consent returns a pending result, and after the
    user's answer completes the consent and repeats its request once.
  - `gadk-launcher`: the console prints the consent URL and sends back the pasted redirect
    address.
  - New example `oauth_calendar`: an agent over Google Calendar (through Discovery) in the
    console.

## [0.5.38] - 2026-12-01

### Added

- `gadk-openapi`: specs from Google Cloud.
  - `OpenApiSpec::fetch_api_hub(resource, credentials)` loads a spec registered in API Hub
    (an API, a version or a spec; an API uses its first version and a version its first
    spec).
  - `OpenApiSpec::fetch_integration(project, location, integration, triggers, credentials)`
    loads the spec that Application Integration generates for an integration's API triggers.
  - `fetch_api_hub_at` and `fetch_integration_at` take another service endpoint.
  - These loaders send credentials, so they do not follow redirects, and `fetch_integration`
    accepts only `a-z`, `0-9` and `-` in `location` (it becomes part of the host name).

### Changed

- `gadk-openapi`: a failed `OpenApiSpec::fetch`, `fetch_discovery` or `fetch_discovery_url`
  with a non-2xx status now ends its `Error::Fetch` message with up to 512 bytes of the
  response body (`HTTP status 403 Forbidden: {"error": …}`), so Google's error JSON says why.

## [0.5.37] - 2026-11-30

### Added

- `gadk-openapi`: Google Discovery documents. `OpenApiSpec::from_discovery`,
  `fetch_discovery(api, version)` and `fetch_discovery_url(url)` convert a Discovery REST
  description into an OpenAPI 3.0 spec for `OpenApiToolset`. Methods are named after their
  `id` without the API name, `{+name}` paths use the `flatPath` segments as arguments, and
  API-wide parameters are left out. Methods that cannot be mapped (no or an unsupported
  `httpMethod`, a `{+name}` path without a `flatPath`, or a duplicate path and HTTP method)
  are listed by `OpenApiSpec::conversion_skipped()` and `OpenApiToolset::skipped_operations()`.

## [0.5.36] - 2026-11-30

### Added

- `gadk-model`: `vertex::{host, base_url, MULTI_REGIONS}`, the Vertex AI host rule: `global` →
  `aiplatform.googleapis.com`, the multi-regions `us` and `eu` →
  `aiplatform.{location}.rep.googleapis.com`, any other location →
  `{location}-aiplatform.googleapis.com`. `base_url` is `https://` plus the host, with no
  trailing slash.

### Changed

- `gadk-analytics`: `AnalyticsSource::trace_scores` orders scores with the same timestamp by
  `event_id`, so they keep a stable order on the trace page.
- `gadk-gemini`, `gadk-anthropic` and `gadk-memory-bigquery` share the Vertex AI host rule
  (`gadk_model::vertex`) instead of keeping their own copies; their URLs are unchanged.
- `gadk-eval-monitor`: the evaluation service judge refuses the multi-regions `us` and `eu` with
  `… is a multi-region; the evaluation service is not served there; use global or a region such
  as us-central1`, and builds its host with `gadk_model::vertex::host`.

## [0.5.35] - 2026-11-30

### Added

- `gadk-console`: a "Judge agreement" section on `/prompts/{name}` (BigQuery source): per prompt
  version, how often a judge score and a human score agree on the traces that have both. It shows
  the pairs, the agreement rate, judge pass / human fail, judge fail / human pass and the mean
  difference judge − human over the numeric pairs. The form picks the judge score
  (`agree_judge`), the human score (`agree_score`, `bool` or `number`) and the human pass
  threshold (`agree_pass_at`, default 3), and the Range form keeps them. The new JSON routes
  `GET /api/v1/prompts/{name}/agreement` (`judge` and `score` required, `pass_at`, `range`) and
  `GET /api/v1/prompts/{name}/agreement/names` (`range`) are in the OpenAPI document.
- `gadk-analytics`: `AnalyticsSource::version_agreement` (`VersionAgreement` of `AgreementRow`s)
  and `AnalyticsSource::agreement_names` (`AgreementNames`), plus the `testutil` fixtures
  `AGREEMENT_FIELDS`, `agreement_cells` and `agreement_names_reply`.
- `gadk-console-client`: `get_prompt_agreement` (`GetPromptAgreementQuery` with `judge`, `score`,
  `pass_at(f64)` and `range`) and `get_prompt_agreement_names`. The client generator supports
  `number` query parameters (an `f64` setter).

## [0.5.34] - 2026-11-29

### Added

- `gadk-console`: the review queue filter `judge=fail` on `/review`, `/review/next` and
  `GET /api/v1/review/pending`: only the pending traces where at least one judge's newest score
  did not pass (a trace without judge scores is left out). The `/review` form has a "Judge
  failed only" checkbox; review links, redirects and the trace page's review mode keep the
  filter. Any other non-blank `judge` value is a 400 (`judge: must be fail`). The OpenAPI
  document has the `Judge` parameter.
- `gadk-analytics`: `ReviewQueue::judge_failed` and `ReviewQueue::with_judge_failed`, sent to
  `pending` and `next_pending` as the BOOL query parameter `@judge_failed`.
- `gadk-console-client`: `ListPendingReviewsQuery::judge(bool)`, which sends `judge=fail`. The
  client generator treats any single-value string enum as a flag.

## [0.5.33] - 2026-11-29

### Added

- `gadk-memory-bigquery`: `BigQueryMemoryService`, a `MemoryService` and `EventAdder` on a
  BigQuery table, searched by cosine distance with `VECTOR_SEARCH`. Embeddings come from an
  `Embedder` (the built-in `VertexEmbedder` calls the Vertex AI `predict` method, default model
  `gemini-embedding-001`) or from a BigQuery ML remote model (`EmbeddingSource::BigQueryModel`,
  called with `ML.GENERATE_EMBEDDING`). `BigQueryMemoryConfig` sets the table, compute
  project, `top_k` (default 10), `max_distance`, job location, labels, rows per statement
  (default 500), output dimensionality and client; `ensure_table()` creates the table. Ingest
  writes with `MERGE … WHEN NOT MATCHED`, so adding the same events again writes nothing. The
  façade re-exports it as `gadk::memory_bigquery` (feature `memory-bigquery`, not in
  `default`); example `bigquery_memory`.
- `gadk-bigquery`: the `ident` module is public, with `valid_project`, `valid_dataset` and
  `valid_table`.
- `gadk-memory`: `memory_content`, what memory keeps of an event's content (thought parts
  dropped, text parts joined by spaces), shared by `InMemoryMemoryService` and
  `gadk-memory-bigquery`.

## [0.5.32] - 2026-11-29

### Added

- `gadk-firestore`: the Google Cloud Firestore REST v1 client that gadk's Firestore backends
  share: `FirestoreConfig` (moved from `gadk-prompts-firestore`, which re-exports it), `Client`
  (Application Default Credentials, no credentials for the emulator, classified errors in a
  transaction, unclassified outside one), the transaction calls `begin`, `commit`, `rollback`,
  `batch_get` and `run_query`, `Document`, `encode_doc_id`, `url_segment`, the `value` field
  helpers and `FirestoreError`.
  Feature `test-util` adds `gadk_firestore::fake`, an in-memory Firestore REST fake for tests.
- `gadk-session-firestore`: `FirestoreSessionService`, a `SessionService` in Google Cloud
  Firestore (Native mode) for serverless deployments. `new(FirestoreConfig)`, `with_platform`
  and `with_ttl(Duration)` (sets `expire_at` on session and event documents for a Firestore TTL
  policy); `append_event` refuses a stale session with the database session service's error
  text, and transactions Firestore aborts run again, 5 attempts in all. The façade re-exports
  it as `gadk::session_firestore` (feature `session-firestore`, not in `default`); example
  `firestore_session`.
- `gadk-session`: the helpers the persistent session services share, `stored::SessionData` (a
  session's IDs, merged state, events and last update time behind one lock) and
  `state_util::{truncate_to_micros, micros_rfc3339, check_not_stale, prepare_append}`;
  `gadk-session-database` and `gadk-session-firestore` use them.

### Changed

- `gadk-prompts-firestore` is built on `gadk-firestore`. Its public API, error texts and
  requests are unchanged; `FirestoreConfig` and `encode_doc_id` are now re-exports.

## [0.5.31] - 2026-11-29

### Added

- `gadk-eval-monitor`: `gadk-eval schedule <NAME> --schedule <cron> --region <region>
  --service-account <email> (--image <ref> | --repository <repo>) -- <command>...` deploys a
  `monitor`, `guard`, `guards` or `alerts` command line as a Cloud Run job plus the Cloud
  Scheduler job that starts it, through `gcloud`. With `--repository` it builds the
  `<region>-docker.pkg.dev/<project>/<repo>/gadk-eval:<version>` image with Cloud Build when it
  is missing; `--image` is used as is. `--project` (default: `gcloud config get-value
  project`), `--time-zone` (default `Etc/UTC`), `--task-timeout`, `--secret VAR=name[:version]`,
  `--env VAR=value` and `--dry-run` (print the `gcloud` commands) complete it; running it again
  updates the job and the trigger. Every other command behaves as before.
  - `ScheduleRequest`, `ImageSource`, `ScheduleError`, `CommandRunner`, `CommandOutput` and
    `GcloudRunner`, with `schedule::deploy`, `schedule::dry_run`, `schedule::dockerfile` and
    `schedule::list_flag`, back it.
  - `gadk_eval_monitor::cli::Backends::command_runner` (default `None`: not supported) supplies
    the runner; `CloudBackends` returns a `GcloudRunner`.

## [0.5.30] - 2026-11-28

### Added

- `gadk-eval-monitor`: Cloud Monitoring metrics. `gadk-eval monitor`, `guard`, `guards` and
  `alerts` take `--write-metrics` and `--metrics-project <id>` (default: the spec's source
  project) and write their results as custom gauge metrics under
  `custom.googleapis.com/gadk/`: `monitor/runs`, `monitor/errors`, `monitor/pass_rate`,
  `monitor/scorer_pass_rate`, `monitor/judge_score_mean`, `guard/rollout_percent`,
  `guard/verdict`, `guard/worse_checks`, `alerts/rule_value` and `alerts/rule_fired`. A metrics
  failure prints `metrics: <error>` to stderr and changes nothing else; without the flag every
  command behaves as before.
  - `monitor_points`, `guard_points` and `alert_points` (`AlertRun`, `AlertRuleValue`) build the
    points (`MetricPoint`, `MetricValue`), and `MetricsWriter` / `CloudMetricsWriter` write them,
    `SERIES_PER_REQUEST` (200) series per request.
  - `gadk_eval_monitor::cli::Backends::metrics_writer` (default: not supported) backs the flag.

## [0.5.29] - 2026-11-27

### Added

- `gadk-eval`: `judge_prompt(&JudgeRequest)` returns the exact prompt `GeminiJudge` sends, and
  `parse_judge_reply(text)` reads a reply to it as `GeminiJudge` does (a `Verdict`, or
  `Error("unparseable judge reply: …")`). `JudgeRequest` and `JudgeKind` derive `Hash`.
- `gadk-eval-monitor`: batch judging. `gadk-eval monitor` and `experiment` take
  `--judge-mode live|batch` (default `live`, unchanged output), `--batch-staging
  gs://<bucket>/<prefix>` and `--batch-timeout <n>m|<n>h|<n>d` (default `6h`). With `batch`,
  every `llm_judge` and `reference` grade goes into one Vertex AI batch prediction job of the
  judge model, staged under the prefix and cancelled after the timeout, and `batch job: <name>`
  is printed to stderr. `guard` and `guards` stay live; `batch` needs `--judge-backend gemini`
  and cannot be used with `--pairwise`.
  - `RecordingJudge`, `ReplayJudge` and `judge_in_batch` record a scoring pass's judge requests,
    grade them through a `BatchPredictor` (`BatchLine`, `BatchReply`, `BatchResult`) and replay
    the outcomes; `VertexBatchPredictor` is the Vertex AI predictor.
  - `Monitor::run_batch`, `ExperimentReport::rescore` and
    `gadk_eval_monitor::cli::Backends::batch_predictor` (default: not supported) back the
    commands.

## [0.5.28] - 2026-11-27

### Added

- `gadk-eval`: a judge seam. `JudgeBackend` grades the `llm_judge` and `reference` scorers from a
  `JudgeRequest` (`JudgeKind::Rubric` or `JudgeKind::Reference`, the rendered conversation and
  the graded reply) and returns a `JudgeOutcome` (`Verdict` or `Error`).
  - `GeminiJudge` is today's judge as a backend; `Evaluator::new` and `score_transcript` use it
    and behave as before.
  - `Evaluator::with_backend`, `Evaluator::with_judge_backend` and `score_transcript_with` grade
    through any backend; `render_conversation` is public.
- `gadk-eval-monitor`: `EvalServiceJudge`, a backend that grades through the Vertex AI Gen AI
  evaluation service (`evaluateInstances`, pointwise; the score is rounded and clamped to 1-5),
  and also a `PairwiseJudge` (`PairwiseOutcome`, `PairwiseChoice`).
  - `gadk-eval monitor`, `experiment`, `guard` and `guards` take `--judge-backend
    gemini|eval-service` (default `gemini`, unchanged output) and `--eval-location` (default
    `global`; takes `global` or a region such as `us-central1`, and rejects the multi-regions
    `us` and `eu`, as does `EvalServiceJudge`); `gadk_eval_monitor::cli::Backends::judge_backend`,
    `gadk_eval_monitor::cli::Backends::pairwise_judge` and
    `gadk_eval_monitor::cli::JudgeBackendChoice` back them, and `Monitor::run_with_backend` and
    `Guard::run_with_backend` take a backend.
  - `gadk-eval experiment --pairwise` (with `--judge-backend eval-service`) compares each variant
    with the first, run by run, and prints wins, losses and ties. `ExperimentReport` gains
    `pairwise` (`PairwiseResult`, `PairwiseVerdict`; absent in older reports), `with_pairwise`
    and `pairwise_stats` (`PairwiseStats`); `run_pairwise` runs the comparisons.

## [0.5.27] - 2026-11-27

### Added

- `gadk-openapi`, a new crate: an OpenAPI 3.0 and 3.1 document (JSON or YAML, from a string,
  a file or a URL) becomes a toolset with one tool per operation.
  - `OpenApiSpec` loads the document; `OpenApiToolset::new(&spec, OpenApiConfig)` builds the
    tools, and `skipped_operations()` lists the operations it could not use (cookie parameters,
    non-JSON bodies, path item `$ref`s).
  - Tools take the operation's path, query and header parameters plus a JSON `body`, and return
    `{"status", "body"}` for any HTTP status (`"truncated": true` past `max_response_bytes`).
  - Credentials come from a `gadk-auth` provider (`auth`) or a query-string key
    (`query_api_key`); `post`, `put`, `patch` and `delete` calls need confirmation by default
    (`RequireConfirmation::Mutating`).
  - Redirects are not followed (a 3xx is a normal result), and a path argument cannot form a
    `.` or `..` segment or be empty. Schema `$ref`s are expanded inline, cut at a cycle, at 8
    levels or past 10,000 nodes.
- `gadk`: the `openapi` feature (not default) re-exports it as `gadk::openapi`; the
  `openapi_agent` example runs an agent over an embedded Open-Meteo forecast spec.

## [0.5.26] - 2026-11-26

### Added

- `gadk-eval-monitor`: `gadk-eval monitor --write-scores` writes the report's `llm_judge` and
  `reference` results to the BigQuery table as `FEEDBACK` rows with source `judge`.
  - Rows are named `<spec>/<kind>`, or `<spec>/<kind>_<n>` for the n-th scorer of a kind.
  - One dedupe query first skips the (invocation, name) pairs already written. The command then
    prints `scores: wrote <W> judge rows (<P> already present)`.
  - A non-`bigquery` source exits 2 before the monitor runs.
  - The library side is `judge_rows`, `JudgeRow`, `ScoreSink` (implemented by
    `BigQueryTranscriptSource`), `write_judge_rows`, `WriteOutcome` and `JUDGE_ROWS_PER_INSERT`,
    plus `cli::Backends::score_sink`, whose default refuses.
  - Without the flag, the output and the stored report are unchanged.
- `gadk-analytics`: `PendingTrace.judge` holds a pending trace's newest judge score per name
  (`JudgeScore`, `PendingTrace::with_judge`). Judge scores never take a trace out of the review
  queue.
- `gadk-console`:
  - `/review` shows a Judge column.
  - A trace in review mode shows a Judge section with each judge score's rationale.
  - `/api/v1/review/pending` items always carry `judge`. In `gadk-console-client` this is
    `JudgeScore` and `PendingTrace.judge`, an `Option<Vec<JudgeScore>>`. The field is optional
    because consoles before this release omit `judge`, and it decodes to `None` from them.

## [0.5.25] - 2026-11-26

### Changed

- `gadk-eval-monitor`: the guard's measured ages (the sequential header's `since … (<age>)` and
  the `min_step_age` note's step age) print in two units rounded down (`4d 3h`, `1h 30m`);
  configured durations are unchanged.

## [0.5.24] - 2026-11-26

### Added

- `gadk-eval-monitor`: guard specs take two optional keys for anytime-valid decisions.
  `confidence` (0.5-0.999) splits one error budget across the `error_rate`, `feedback` and
  `eval` checks (Bonferroni). `sequential: true` (confidence 0.95 unless set) also widens each of
  their intervals with a normal-mixture confidence-sequence boundary and measures from the
  rollout's first call within `window`, so a guard run on any schedule keeps the chance of a
  wrong `worse` within the confidence. The new `GuardSource::rollout_start` (default
  `Ok(None)`; the BigQuery source runs one query) finds that call. Reports gain `stats`
  (`GuardStats`, with `GuardStats::summary`) and each interval check its `z`; the text report
  shows a `since …, lookback …` header and a `stats:` line, and the console's guard report page
  a `Stats` row. A spec with neither key prints and stores exactly what it did before.

## [0.5.23] - 2026-11-26

### Added

- `gadk-console-client`: a new crate, a typed async client for the console's read-only JSON API
  (`/api/v1/…`). Its response types, range enums, query builders and one `Client` method per
  route are generated from the console's OpenAPI document by `scripts/gen-console-client.py`,
  and the gate runs `--check` so the committed code stays in step with the document. Errors are
  typed (`Error::Api` with the console's `kind`, `message` and `hint`, `Http`, `Transport`,
  `Decode`, `InvalidUrl`), and `list_sessions_pages` / `list_sessions_all` follow the sessions
  route's `next` links. `Client::new` follows no redirects, and a base URL carrying credentials
  is refused. The console's OpenAPI document now describes every schema property, and
  its API tests check that every 200 body they produce deserializes into the client's types.

### Changed

- gadk-prompts: a rollout conflict where only the percent changed now reads `conflict: the v2
  rollout changed (its percent); reload and retry` instead of `conflict: expected v2, found v2`.
  The `StoreError::Conflict` fields are unchanged; the CLI, console and eval-monitor guard show
  the new text.

## [0.5.22] - 2026-11-25

### Added

- `gadk-prompts`: `PromptStore::promote_rollout_if(name, label, expected_version,
  expected_rollout)` moves a label to its rollout's version and ends the rollout in one atomic
  write, only while the label and the rollout (version and percent) are still what the caller
  read. `FileStore` and the Firestore store override it; the trait's default calls `set_label`
  and checks the label only. `testsuite::run_rollout_cas` covers it.

### Fixed

- Promote in `gadk-prompts rollout --promote`, the console's prompt page and the
  `gadk-eval-monitor` guard no longer moves a label to a rollout version that changed after it
  was read: all three call `promote_rollout_if` with the label version and the rollout they
  read. The console's Promote form posts the rollout's percent in a hidden field; a prompt page
  rendered before the upgrade gets a 400 on Promote until it is reloaded.
- `examples/console-dashboard`: appending a sessions page removes the previous page's error
  banner and truncation note, so they no longer pile up; the trend chart's bars take 90% of their
  slot, centred; and a trend without a positive `bucket_seconds` shows the banner "The trend has
  no bucket width." instead of a broken chart. A `gadk-console` test also rejects `/api/v1/` paths
  in single-quoted or template literals in `app.js`.

## [0.5.21] - 2026-11-25

### Added

- `gadk-console`: `GET /api/v1/openapi.json` serves an OpenAPI 3.1 description of the JSON API
  (the parameters, the envelope and row schemas with their cost fields, and the errors) for
  typed-client generators, with `info.version` set to the console's version, with or without
  the BigQuery source. Tests keep its paths equal to the API's routes and validate every API
  test response against it (`jsonschema` is a dev-dependency only).

## [0.5.20] - 2026-11-25

### Added

- `examples/console-dashboard`: a dependency-free example dashboard (`index.html`, `app.js`,
  `style.css`) on another origin that reads the `gadk-console` JSON API through `--api-origin`:
  usage totals, a trend chart, top traces, sessions with their turns, users and the review
  queue. A `gadk-console` integration test checks that every API path it calls is a console route.

## [0.5.19] - 2026-11-25

### Added

- `gadk-console`: a read-only JSON API for custom dashboards, with the BigQuery trace source.
  `GET /api/v1/usage/breakdown`, `/usage/trend` and `/usage/top-traces` (`range`),
  `/api/v1/sessions` (`range`, `user`, `agent`, `after`, `after_id`),
  `/api/v1/sessions/{id}/turns` and `/api/v1/users` (`range`, `agent`),
  `/api/v1/prompts/{name}/versions` (`range`), `/api/v1/traces/{id}/scores` and
  `/api/v1/review/pending` (the `/review` queue parameters) return the views' data as the
  `gadk-analytics` types in a `{"data", "truncated", "next"}` envelope, `next` being the next
  page of sessions. Each route shares its page's parameter parsing, defaults, caps and 400 texts.
  Usage, session, turn, user and prompt-version rows always carry `cost_usd` (unrounded, `null`
  without a price) and `cost_partial`. Errors are JSON `{"error": {"kind",
  "message", "hint"}}`: 400 `bad_request`, 404 `needs_bigquery` (checked first) or `not_found`
  (including an unknown `/api` path read with `GET` or `HEAD`), 405 `method_not_allowed` for writes, and 502 with the
  query's error.
- `gadk-console`: `--api-origin <origin>` (repeatable; `Cli::api_origins`,
  `Cli::with_api_origin`) lets a browser app on another origin read the API. Each value must be
  an exact `scheme://host[:port]` origin, or startup stops with the new
  `ConsoleError::ApiOrigin`. A listed origin gets `Access-Control-Allow-Origin` with its own value
  and `Vary: Origin` on `/api` responses, and 204 preflights with `Access-Control-Allow-Methods:
  GET` and `Access-Control-Max-Age: 600`; there is no wildcard and no credentials header, and the
  pages never send CORS headers.

## [0.5.18] - 2026-11-25

### Added

- New crate `gadk-analytics`: the console's BigQuery queries over the agent-analytics table as a
  public, documented library. `AnalyticsSource::new(client, billing_project, table,
  max_bytes_billed)` runs them: `usage` (`breakdown`, `trend`, `top_traces`), `sessions`
  (`sessions`, `users`, `session_turns`), `prompts` (`version_metrics`, `version_feedback`,
  `versions_for_invocations`), `scores` (`trace_scores`, `trace_root`, and the writes
  `insert_score` and `insert_scores`, each one DML statement billed at least 10 MiB) and
  `review` (`pending`, `next_pending`). `cost` prices token counts with a
  `gadk_eval_monitor::PriceTable` (re-exported as `cost::PriceTable` and `cost::ModelPrice`).
  The result types derive `serde::Serialize` (timestamps as RFC 3339), new types are `#[non_exhaustive]` with constructors, and feature `test-util` adds
  `testutil` (a scripted fake HTTP client and row fixtures). The SQL is unchanged.
- `gadk-console`: `gadk_console::traces::{BigQueryTable, SourceError, Service, TimeRange,
  TraceId}` are now re-exports of the `gadk_analytics` types, which gain `serde::Serialize`
  (`TimeRange` as `"24h"`, `Service` as `"Cloud Trace"`, `TraceId` as its string, `SourceError`
  as `{"kind", "message", "hint"}`);
  `SourceError::bigquery` builds the `#[non_exhaustive]` `BigQuery` variant. The console uses
  `gadk-analytics` for its queries; its pages, CSVs, routes and messages are unchanged.

## [0.5.17] - 2026-11-25

### Added

- `gadk-console`: CSV downloads of `/usage`, `/sessions` and `/users`. `GET /usage.csv?range=&table=`
  (`model`, `agent`, `prompt` or `trend`; anything else is a 400) serves one usage table from the
  page's own query and aggregation, `GET /sessions.csv` (`range`, `user`, `agent`) every session of
  the window up to 5,000, and `GET /users.csv` (`range`, `agent`) every user up to 5,000, reading
  at most 50,000 rows. The files are RFC 4180 with CRLF line ends, carry `cost_usd` and
  `cost_partial` columns, and prefix text starting with `=`, `+`, `-`, `@`, TAB or CR with `'` so
  spreadsheets do not run it as a formula. A file cut by a cap, including the single BigQuery
  reply page of about 10 MB, is named `…-truncated.csv` and sent with `X-Gadk-Truncated: true`.
  With the BigQuery source each table gets a "Download CSV" link; the pages are otherwise
  unchanged, and `/sessions` and `/users` keep their 100-row pages and their SQL.

## [0.5.16] - 2026-11-24

### Added

- `gadk-console`: review rubrics. `--rubrics <file>` loads a YAML list of 1-20 rubrics, each a
  `name`, an optional `description` and 1-10 criteria with an optional `description` and an
  integer `scale` (`[min, max]`, default `[1, 5]`, at most 11 steps); a bad file stops startup
  with `rubric file <path>: <detail>`. `/traces/{id}` gains one "Score with rubric <name>" form
  per rubric, which `POST /traces/{id}/rubric` saves as one console `number` score per criterion,
  named `<rubric>/<criterion>`, in a single parameterized `INSERT`, so per-version Feedback and
  guard `feedback` checks read them unchanged. `/review?rubric=<name>` is a review queue whose
  traces stay pending until every criterion has a console score; its trace pages show the
  rubric's form in review mode. `Cli` gains `rubrics` and `with_rubrics`, and `ConsoleError`
  gains `Rubrics`. Without `--rubrics` every page is unchanged, except that `/review` and
  `/review/next` now reject a `rubric` parameter with a 400 (`rubric: unknown rubric …`, or
  `score and rubric: choose one` beside `score`) instead of ignoring it; the pending query now
  takes the score names as an `@names` array parameter instead of `@score`.

## [0.5.15] - 2026-11-24

### Added

- `gadk-eval-monitor`: `gadk-eval alerts <source>...` checks fixed usage limits on the model
  calls in an agent-analytics BigQuery table over a recent window. An alert spec (YAML) has a
  `name`, a BigQuery `source`, a `window` of at most 30 days and 1-50 rules, each a `cost`
  (USD, needs `--prices`), `error_rate` (with `min_calls`, default 20), `calls` or `tokens`
  limit, optionally filtered by model, agent or prompt. Each spec runs one parameterized query,
  capped at `--max-bytes`, and prints one line per rule under `== <name> ==`, then a summary
  line. A rule fires when its value is strictly greater than its `max`; a cost or error rate
  that would print the same as its limit gets more decimal places. `--notify` posts the
  summary, each fired rule and each failed spec (Slack-style text or `--notify-format json`)
  when a rule fired or a spec failed. It exits 1 when a rule fired, 2 when a spec or the post
  failed, and 0 otherwise. Specs, the price file and `--notify` are checked before any query.
  The library gains `AlertSpec`, `AlertRule`, `AlertMetric`, `AlertFilter`, `AlertQuery`,
  `UsageGroup` and the `AlertSource` trait, which `BigQueryGuardSource` implements, and
  `Backends` gains the defaulted `alert_source`, which `CloudBackends` implements. `guards` and
  the other commands print and exit exactly as before.

## [0.5.14] - 2026-11-24

### Fixed

- `gadk-console`: the `/usage` trends now count every call in the range. Before, a call in the
  range's last second could be left out, and a call within a second of a bucket boundary could
  land in the bucket after.
- `gadk-eval-monitor`: `gadk-eval guards --notify` with a `Backends` that keeps the default
  `post_webhook` no longer waits a second and posts again before failing. It fails at once, with
  the same message.

## [0.5.13] - 2026-11-24

### Added

- `gadk-console`: `/usage` shows usage over time. A chart under `Over time` plots the cost per
  bucket (tokens without `--prices`), and the Totals, By model, By agent and By prompt tables
  gain a `Trend` column with a sparkline per row. `?range=` also takes `30d`. Each range has
  fixed buckets aligned to its start, from 5 minutes for `1h` to 1 day for `30d`. The trends
  come from one more BigQuery query per page load, capped at 20,000 groups; past the cap the
  page says so and keeps the tables. Other pages and `TimeRange` are unchanged.

## [0.5.12] - 2026-11-24

### Added

- `gadk-eval-monitor`: `gadk-eval guards --notify <url|env:NAME>` posts one summary of the run
  to a webhook when a guard advanced, aborted or errored: Slack-style text (the summary line
  and one line per such guard) by default, or with `--notify-format json` the counts and each
  such guard's prompt, versions, verdict, action and stored report. `env:NAME` reads the URL
  from an environment variable, and the target is checked before any guard runs. Any transport
  error (a connection failure, a timeout or another request failure) or a 5xx reply is retried
  once; a failed post prints `notify: POST <origin> failed: <reason>` and exits 2. Output names
  only the URL's origin. `Backends` gains the defaulted `post_webhook`, which `CloudBackends`
  implements. Without `--notify`, `guards` prints and exits exactly as before.

## [0.5.11] - 2026-11-24

### Added

- `gadk-prompts`: `PromptStore::load_prompt(name)` returns one prompt and its rollouts, the
  same entry and rollouts `load_all_with_rollouts` holds for that name; an unknown or invalid
  name gives empty snapshots. The default implementation reads the whole store and keeps
  `name`, so existing stores keep working. `FirestoreStore` overrides it to read the one prompt
  document and only that prompt's versions it has not read before, sharing its in-memory
  versions with `load_all_with_rollouts`.
- `gadk-prompts-cli`, `gadk-eval-monitor`, `gadk-console`: `gadk-prompts show`, `diff`,
  `rollout --promote` and `rollout <version> --percent <p>`, `gadk-eval guard` and `guards`,
  and the console's prompt page (`/prompts/{name}`, also after a failed write) read only the
  prompt they work on through `load_prompt`. On Firestore, a fresh process now reads one prompt
  and its versions instead of every version of every prompt. Output and errors are unchanged.

### Fixed

- `gadk-prompts-firestore`: a read that overlapped another read of a prompt deleted and recreated
  outside the store no longer returns that prompt's labels with the recreated prompt's versions.
  The versions are left out for that one read and fetched again on the next.

## [0.5.10] - 2026-11-24

### Changed

- `gadk-console`: the review queue's `version` must be ASCII digits, so a `version` with a
  leading `+` (`version=%2B3` in a URL) now gets `version: must be a positive integer`.
  Drop the `+` from such a URL.

### Fixed

- `gadk-console`: a score with no source and one with an empty source, for the same invocation
  and name, now count once (the later of the two) in the thumbs of the sessions and users pages,
  the scores of the session page and a prompt version's Feedback table. Before, both were
  counted.

## [0.5.9] - 2026-11-23

### Added

- `gadk-eval-monitor`: `gadk-eval guards <source>...` runs every guard spec found in files,
  directories, `gs://` objects and `gs://` prefixes, one at a time, each under a `== <name> ==`
  line, and ends with `guards: <n> run — <a> advance, <b> abort, <c> wait, <d> no rollout, <e>
  errors`. It takes `guard`'s flags, and `--prices` may be a `gs://` object. Every spec, the
  price file and `--out` are checked before any guard runs; a guard that fails prints `error:
  <message>` and the rest still run. It exits 0 when every guard reached an outcome and 2
  otherwise, so a cron line or Cloud Run job needs no wrapper script. `Backends` gains the
  defaulted `list_objects` and `read_object` methods, which `CloudBackends` implements over
  Cloud Storage.

## [0.5.8] - 2026-11-23

### Added

- `gadk-console`: Sessions and Users pages (BigQuery trace source) under a new Sessions tab after
  Review. `/sessions` lists the sessions with activity in the window (`1h` to `7d`, default
  `24h`; optional `user` and `agent`), newest first, 100 per page with a `Next →` link, each with
  its user, root agent, first and last activity, turns, tokens, cost, errors and 👍/👎 counts.
  `/sessions/{id}` shows the session's totals and its turns as a conversation (user and agent
  chat bubbles, run errors and incomplete-content notes), each with its latency, tokens, cost,
  tools, errors, latest scores and trace link. `/users` groups the same metrics by user (default
  `7d`) and links each user to their sessions.

## [0.5.7] - 2026-11-23

### Changed

- `gadk-console`: score names added in the console are saved trimmed, so ` quality ` is stored as
  `quality`. Rows saved before keep their names.

### Fixed

- `gadk-console`: adding a trace to a dataset in review mode keeps review mode: the trace page it
  returns to still shows the review bar. The review queue's `prompt` and `range` filters are
  trimmed, like `score` and `version`.

## [0.5.6] - 2026-11-23

### Added

- `gadk-console`: a review queue (BigQuery trace source). `/review?score=<name>` lists the recent
  traces with no console score of that name, newest first (at most 100), optionally only those
  that used a prompt (and version) or carry an app thumbs-down, over `1h` to `7d` (default
  `7d`). "Start reviewing" opens each trace in review mode: a bar with `Skip →` and `Back to
  queue`, the score name pre-filled, and adding a score opens the next trace (`/review/next`)
  until the queue says `Queue empty — all caught up`. A Review tab follows Guards.

## [0.5.5] - 2026-11-23

### Added

- `gadk-console`: Guards pages for the reports `gadk-eval guard --out` stores under `guards/` of
  the `--reports` store. `/guards` shows one card per rollout (prompt, label, baseline and
  rollout version) with its latest verdict, action and percent, its report and applied counts
  and its applied-step timeline (`50% → ramped 75% → aborted`), then a table of the newest 100
  reports; `?prompt=<name>` limits it to one prompt. `/guards/{report}` shows one report's
  checks (values, harm, interval and a status badge), verdict, note and action. A Guards tab
  follows Experiments, and with `--reports` the prompt page links its "guard history". The
  pages are read-only.
- `gadk-eval-monitor`: `Unit::format_value`, `Unit::format_harm` and `GuardReport::action_text`,
  the formatters `GuardReport::summary` uses, for printing guard reports elsewhere.

## [0.5.4] - 2026-11-22

### Added

- `gadk-eval-monitor`: rollout guards. `gadk-eval guard <spec.yaml> [--apply] [--prices <file>]
  [--out <url>] [--max-bytes <n>]` compares the two sides of a prompt rollout (the label's
  version and the rollout version) on production signals in the BigQuery agent-analytics table
  — error rate, feedback scores, eval scorers, cost per call and p95 latency — and decides to
  advance (next `ramp` step, or promote), abort or wait, with one-sided 95% intervals
  (Newcombe for rates, Welch for number scores). It writes nothing without `--apply`; with it,
  it ramps, promotes or aborts with compare-and-set writes. The optional spec key
  `min_step_age` (needs `--out`) holds an `advance` back until the last applied ramp step is
  that old, using the spec's newest stored report that applied a ramp. Exit codes: 0 advance,
  1 abort, 3 wait, 4 no rollout on the label (nothing to guard, nothing stored), 2 error.
  Every query is parameterized and capped by `--max-bytes` (default 1 GiB).
  Library: `GuardSpec` (with `Check`, `FeedbackSource`), `Guard`, `GuardReport` (with
  `CheckResult`, `SideValue`, `Status`, `GuardVerdict`, `Action`, `Unit`), `GuardSource` (with
  `GuardQuery`, `VersionCalls`, `ModelTokens`, `VersionFeedback`) and `BigQueryGuardSource`;
  `cli::Backends` gains `guard_source` (refusing by default); `ReportStore` gains `put_guard`,
  `guard_names` and `find_guard` (reports under `guards/`, ignored by the monitor and
  experiment listings). The example spec is `crates/gadk-eval-monitor/examples/guard.yaml`.
- `gadk-eval-monitor`: `PriceTable`, `ModelPrice` and `TokenUsage`, the price-file parser and
  cost formula of `gadk-console`.
- `gadk-prompts`: `PromptStore::set_rollout_if(name, label, rollout, expected_version,
  expected_rollout)`, a compare-and-set rollout write that fails with `Conflict` when the label
  or its rollout changed; the default body answers `Invalid("rollouts are not supported by this
  store")`. `FileStore` implements it, and `testsuite::run_rollout_cas` is its contract suite.
- `gadk-prompts-firestore`: `FirestoreStore` implements `set_rollout_if` in one transaction.

### Changed

- `gadk-console`: the price-file parser moved to `gadk-eval-monitor`; `gadk_console::ModelPrice`
  is a re-export of `gadk_eval_monitor::ModelPrice` and `gadk_console::PriceTable` wraps
  `gadk_eval_monitor::PriceTable`. The console's API, behaviour and error texts are unchanged.

## [0.5.3] - 2026-11-22

### Added

- `gadk-prompts`: prompt rollouts. A label can serve a second version to a percentage of
  sessions (`Rollout`, `RolloutSnapshot`), each session pinned to one side by a hash of the
  prompt name, label and session id. `PromptStore` gains `load_rollouts`,
  `load_all_with_rollouts` and `set_rollout`, with default bodies (no rollouts; `set_rollout`
  answers `Invalid("rollouts are not supported by this store")`). `FileStore` supports them
  (a `rollouts` key in the prompt file, absent when there are none). `PromptRegistry` loads
  prompts and rollouts together and adds `rollouts()` and `get_for(name, &selector, key)`;
  `PromptInstruction` renders with the session id as the key, records the version it served in
  `PromptUse` and sets `prompt.rollout` on the `render_prompt` span. `testsuite::run_rollouts`
  is the rollout contract suite for other stores.
- `gadk-prompts-firestore`: `FirestoreStore` supports rollouts (a `rollouts` field on the prompt
  document, absent when there are none; no extra reads).
- `gadk-prompts-cli`: `gadk-prompts rollout <name> --label <l> <version> --percent <p>` starts
  or changes a rollout, `--promote` moves the label to the rollout version (compare-and-set on
  the label version it read) and `--abort` removes it. `list` shows a label with a rollout as
  `production=v3(v4@10%)` and `show --label` adds a `rollout: v<n> at <p>%` line.
- `gadk-console`: `/prompts/{name}` shows each label's rollout in a Rollout column and a chip on
  the rollout version, with forms to start a rollout, change its percent, promote and abort
  (`POST /prompts/{name}/labels/{label}/rollout`, `…/rollout/promote`, `…/rollout/delete`).
- `gadk`: the `rollout_e2e` example serves a prompt with a 50% rollout over several sessions
  through the analytics plugin.

### Changed

- `gadk-prompts`, `gadk-prompts-firestore`: `set_label` and `remove_label` also remove the
  label's rollout in the same write (`create_version` keeps rollouts). A writer from gadk 0.5.2
  or older drops a prompt's rollouts when it rewrites that prompt, so upgrade every writer
  before starting rollouts.

## [0.5.2] - 2026-11-22

### Added

- `gadk-eval`: `Variant::with_model` and `Variant::model` give a variant an optional model name
  for the `build` closure; the evaluator does not read it.
- `gadk-eval-monitor`: experiment reports record each variant's model
  (`ExperimentVariant::model`, `ExperimentVariant::with_model`, copied from `Variant::model` by
  `ExperimentReport::new`; written only when set), and `summary()` adds a `model` column when
  any variant has one.
- `gadk-eval-monitor`: `gadk-eval experiment <spec.yaml> [--out <url>]` runs an experiment on
  one Gemini LLM agent (Vertex AI) described by a YAML experiment spec: eval set, project and
  location, runs per case, an inline instruction or a prompt from a `file://` or `firestore://`
  prompt store, the judge, and 2-10 variants with their model and prompt version. It exits 0
  when the experiment ran and 2 on any error. New public API: `ExperimentSpec`,
  `ExperimentAgent`, `AgentInstruction` (module `experiment_spec`) and `Backends::model` (a
  default body that refuses; `CloudBackends` builds Gemini on Vertex AI). `gadk-eval-monitor`
  now depends on `gadk-engine`, `gadk-prompts` and `gadk-prompts-cli`.
- `gadk-console`: the experiment comparison page shows a Model row when any variant records a
  model.

### Fixed

- `gadk-eval`, `gadk-eval-monitor`: `TokenCounts` and `RunMetrics` deserialize with missing
  fields defaulting, and `ExperimentReport` with missing `variants` or `metrics` as empty, so
  stored experiments with absent fields still load.
- `gadk-console`: the monitor-report and experiment caches also evict their oldest entries
  while they hold more than 20,000 runs in all (the newest entry always stays), so a few very
  large reports no longer keep unbounded memory.

## [0.5.1] - 2026-11-21

### Added

- `gadk-eval`: `Evaluator::run_measured` returns a `MeasuredReport`, the `EvalReport` of `run`
  plus each run's `RunMetrics`: its duration in milliseconds and its `TokenCounts` per model
  (from the responses' usage metadata).
- `gadk-eval-monitor`: experiments. `run_experiment` runs one eval set against several variants
  and returns an `ExperimentReport` (`summary`, `variant_stats`, `case_verdicts`, `to_json`,
  `from_json`; `ExperimentVariant`, `VariantStats`, `CaseVerdicts`, `Verdict`), and
  `ReportStore::{put_experiment, experiment_names, find_experiment}` keep experiments under
  `experiments/` in the report store. The `experiment` example compares two prompt versions on
  Gemini end to end.
- `gadk-console`: `/experiments` lists the stored experiments and `/experiments/{report}`
  compares their variants (pass rate and its difference from the baseline, judge score, errors,
  p50/p95 duration, tokens, and cost with `--prices`) and lists the cases where they disagree
  (`?cases=all` for every case); the nav bar gains "Experiments".

## [0.5.0] - 2026-11-21

### Added

- `gadk-agentanalytics`: `EVENT_FEEDBACK` and `BigQueryAgentAnalyticsPlugin::record_score`
  (`Score`, `ScoreValue`, `ScoreTarget`, `ScoreError`) record end-user scores of an invocation
  as `FEEDBACK` rows (`content` `{"name", "value", "data_type", "comment"}`, `attributes.source`
  `app` and `attributes.author`); the event filters apply to them.
- `gadk-console`: `/traces/{id}` lists a trace's scores and adds new ones (`POST
  /traces/{id}/scores`, one parameterized `INSERT`, needs `roles/bigquery.dataEditor`);
  `--author` (`Cli::with_author`) names their author; `/prompts/{name}` adds a Feedback table
  per version. The trace list and trace detail leave `FEEDBACK` rows out. Scores need
  `--traces bigquery://…`.
- `gadk`: the `feedback_e2e` example runs a prompt version, analytics rows and scores end to
  end.
- `gadk-eval`: `EvalSet::to_yaml` and `to_yaml_with_comments` write an eval set as YAML that
  `EvalSet::from_yaml` reads back unchanged, and `append_cases` appends cases to an eval-set
  file's text, keeping the existing text byte for byte.
- `gadk-eval-monitor`: `gadk-eval export` writes runs from the agent-analytics table as eval-set
  cases (by trace, or by window, agent and latest-score filters, with the session's earlier user
  messages as turns): positive runs become `reference` (and `tools`) cases, the others
  `llm_judge` cases. Library: the `export` module (`ExportSource`, `run_to_case`, `export_runs`,
  `cases_text`, `write_set_file`, `ScoreFilter`, `CompareOp`, `RunScore`, `ExportContext`, `ExportOptions`,
  `ExportedCase`, `TraceInvocation`), `Backends::export_source` (default: not supported) and
  `BigQueryTranscriptSource::{with_billing_project, with_max_bytes_billed}`.
- `gadk-console`: `--datasets <dir>` (`Cli::with_datasets`, `ConsoleError::Datasets`) adds an
  "Add to dataset" form to `/traces/{id}` (BigQuery source) that appends the trace's runs as
  cases to `<dir>/<dataset>.yaml`.

## [0.4.11] - 2026-11-20

### Added

- `gadk-agent`: `PromptUse` and `ReadonlyContext::{record_prompt, clear_recorded_prompt,
  recorded_prompt}`, a per-invocation record (by agent name) of the prompt version an agent's
  instruction was rendered from.
- `gadk-prompts`: `PromptInstruction` records the version it renders (with the selector's label,
  `latest`, or none for a pinned version) and clears the record on a fallback render. The model
  request is unchanged.
- `gadk-agentanalytics`: `LLM_REQUEST` and `LLM_RESPONSE` rows carry `attributes.prompt`
  (`{"name", "version", "label"}`) when the agent's instruction came from a recorded prompt
  version.
- `gadk-console`: `--prices <file>` (`Cli::with_prices`, `PriceTable`, `ModelPrice`,
  `ConsoleError::Prices`) prices token counts in USD per 1,000,000 tokens; `/traces/{id}` lists
  each model call's tokens and cost; `/usage` shows calls, tokens and cost by model, agent and
  prompt version plus the 20 traces with the most tokens; `/prompts/{name}` adds production
  metrics per version (calls, mean tokens and cost, p50/p95 latency, and eval pass rate with
  `--reports`). `/usage` and the production metrics need `--traces bigquery://…`; LLM spans from
  the BigQuery source now carry the `gen_ai.*` usage labels.

## [0.4.10] - 2026-11-20

### Added

- `gadk-vertexai`: `VertexAiRagMemoryService` supports incremental adds through
  `gadk_memory::add_events_to_memory` (each batch is one more RAG file named like the session's
  file; a full add replaces them), and `VertexAiRagMemoryConfig::with_timeout` sets a deadline
  for each RAG Engine request.

## [0.4.9] - 2026-11-20

### Added

- `gadk-vertexai`: `memory::VertexAiRagMemoryService` with `memory::VertexAiRagMemoryConfig`,
  a `MemoryService` backed by a Vertex AI RAG Engine corpus: each session is stored as one RAG
  file of its text events (replaced when the session is added again), and search runs RAG
  retrieval filtered to the requesting app and user. The README covers corpus setup, behavior,
  and teardown for Serverless and Spanner modes.

## [0.4.8] - 2026-11-20

### Added

- `gadk-telemetry`: structured stdout log lines carry a `message` summary
  (`<event.name>: <body>`, at most 200 characters) when the record has an event name or a string
  body; the README explains flushing at exit (5 s shutdown wait, `OTEL_BLRP_*` tuning).
- `gadk-console`: `--traces bigquery://<project>.<dataset>.<table>` reads traces from the
  agent-analytics BigQuery table instead of Cloud Trace and Cloud Logging, with a per-query
  byte cap (`--bigquery-max-bytes`, default 1 GiB). New public API: `traces::BigQueryTraceSource`,
  `traces::BigQueryTable`, `Cli`, `TracesFrom`, `parse_cli`, `run_cli`, `bind_with_source`, and
  the `SourceError::BigQuery` variant.
- `gadk-bigquery`: `QueryOptions::query_parameters` / `with_query_parameters` send named query
  parameters.

### Fixed

- `gadk-console`: the trace page carries each log payload once instead of three times (the span
  pane copies the server-rendered entries); the README lists `X-Content-Type-Options: nosniff`
  and `Cache-Control: no-store` with the CSP.
- `gadk-console`: the "trace has more log entries" banner states how many entries are shown
  (it always said 1,000, also when fewer had been read).

## [0.4.7] - 2026-11-20

### Changed

- `gadk-engine`: the function-response ordering errors list ids as `[a, b]` instead of
  `map[a:{} b:{}]`, and read `function response ids` (was `function responses ids`).
- `gadk-session` / `gadk-artifact`: the test-suite failure messages and step labels use Rust method
  and field names.

### Fixed

- `gadk-configurable`: the `adkcli` REST replay test no longer fails when another process takes
  its port first under a parallel test run.

## [0.4.6] - 2026-11-19

### Fixed

- `gadk-agentanalytics`: Application Default Credentials are requested with the `cloud-platform`
  scope alone (for both the Storage Write API and the REST table client), so user credentials from
  `gcloud auth application-default login` work; asking for the narrower BigQuery scopes made
  their refresh fail. The `agentanalytics` example no longer builds its own credentials.
- `gadk-bigquery`: project, dataset, table and job ids are percent-encoded in request URL paths
  (`:` is kept, so domain-scoped projects such as `example.com:my-project` work); list calls stop
  after 100 pages, so a server that keeps sending a `nextPageToken` with empty pages cannot loop
  forever; `BigQueryToolset::new` / `with_client` reject a `compute_project` that is not a valid
  project id and a `max_query_result_rows` of 0 with `ToolError::InvalidArgument`.

## [0.4.5] - 2026-11-19

### Added

- `gadk-bigquery`: a BigQuery toolset for agents (`gadk::bigquery`, feature `bigquery`). Tools
  `list_dataset_ids`, `get_dataset_info`, `list_table_ids`, `get_table_info` and `execute_sql`;
  `execute_sql` is read-only by default (`WriteMode::Blocked`, checked with a dry run), with
  `WriteMode::Protected` (writes only to temporary tables of a BigQuery session tied to the agent
  session) and `WriteMode::Allowed`. Results are capped at `max_query_result_rows` (default 50)
  with a truncation flag; `compute_project`, `location`, `maximum_bytes_billed` and `job_labels`
  are configurable. Includes the `bigquery_agent` example.
- `agentanalytics` example (`gadk`, features `gemini,agentanalytics`): an agent with a function
  tool whose runs are recorded in BigQuery by the Agent Analytics plugin.

## [0.4.4] - 2026-11-19

### Changed

- Runtime messages name config fields by their Rust field names (snake_case) instead of Go's
  PascalCase names, and no longer say `nil`. Only message text changed: error variants, HTTP
  statuses and decisions are the same.
  - `gadk-session`: compaction config errors read `compaction_interval must not be negative`,
    `overlap_size is set to 1 but compaction_interval is 0, …`, `token_threshold …`,
    `event_retention_size …` and `no compaction strategy is enabled, set compaction_interval or
    token_threshold (or leave the compaction config as None to disable compaction)` (were
    `CompactionInterval …`, `… leave the whole config nil …`); the summarizer says
    `LlmSummarizerConfig.model is required` and `prompt_template must contain the placeholder
    …`.
  - `gadk-engine`, `gadk-launcher`: the compaction wrapper is `invalid compaction config: …`
    (was `invalid Compaction: …`); `agent x is not an LlmAgent` (was `LLMAgent`); `… not
    declared in state_schema` (was `StateSchema`); a dynamic child failure without a cause ends
    `<no cause>` (was `<nil cause>`); `content for the first event is missing` and `schema is
    missing` (were `… should not be nil` / `schema is nil`); the webui flag error is `failed to
    parse webui flags: the flag set was not parsed` (was `…: <nil>`).
  - `gadk-server`: the trigger-controller compaction warnings name `compaction_interval`,
    `token_threshold` and `event_retention_size`; a missing token validator is `identity token
    validation failed: no token validator is configured` (was a Go nil-pointer panic text); the
    Agent Engine `Processing event` log line prints `none` for the absent side (was `<nil>`).
  - `gadk-anthropic`: config errors use Rust field paths: `response_mime_type
    "application/json" requires response_schema or response_json_schema`,
    `thinking_config.thinking_budget must be set explicitly …`,
    `tool_config.function_calling_config.allowed_function_names …`, `tools.google_search is not
    supported by Claude`, `http_options.base_url is not supported; set ClientConfig.base_url
    instead`, `top_k must be non-negative`, `seed is not supported`, `custom base_url on
    Backend::Vertex requires explicit ClientConfig.credentials; …`, `unsupported prompt_cache.ttl
    …`, `unsupported effort …` (were `ResponseMIMEType … ResponseSchema or ResponseJsonSchema`,
    `ThinkingConfig.ThinkingBudget …`, `Tools.GoogleSearch …`, `HTTPOptions.BaseURL …
    ClientConfig.BaseURL`, `BackendVertex`, `Credentials or TokenSource`, …).
  - `gadk-openai`: unsupported-field errors name Rust fields (`openai: unsupported generation
    config field: top_k`, `thinking_config.thinking_budget -5`, `negative max_output_tokens`,
    `non-positive http_options.timeout 0s`, `unsupported content part: media_resolution`, …;
    were `TopK`, `ThinkingConfig.ThinkingBudget`, …); `openai: request is missing`, `openai:
    tool 0 is missing` and `openai: function declaration is missing` (were `… is nil` / `nil
    function declaration`).
  - `gadk-a2a`: `either agent_card or agent_card_provider must be set` from both the remote
    agent constructor and card resolution (were `either AgentCard or AgentCardProvider must be
    provided` / `… must be set`).
  - `gadk-agentanalytics`: config errors read `batch_size and queue_max_size must be >= 1`,
    `batch_flush_intv and shutdown_timeout must be > 0`, `max_content_len must be -1 or >= 1`,
    `invalid retry_config: needs max_retries >= 0, … got {max_retries:… initial_delay:…
    max_delay:… multiplier:…}`, `custom_metadata_allowlist cannot be used when
    payload_column_denylist contains "attributes"`, `invalid view_prefix …`, `unsupported
    payload_column_denylist entry …`; the warnings name `gcs_bucket_name`,
    `Config.gcs_path_prefix` and `sync_views`; client construction says
    `ClientOptions.without_authentication is incompatible with …` (was
    `options.WithoutAuthentication`); a resumable upload that was never sent says `choose a
    larger chunk retry deadline` (was `ChunkRetryDeadline`).
  - `gadk-artifact`, `gadk-artifact-gcs`: `missing required fields: app_name, user_id,
    session_id, file_name, part` and `part.inline_data or part.text has to be set` (were
    `AppName, UserID, SessionID, FileName, Part` / `Part.InlineData or Part.Text`).
  - `gadk-auth`: `gcp: retrieve_credential requires a resource` / `… a user_id` and the
    `gcp: retrieve_credential: …` prefix (were `RetrieveCredential … Resource` / `UserID`).
  - `gadk-gemini`: `live module requires api_version to be set. You can set api_version to
    v1beta1 for Backend::VertexAi or v1alpha for Backend::GeminiApi` (was `APIVersion`,
    `BackendVertexAI`, `BackendGeminiAPI`, and the `v1apha` typo).
  - `gadk-agentregistry`: `agentregistry: project_id and location must be set` (was `ProjectID
    and Location`); `gadk-vertexai`: `vertexai: example_store_name must match …` (was
    `ExampleStoreName`).
  - `gadk-agent`: `function call or its arguments are missing` (was `functionCall or its
    arguments cannot be nil`); `gadk-configurable`: tool factories say `args is missing` and a
    workflow tool node `tool is missing` (were `args is nil` / `tool cannot be nil`).
  - Test kits (`gadk-artifact` and `gadk-session` `testsuite`): failure texts say `want
    Ok(…)` / `got Ok` / `returned Ok` instead of Go's `(…, nil)` / `got nil` / `error = nil`.

## [0.4.3] - 2026-11-19

### Changed

- Runtime messages no longer name Go packages, receivers, methods or types; they use plain
  context or Rust names instead. Only message text changed: error variants, HTTP statuses and
  decisions are the same.
  - `gadk-server`: Agent Engine handlers say `failed to create session: …`, `failed to get
    session: …`, `failed to list sessions: …`, `failed to delete session: …`, `failed to run
    agent: …`, `failed to ensure backend session: …`, `failed to emit JSON chunk: …` and
    `failed to emit JSON error chunk: …` (were `c.sessionservice.Create() failed`, `s.run()
    failed`, `helper.EmitJSON() failed`, …); the controller logs `failed to handle query: …`
    (was `handleQuery failed`) and `failed to set write deadline: …`; a duplicate method is
    `failed to create the agent engine API controller (for …): …`; the dev-feature 501 bodies
    say `… is not implemented in the gadk server` instead of ADK Go, and the eval one points to
    the `gadk-eval` crate and CLI and the `gadk-console` Evals pages (was adk-python); a live upgrade failure is `websocket: the connection cannot be
    upgraded` (was `… does not implement http.Hijacker`); live runs log `live run failed`;
    `authn: google_oidc requires …` (was `NewGoogleOIDC`).
  - `gadk-vertexai`: Memory Bank errors read `generate memories failed`, `waiting for the
    generate-memories operation failed`, `adding the whole session to memory failed`, `adding
    new session events to memory failed`, `retrieve memories failed`, `reading state key <key>
    failed` and `failed to create the Memory Bank client` (were `v.client.GenerateMemories
    failed`, `op.Wait for GenerateMemories (whole session) failed`, …). The client-construction
    error is now one wrapper, `failed to create the Memory Bank client: …`, instead of the two
    nested `newVertexAIClient failed: aiplatform.NewMemoryBankClient failed: …`; the wait
    wrapper no longer says `(whole session)` on the newer-events path.
  - `gadk-platform` and `gadk-cli`: bad int and bool flag values read `parsing "x" as an
    integer: invalid syntax` / `parsing "x" as a boolean: …` (were `strconv.ParseInt: parsing
    "x": …`); safe-subpath says `failed to compute relative path` (was `filepath.Rel failed`);
    an invalid IPv6 host is `invalid host: unable to parse IP "…"`; the deploy `--temp_dir`
    help says `the system temp directory` (was `os.TempDir()`); duration errors (CLI
    `--mem_ttl`, launcher duration flags, Agent Engine duration fields) drop Go's `time: `
    prefix (`invalid duration "x"`, `unknown unit "d" in duration "1d"`).
  - `gadk-auth`: `gcp: new_provider requires a scheme name` and `gcp: new_provider: …` (were
    `gcp: NewProvider …`).
  - `gadk-a2a`: `the runner config has no agent` (was `runner.Config.Agent is not provided`);
    the auth-with-custom-client-provider error names the Rust API (`A2AConfig::auth`,
    `client_provider`, `ClientContext::Invocation` / `Detached`, `credential_scope`).
  - `gadk-engine`: `workflow: run_node called outside a dynamic node`, `finish task tool: "x"
    is not an LLM agent`, `sub-agent x live run failed` and the task-mode validation hint
    `via run_node` (were `RunNode`, `NewFinishTaskTool`, `RunLive`).
  - `gadk-model`: an over-long SSE line is `SSE line too long` (was `bufio.Scanner: token too
    long`).
  - `gadk-session`: an out-of-range timestamp is `timestamp year outside of range [0,9999]`
    (was `Time.MarshalJSON: …`).
  - `gadk-telemetry`: GCP detector integer errors read `parsing "x" as an integer: …` (was
    `strconv.Atoi: …`).
  - `gadk-launcher`: `failed to create the agent engine handler: …` (was
    `agentengine.NewHandler failed`).
  - `gadk-agentanalytics`: `agentanalytics: a write client is required when the plugin is
    enabled` and `no write client` (were `writeClient must not be nil` / `writeClient is
    nil`); `send called after the request stream was closed` (was `SendMsg called after
    CloseSend`).
  - The `agentengine` example logs `failed to set session state`, `no memory service is
    configured` and `failed to add session to memory`.
  - Internal crates (`publish = false`): `gadk-goyaml` type errors name Rust targets (`into
    i64`, `into String`, `into Vec<u8>`, the serde struct name, `into a sequence`, `into a
    mapping`; were `int64`, `string`, `[]uint8`, `[]interface {}`, `map[string]interface {}`)
    and `invalid map key` shows the key as `["a", "b"]` / `{"k": null}`; YAML parse and emit
    output is unchanged. `gadk-configurable` callback type errors say `BeforeAgentCallback` /
    `AfterAgentCallback` (`GO_TYPE_NAME` → `TYPE_NAME`, `Callback::go_type_name` →
    `type_name`), duplicate registrations name `register_tool_factory` /
    `register_toolset_factory` / `register_callback`, and config structs' serde names are their
    Rust paths (`gadk_configurable::config::AgentRefConfig`), so YAML errors no longer print
    `configurable.agentRefConfig`.

## [0.4.2] - 2026-11-19

### Added

- `gadk-platform`: `json_kind`, `json_kind_article`, `json_text_kind_article` and
  `json_expected_found`, the shared wording for JSON type-mismatch errors.

### Changed

- JSON decode and type errors are worded for Rust instead of copying Go's `encoding/json` texts
  (`json: cannot unmarshal … into Go value of type map[string]interface {}`). They name the
  expected JSON shape and what was found, e.g. `expected a JSON object, found an array`:
  - `gadk-server`: Agent Engine request errors name the JSON path (``invalid
    `Query.class_method`: expected a string, found a number``; `invalid Query: expected a JSON
    object, found an array`; ``number 1.5 is not an integer (expected i32)``; ``number 256 is
    out of range for u8``; ``number 1e400 is out of range for f64``; `invalid base64 data at
    byte 4`), including inside `videoMetadata` and `audioTranscription`; the
    `json.Unmarshal() failed` wrappers read `failed to decode request: …`, the stream_query one
    `could not decode the request as StreamQueryRequest (…) or StreamQueryTextRequest (…)`, and
    the streaming_agent_run_with_events ones `failed to decode
    StreamingAgentRunWithEventsRequest: …` and `invalid streaming_agent_run_with_events request:
    failed to decode input.request_json: …`; a body read failure is `failed to read request
    body: …` (was `io.ReadAll with LimitReader failed`); an encode failure is `failed to encode
    JSON: …` (was `json.NewEncoder failed`), also the `Display` of `agentengine::Error::Encode`;
    the REST runtime says `failed to decode request: unknown field "x"`; NaN/Inf encode errors
    read `cannot encode NaN as JSON`; the Eventarc trigger says `event data is not valid JSON`.
  - `gadk-engine`: tool, transfer, `set_model_response`, finish-task, single-turn, agent-tool and
    parallel-worker argument errors (`unexpected args type: expected a JSON object, found a
    string`); schema type mismatches show the value as JSON; `failed to parse output JSON:
    expected a JSON object, found an array`; `empty agent_name: {…}` shows the args as JSON.
  - `gadk-openai`: function call args and JSON schemas (`expected a JSON object, found an
    array`); a non-object `error` in an API error body (``invalid API error response: `error`
    must be a JSON object, found a string``); a non-text system instruction part is `non-text
    system instruction part` (the `*genai.Part` suffix is dropped); `gadk-openai` and
    `gadk-anthropic`: a non-JSON response is `unexpected response content-type '<ct>': expected
    'application/json'`.
  - `gadk-a2a` (non-object metadata), `gadk-mcp` (non-object input schema; schema types shown as
    JSON), `gadk-agent` (`originalFunctionCall`), `gadk-tools` (`load_artifacts`, `load_memory`: `invalid query: expected a string, found …`),
    `gadk-telemetry` (GKE `machineType`), `gadk-agentanalytics` (`expirationMs`; `max retries
    exceeded`), `gadk-configurable` (MCP toolset `args` / `tool_filter` elements; values with no
    JSON form).
  - `gadk-session`: `invalid number 1e999: out of range for f64` in requested auth configs;
    toolauth model errors name Rust types (`cannot use a JSON string as i64`, `Vec<String>`,
    `HttpAuth`) and say `expected a JSON object, found …`.
  - `gadk-vertexai`: `expected an RFC 3339 timestamp, found a number (1)` for a memory state
    value; `operation finished without a response` for a done operation with no result.
- Examples and docs use `gemini-3.8-flash` (`gemini-2.5-flash` is being deprecated); the
  `gadk-gemini` README also names `gemini-4-hydrogen`. Vertex AI setups in the examples, READMEs
  and the `gadk-eval` live test use location `us` (the US multi-region), since newer Gemini models
  are served from `us` and `global`, not single regions such as `us-central1`; the
  `agentengine` and `vertexai_session` examples give the model location `us` apart from the
  Agent Engine's region. Live and native-audio models are unchanged.
- `gadk-eval-monitor`: `DEFAULT_JUDGE_LOCATION` (used when a monitor spec's `judge` sets no
  `location`) is now `us` instead of `us-central1`, so current Gemini judge models are found.

## [0.4.1] - 2026-11-19

### Added

- `gadk-cloudtrace`: `Debug` for `CloudTraceClient` (project and endpoint) and `Adc` (whether the
  credentials are built); `gadk-eval-monitor`: `Debug` for `CloudTraceTranscriptSource` (project).
  None prints credentials or tokens.

### Changed

- `gadk-launcher`: duration flag help states the accepted syntax (`'10s'`, `'2m'`, `'1h30m'`;
  units `ns`, `us`, `ms`, `s`, `m`, `h`), and `-otel_to_cloud` help points at
  `gadk_telemetry::with_otel_to_cloud` in `Config::telemetry_options` and the `gadk-telemetry`
  README.
- Error messages name Rust items: a missing model says `ensure LlmAgentConfig::model is set`,
  `run_llm_agent_as_node` errors carry that prefix, and the agent engine stream methods report
  `streaming JSONL failed: <err>`; the telemetry missing-project error says to set
  `with_gcp_quota_project` / `with_gcp_resource_project` or `GOOGLE_CLOUD_PROJECT`; the launcher's
  kept-subscriber log names `Config::telemetry_options`.
- Docs: `gadk-eval-monitor`'s Application Default Credentials `# Errors` sections say some
  credential failures only show on the first request; `Filter::LabelExact` notes the label key
  is sent verbatim (only the value is quoted); the `gadk-telemetry` README documents credentials,
  the quota and resource projects and the needed roles.

### Fixed

- `gadk` examples use `gemini-2.5-flash` (`gemini-flash-latest` returns 404 on Vertex AI).

## [0.4.0] - 2026-11-18

### Added

- `gadk-console`: Evals pages. `--reports <url>` (`file://<dir>`, a directory or
  `gs://<bucket>[/<prefix>]`) points the console at a `gadk-eval-monitor` report store; `/evals`
  shows a card per monitor with its latest pass rate and a pass-rate trend, then the newest 100
  reports (`?spec=<name>` for one monitor), and `/evals/{report}` shows each run's scorer verdicts,
  judge rationales and transcript, linking to the run's trace. Read-only.
- `gadk-eval-monitor`: `ReportStore::names` (the newest report names without reading them),
  `ReportStore::is_report_name` and `ReportStore::find` (`Ok(None)` for a missing report).
- New crate `gadk-cloudtrace`: a Cloud Trace v1 read client. `CloudTraceClient::list` (a time
  window, `ROOTSPAN` or `COMPLETE` view, `root:` / `span:` / exact-label filters, newest-first
  order, page size and token) and `get` return traces with 16-hex span ids; `TraceError` tells
  HTTP errors (with the `google.rpc.ErrorInfo` reason), not-found, transport, decode and
  credential failures apart; `Adc::lazy()` and `Adc::resolve()` supply Application Default
  Credentials.
- `gadk-eval-monitor`: the Cloud Trace transcript source. A monitor spec's
  `source: { cloud_trace: { project: <p> } }` (`SourceSpec::CloudTrace`) grades runs rebuilt from
  the agent's spans (`CloudTraceTranscriptSource`, `source::trace_mapping::build_runs`); the agent
  must run with `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=SPAN_ONLY` or
  `SPAN_AND_EVENT`. `SourceSpec::cloud_trace(project)` builds the source in code.
- Documentation: every crate has a README (its crates.io page), every public item has rustdoc,
  and the workspace now warns on `missing_docs` (an error under the clippy gate). The `gadk`
  crate's crates.io page is now `crates/gadk/README.md`.

### Changed

- `gadk-console`: `ConsoleConfig::reports` is a new field; code that builds `ConsoleConfig` with a
  struct literal must set it.
- `gadk-console`: Cloud Trace list and get calls go through `gadk-cloudtrace`. The URLs sent,
  the results, the errors and the public API are unchanged.

## [0.3.0] - 2026-11-18

### Added

- `gadk-eval`: `score_transcript` grades a `RunTranscript` with a list of `ScorerSpec`s exactly
  as `Evaluator` does, and `ScorerSpec::from_value` parses one scorer in the eval-set syntax
  outside an eval set (no turn bound; `llm_judge` needs its own `rubric`). Eval-set parsing is
  unchanged.
- New crate `gadk-eval-monitor`: production eval monitors. A YAML monitor spec selects recent
  runs from the BigQuery agent-analytics table (`BigQueryTranscriptSource`, or any
  `TranscriptSource`), `Monitor` grades them with gadk-eval scorers (an `llm_judge` judge is
  Gemini on Vertex AI), and `MonitorReport`s are kept in a directory or `gs://` bucket
  (`ReportStore`). The `gadk-eval` binary (`cargo install gadk-eval-monitor`) runs a monitor
  (`gadk-eval monitor`, exit 1 below `min_pass_rate`) and reads stored reports
  (`gadk-eval report`).

## [0.2.2] - 2026-11-17

### Added

- `PromptStore::create_version_reporting`: like `create_version`, and also reports whether a
  version was written. It has a default body, so existing implementations keep compiling;
  `FileStore` and `FirestoreStore` implement it natively.

### Changed

- `gadk-prompts push` no longer reads the whole store to tell whether a version was created.
- `FirestoreStore::load_all` keeps the version documents it has read and fetches only new ones
  by name, instead of querying every version of every prompt on each call. An unchanged store
  now costs one read per prompt per poll.
- `gadk-launcher`'s embedded web UI module describes the bundle as a prebuilt google/adk-web
  build (see `NOTICE`).

## [0.2.1] - 2026-11-17

The first version published to crates.io. No code changes.

### Changed

- Every published crate has a crates.io description and keywords; the README and the
  `gadk-cli`, `gadk-console` and `gadk-prompts-cli` READMEs install from crates.io.
  `gadk-goyaml` and `gadk-configurable` stay unpublished.
- Documentation and code comments describe gadk in its own terms instead of as a port of ADK-Go
  (compatibility notes kept where ADK interoperability is a feature). No code changes; the new
  `scripts/check-go-refs.py` check runs in CI.
- Every published crate ships `LICENSE` and `NOTICE`. `NOTICE` describes gadk as an Agent
  Development Kit for Rust and now also credits google-api-go-client (BSD-3-Clause), from which
  `gadk-server`'s JWKS handling is derived; `gadk-server` ships that license as
  `LICENSE-google-api-go-client`. `gadk-server` and `gadk-agentanalytics` (which vendors the
  BSD-3-Clause protobuf well-known types) declare `Apache-2.0 AND BSD-3-Clause`.

## [0.2.0] - 2026-11-16

Observability and evaluation: Cloud Logging export, a local web console, and an offline
evaluator. Not published to crates.io.

### Added

- `gadk-telemetry` exports log records to Cloud Logging with `with_otel_to_cloud(true)`, each
  entry correlated with its Cloud Trace span (`trace`, `spanId`, `traceSampled`). New options
  `with_cloud_log_name` (default `gadk`) and `with_cloud_logging_stdout()` /
  `GADK_TELEMETRY_LOGS_STDOUT` (structured JSON on stdout instead of the API). Entries over
  256,000 bytes are shortened and marked `gadk.truncated`.
- `gadk-console`, a local web console (`gadk-console --project <p> [--store <url>] [--port <n>]
  [--log-id <id>]`, on 127.0.0.1:8765 by default). It lists Cloud Trace traces (filter by time
  range, root span name, agent and session), shows each trace as a span waterfall with its
  Cloud Logging entries attached by span id, links `render_prompt` spans to their prompt
  version, and browses a `gadk-prompts` store (file or Firestore): versions, diffs, and setting
  or removing labels. Loopback only, with Host, Origin, CSRF and CSP checks; it needs
  `roles/cloudtrace.user` and `roles/logging.viewer`. See
  [its README](crates/gadk-console/README.md).
- `gadk-prompts-cli` exports `open_store`, which opens a store from a `file://` or
  `firestore://` URL as `--store` does.
- `gadk-eval` (façade feature `eval`), offline agent evaluation. An eval set (YAML) holds
  multi-turn cases with `contains`, `not_contains`, `regex`, `equals`, `tools` (trajectory),
  `reference` and `llm_judge` scorers; `Evaluator::run` runs it against an agent built once per
  `Variant` (for example one per prompt `Selector`) with bounded concurrency, repeats and a
  timeout per run and per judge call, and returns an `EvalReport` with a text summary, JSON
  output and `all_passed()` (false on any failure or error, or with no scores). Run, build and
  judge errors are reported apart from failures. See
  [its README](crates/gadk-eval/README.md).

### Changed

- `with_otel_to_cloud(true)` now also exports log records (to Cloud Logging); before, only spans
  and metrics were exported. To opt out, supply a logger provider with `with_logger_provider`;
  note that a supplied logger provider also turns off the OTLP log exporter
  (`OTEL_EXPORTER_OTLP_*ENDPOINT`), as it always has. Log export needs the Cloud Logging API
  enabled and `logging.logEntries.create` (for example `roles/logging.logWriter`) on the
  identity; a failed export is reported once as a `tracing` warning (target
  `gadk_telemetry::cloud_logging`) until a later export succeeds.

## [0.1.0] - 2026-11-15

The first version: a Rust port of ADK-Go (main `0990f9e`, 2026-11-13) aimed at behaviour, wire
and output parity with ADK-Go, plus a prompt registry. Not published to crates.io. Where gadk
deliberately differs from ADK-Go, the source is marked `// Divergence (ledger …)`.

### Added

- **Foundation:**
  - `gadk-genai`: Gemini-compatible content and config types, mirroring
    google.golang.org/genai v1.77.0.
  - `gadk-platform`: time, UUID and task seams, Go formatting helpers and `safe_subpath`.
  - `gadk-model`: the `Llm` trait, the model registry, the HTTP seam and a shared REST
    transport.
  - `gadk-gemini`: the Gemini API and Vertex AI.
  - `gadk-session`: sessions, events (including requested auth configs) and the in-memory
    session service.
  - `gadk-httprr`: HTTP record/replay.
  - The `gadk` façade with its `prelude`.
- **Engine:**
  - `gadk-agent`: the agent API, covering contexts, callbacks (including the agent error
    callback), tools and plugins.
  - `gadk-engine`: the LLM agent and flow; sequential, parallel and loop agents; graph
    workflows; and the runner. `AgentTool` sub-runs inherit the parent runner's plugins.
  - Live (bidirectional streaming) sessions over WebSocket, with proxy support.
  - Context compaction.
  - `gadk-artifact` (with `artifact://` references) and `gadk-memory` (with incremental
    memory).
- **Tools:**
  - `gadk-tools`: built-in tools that need no authentication (Gemini tools, artifacts, memory,
    examples with pluggable example providers, tool search, skills) and the built-in plugins.
  - `gadk-auth`: credentials, the credential store and a refresh-and-retry transport.
  - `gadk-mcp`: MCP toolsets, with tool name prefixes and gadk-to-MCP tool conversion.
- **Models:**
  - `gadk-anthropic`: Claude on the Anthropic API, on Vertex AI and through Apigee.
  - `gadk-openai`: the Responses and Chat Completions APIs.
- **Persistence:**
  - `gadk-session-database`: sqlite and PostgreSQL sessions.
  - `gadk-artifact-gcs`: GCS artifacts.
  - `gadk-vertexai`: Vertex AI Agent Engine sessions and memory, and a Vertex AI Example Store
    example provider.
- **Servers:**
  - `gadk-server`: the ADK REST API, Pub/Sub and Eventarc triggers, inbound authn/authz, and
    the Agent Engine server. It is wire-compatible with an ADK-Go server.
  - `gadk-a2a`: the Agent2Agent v2 server and remote agent.
  - `gadk-agentregistry`: an Agent Registry client.
- **Launcher and CLIs:**
  - `gadk-launcher`: console and web launchers with ADK-Go's command lines, the ADK web UI,
    triggers and the Agent Engine launcher.
  - `gadk-cli`: the `gadk deploy cloudrun | agentengine` deploy CLI, with Agent Engine
    deployment environment variables (`--env`, `--default_env`).
  - `gadk-goyaml`: a byte-identical port of `gopkg.in/yaml.v3`.
  - `gadk-configurable`: YAML agent configs, conformance record/replay and the `adkcli`
    binary.
- **Observability:**
  - `gadk-telemetry`: OpenTelemetry tracer, logger and meter providers, with OTLP/HTTP and
    Google Cloud export.
  - `gadk-agentanalytics`: the BigQuery Agent Analytics plugin. It covers config and schema,
    table creation and upgrade, views, the Storage Write client, the batch processor, the GCS
    offloader, the plugin and its events, and the trace manager.
- **Prompt registry:**
  - `gadk-prompts`: versioned, labelled prompts; `FileStore`; `PromptRegistry` with polling
    refresh, `InstructionProvider`s rendered with session-state templating, a `render_prompt`
    span and refresh metrics.
  - `gadk-prompts-firestore`: a Firestore REST store.
  - `gadk-prompts-cli`: the `gadk-prompts` CLI (push, promote, unlabel, list, show, diff).
  - `gadk_engine::llm::inject_session_state`: session-state templating for instruction
    providers.
  - Façade features `prompts` and `prompts-firestore` (not in `default`).
- **Context support** in `gadk-agent`, standing in for Go's goroutines and contexts:
  - `fiber`, for execution identity.
  - Cancel causes: `CancelCause`, `InvocationContext::{cancel_with_cause, cause}` and
    `CancelGuard::release`.
  - `Context::context_path`.
  - The per-invocation teardown registry, `Teardowns`.
- **Tooling:** `scripts/check-workspace-deps.py` enforces the crate dependency rules.

### Behaviour notes

- Dropping a runner stream early follows Go's unwinding instead of aborting. Work the run had
  already started is cancelled plainly and finishes before the after-run callbacks. That work
  includes tool calls, ParallelAgent branches and workflow node tasks. A tool that ignores
  cancellation therefore delays after-run until it returns, as Go's `RunTasks` waits for it.
  See `Runner::run`.
- `BeforeToolCallback` returns the (possibly edited) tool arguments with its result, mirroring
  `BeforeModelCallback`.
- `gadk_server::rest::DebugSpan::attributes` keeps JSON types.
- Accepted differences from ADK-Go are marked in the source with `// Divergence (ledger …)`,
  for example in error texts that come from Rust crates and in limits Rust cannot reach.

### Not included

- ADK-Go's `exp/` packages, the deprecated A2A v1 packages and symbols ADK-Go marks deprecated.
- ADK-Go's BigQuery toolset, Agent Engine client and Vertex AI RAG memory service.

### Known issues

- `deny.toml` ignores RUSTSEC-2026-0459 (`libsqlite3-sys`, through `sqlx-sqlite`) until sqlx
  moves to a fixed version.
- Some `gadk-goyaml` type-name error texts differ from yaml.v3.
- The live GCS artifact test has not been run against a real bucket.

[Unreleased]: https://github.com/sirhco/gadk-rust/compare/v0.6.2...HEAD
[0.6.2]: https://github.com/sirhco/gadk-rust/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/sirhco/gadk-rust/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/sirhco/gadk-rust/compare/v0.5.61...v0.6.0
[0.5.61]: https://github.com/sirhco/gadk-rust/compare/v0.5.60...v0.5.61
[0.5.60]: https://github.com/sirhco/gadk-rust/compare/v0.5.59...v0.5.60
[0.5.59]: https://github.com/sirhco/gadk-rust/compare/v0.5.58...v0.5.59
[0.5.58]: https://github.com/sirhco/gadk-rust/compare/v0.5.57...v0.5.58
[0.5.57]: https://github.com/sirhco/gadk-rust/compare/v0.5.56...v0.5.57
[0.5.56]: https://github.com/sirhco/gadk-rust/compare/v0.5.55...v0.5.56
[0.5.55]: https://github.com/sirhco/gadk-rust/compare/v0.5.54...v0.5.55
[0.5.54]: https://github.com/sirhco/gadk-rust/compare/v0.5.53...v0.5.54
[0.5.53]: https://github.com/sirhco/gadk-rust/compare/v0.5.52...v0.5.53
[0.5.52]: https://github.com/sirhco/gadk-rust/compare/v0.5.51...v0.5.52
[0.5.51]: https://github.com/sirhco/gadk-rust/compare/v0.5.50...v0.5.51
[0.5.50]: https://github.com/sirhco/gadk-rust/compare/v0.5.49...v0.5.50
[0.5.49]: https://github.com/sirhco/gadk-rust/compare/v0.5.48...v0.5.49
[0.5.48]: https://github.com/sirhco/gadk-rust/compare/v0.5.47...v0.5.48
[0.5.47]: https://github.com/sirhco/gadk-rust/compare/v0.5.46...v0.5.47
[0.5.46]: https://github.com/sirhco/gadk-rust/compare/v0.5.45...v0.5.46
[0.5.45]: https://github.com/sirhco/gadk-rust/compare/v0.5.44...v0.5.45
[0.5.44]: https://github.com/sirhco/gadk-rust/compare/v0.5.43...v0.5.44
[0.5.43]: https://github.com/sirhco/gadk-rust/compare/v0.5.42...v0.5.43
[0.5.42]: https://github.com/sirhco/gadk-rust/compare/v0.5.41...v0.5.42
[0.5.41]: https://github.com/sirhco/gadk-rust/compare/v0.5.40...v0.5.41
[0.5.40]: https://github.com/sirhco/gadk-rust/compare/v0.5.39...v0.5.40
[0.5.39]: https://github.com/sirhco/gadk-rust/compare/v0.5.38...v0.5.39
[0.5.38]: https://github.com/sirhco/gadk-rust/compare/v0.5.37...v0.5.38
[0.5.37]: https://github.com/sirhco/gadk-rust/compare/v0.5.36...v0.5.37
[0.5.36]: https://github.com/sirhco/gadk-rust/compare/v0.5.35...v0.5.36
[0.5.35]: https://github.com/sirhco/gadk-rust/compare/v0.5.34...v0.5.35
[0.5.34]: https://github.com/sirhco/gadk-rust/compare/v0.5.33...v0.5.34
[0.5.33]: https://github.com/sirhco/gadk-rust/compare/v0.5.32...v0.5.33
[0.5.32]: https://github.com/sirhco/gadk-rust/compare/v0.5.31...v0.5.32
[0.5.31]: https://github.com/sirhco/gadk-rust/compare/v0.5.30...v0.5.31
[0.5.30]: https://github.com/sirhco/gadk-rust/compare/v0.5.29...v0.5.30
[0.5.29]: https://github.com/sirhco/gadk-rust/compare/v0.5.28...v0.5.29
[0.5.28]: https://github.com/sirhco/gadk-rust/compare/v0.5.27...v0.5.28
[0.5.27]: https://github.com/sirhco/gadk-rust/compare/v0.5.26...v0.5.27
[0.5.26]: https://github.com/sirhco/gadk-rust/compare/v0.5.25...v0.5.26
[0.5.25]: https://github.com/sirhco/gadk-rust/compare/v0.5.24...v0.5.25
[0.5.24]: https://github.com/sirhco/gadk-rust/compare/v0.5.23...v0.5.24
[0.5.23]: https://github.com/sirhco/gadk-rust/compare/v0.5.22...v0.5.23
[0.5.22]: https://github.com/sirhco/gadk-rust/compare/v0.5.21...v0.5.22
[0.5.21]: https://github.com/sirhco/gadk-rust/compare/v0.5.20...v0.5.21
[0.5.20]: https://github.com/sirhco/gadk-rust/compare/v0.5.19...v0.5.20
[0.5.19]: https://github.com/sirhco/gadk-rust/compare/v0.5.18...v0.5.19
[0.5.18]: https://github.com/sirhco/gadk-rust/compare/v0.5.17...v0.5.18
[0.5.17]: https://github.com/sirhco/gadk-rust/compare/v0.5.16...v0.5.17
[0.5.16]: https://github.com/sirhco/gadk-rust/compare/v0.5.15...v0.5.16
[0.5.15]: https://github.com/sirhco/gadk-rust/compare/v0.5.14...v0.5.15
[0.5.14]: https://github.com/sirhco/gadk-rust/compare/v0.5.13...v0.5.14
[0.5.13]: https://github.com/sirhco/gadk-rust/compare/v0.5.12...v0.5.13
[0.5.12]: https://github.com/sirhco/gadk-rust/compare/v0.5.11...v0.5.12
[0.5.11]: https://github.com/sirhco/gadk-rust/compare/v0.5.10...v0.5.11
[0.5.10]: https://github.com/sirhco/gadk-rust/compare/v0.5.9...v0.5.10
[0.5.9]: https://github.com/sirhco/gadk-rust/compare/v0.5.8...v0.5.9
[0.5.8]: https://github.com/sirhco/gadk-rust/compare/v0.5.7...v0.5.8
[0.5.7]: https://github.com/sirhco/gadk-rust/compare/v0.5.6...v0.5.7
[0.5.6]: https://github.com/sirhco/gadk-rust/compare/v0.5.5...v0.5.6
[0.5.5]: https://github.com/sirhco/gadk-rust/compare/v0.5.4...v0.5.5
[0.5.4]: https://github.com/sirhco/gadk-rust/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/sirhco/gadk-rust/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/sirhco/gadk-rust/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/sirhco/gadk-rust/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/sirhco/gadk-rust/compare/v0.4.11...v0.5.0
[0.4.11]: https://github.com/sirhco/gadk-rust/compare/v0.4.10...v0.4.11
[0.4.10]: https://github.com/sirhco/gadk-rust/compare/v0.4.9...v0.4.10
[0.4.9]: https://github.com/sirhco/gadk-rust/compare/v0.4.8...v0.4.9
[0.4.8]: https://github.com/sirhco/gadk-rust/compare/v0.4.7...v0.4.8
[0.4.7]: https://github.com/sirhco/gadk-rust/compare/v0.4.6...v0.4.7
[0.4.6]: https://github.com/sirhco/gadk-rust/compare/v0.4.5...v0.4.6
[0.4.5]: https://github.com/sirhco/gadk-rust/compare/v0.4.4...v0.4.5
[0.4.4]: https://github.com/sirhco/gadk-rust/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/sirhco/gadk-rust/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/sirhco/gadk-rust/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/sirhco/gadk-rust/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/sirhco/gadk-rust/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/sirhco/gadk-rust/compare/v0.2.2...v0.3.0
[0.2.2]: https://github.com/sirhco/gadk-rust/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/sirhco/gadk-rust/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/sirhco/gadk-rust/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/sirhco/gadk-rust/releases/tag/v0.1.0
