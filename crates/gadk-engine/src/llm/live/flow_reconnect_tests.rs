// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Behaviour tests of the live flow's reconnect policy and GoAway handling, run on the scripted
//! live model in paused time.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::StreamExt;
use gadk_agent::{
    AgentError, Context, EventStream, LiveReconnect, LiveRequest, LiveRunConfig, LiveSession, Tool,
    ToolError,
};
use gadk_genai::Content;
use gadk_model::{Llm, LlmResponse, ModelError};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing_subscriber::layer::SubscriberExt;

use crate::llm::flow::{Flow, RequestProcessor};
use crate::llm::live::flow::run_live;
use crate::llm::live::reconnect::is_live_reconnect_exhausted;
use crate::llm::live::test_server::{
    live_config_processor, live_ctx_with, live_flow, reconnect_config, test_live_reconnect_policy,
};
use crate::testutil::live::{
    ScriptStep, ScriptedDial, ScriptedLiveLlm, go_away, model_turn, resumption_handle,
    setup_complete, tool_call,
};
use crate::tool::{FunctionTool, FunctionToolConfig};

const MODEL: &str = "test-live-model";

/// What a drained event stream held.
#[derive(Debug, Default)]
struct Collected {
    /// How many events it yielded.
    events: usize,
    /// The text of every content part, in order.
    texts: Vec<String>,
    /// The error that ended it, if any.
    err: Option<AgentError>,
}

/// Drains `stream` on its own task. Pushes are rendezvous, so draining must start before the
/// flow is expected to make progress.
fn collect(stream: EventStream) -> JoinHandle<Collected> {
    collect_counting(stream).0
}

/// [`collect`], plus a live count of the events drained so far. Pushes are rendezvous, so an
/// event counted here has already been handled by the flow's consume loop.
fn collect_counting(mut stream: EventStream) -> (JoinHandle<Collected>, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let task = tokio::spawn(async move {
        let mut got = Collected::default();
        while let Some(item) = stream.next().await {
            match item {
                Ok(ev) => {
                    got.events += 1;
                    counter.fetch_add(1, Ordering::SeqCst);
                    for part in ev.response.content.iter().flat_map(|c| &c.parts) {
                        if !part.text.is_empty() {
                            got.texts.push(part.text.clone());
                        }
                    }
                }
                Err(e) => got.err = Some(e),
            }
        }
        got
    });
    (task, seen)
}

/// Waits until `cond` holds, polling every 10 ms for up to 60 s of (paused) time. Never wait for
/// flow progress with `tokio::time::timeout` in paused time: the clock jumps to the timeout as
/// soon as every task is parked.
async fn wait_for(what: &str, cond: impl Fn() -> bool) {
    for _ in 0..6000 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting until {what}");
}

/// A dial that connects, sends setupComplete and then fails with a resumable error.
fn dies_at_once() -> ScriptedDial {
    ScriptedDial::Connect(vec![
        ScriptStep::respond(setup_complete()),
        ScriptStep::FailResumable,
    ])
}

/// A dial that connects, sends setupComplete and then stays up.
fn stays_up() -> ScriptedDial {
    ScriptedDial::Connect(vec![ScriptStep::respond(setup_complete())])
}

/// R2: without a policy on the run config the flow reconnects with the default backoff
/// (250 ms, jitter ±20 %).
#[tokio::test(start_paused = true)]
async fn no_policy_reconnects_with_the_default_backoff() {
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![dies_at_once(), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(LiveRunConfig::default());
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("the redial", || llm.connects() == 2).await;
    let times = llm.connect_times();
    let gap = times[1] - times[0];
    assert!(
        gap >= Duration::from_millis(200) && gap <= Duration::from_millis(300),
        "redialled after {gap:?}"
    );
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R2: the policy on the run config is the one the flow uses.
#[tokio::test(start_paused = true)]
async fn the_run_config_policy_sets_the_backoff() {
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![dies_at_once(), stays_up()]);
    let policy = test_live_reconnect_policy(5, 20)
        .with_initial_backoff(Duration::from_secs(1))
        .with_max_backoff(Duration::from_secs(2));
    let (ctx, _cancel) = live_ctx_with(reconnect_config(policy));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("the redial", || llm.connects() == 2).await;
    let times = llm.connect_times();
    assert_eq!(times[1] - times[0], Duration::from_secs(1));
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R3: an invalid policy makes `run_live` fail before any stream exists or any dial.
#[tokio::test]
async fn an_invalid_policy_is_rejected_before_any_dial() {
    let cases = [
        ("jitter above 1", LiveReconnect::default().with_jitter(1.5)),
        ("NaN jitter", LiveReconnect::default().with_jitter(f64::NAN)),
        (
            "initial above max",
            LiveReconnect::default()
                .with_initial_backoff(Duration::from_secs(3))
                .with_max_backoff(Duration::from_secs(1)),
        ),
    ];
    for (name, policy) in cases {
        let llm = ScriptedLiveLlm::with_dials(MODEL, Vec::new());
        let (ctx, _cancel) = live_ctx_with(reconnect_config(policy));
        let err = match run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx) {
            Ok(_) => panic!("{name}: run_live accepted an invalid policy"),
            Err(e) => e,
        };
        assert!(
            err.to_string()
                .starts_with("invalid live reconnect policy: "),
            "{name}: {err}"
        );
        assert_eq!(llm.connects(), 0, "{name}: dialled");
    }
}

/// R4: with reconnects disabled the first resumable error ends the session; no redial. The
/// flow logs the warning `live session: reconnect disabled` with its cause first.
#[tokio::test(start_paused = true)]
async fn disabled_reconnects_end_the_session_on_the_first_resumable_error() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![dies_at_once(), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(LiveReconnect::disabled()));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("the session to end", || drained.is_finished()).await;
    let got = drained.await.unwrap();
    let _ = sess.close().await;
    let err = got.err.expect("the session ended without an error");
    assert_eq!(err.to_string(), "live session: reconnect disabled: EOF");
    assert_eq!(llm.connects(), 1);
    assert_eq!(got.events, 0);
    assert!(got.texts.is_empty());
    let disabled = capture.named("live session: reconnect disabled");
    assert_eq!(disabled.len(), 1, "{disabled:?}");
    assert_eq!(disabled[0].target, "adk");
    assert_eq!(disabled[0].level, tracing::Level::WARN);
    assert_eq!(field(&disabled[0], "cause"), "EOF");
}

/// A dial that connects, sends setupComplete and the resumption handle `h1`, then runs `extra`.
fn with_handle(extra: Vec<ScriptStep>) -> ScriptedDial {
    let mut steps = vec![
        ScriptStep::respond(setup_complete()),
        ScriptStep::respond(resumption_handle("h1")),
    ];
    steps.extend(extra);
    ScriptedDial::Connect(steps)
}

fn go_away_step(secs: u64) -> ScriptStep {
    ScriptStep::respond(go_away(Duration::from_secs(secs)))
}

fn open_turn(text: &str) -> ScriptStep {
    ScriptStep::respond(model_turn(text, false))
}

/// The handle each dial carried, in order.
fn dial_handles(llm: &ScriptedLiveLlm) -> Vec<String> {
    llm.connect_configs()
        .into_iter()
        .map(|c| c.session_resumption.map(|s| s.handle).unwrap_or_default())
        .collect()
}

/// R5: a go_away-only response never becomes an event.
#[tokio::test(start_paused = true)]
async fn go_away_produces_no_event() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![ScriptedDial::Connect(vec![
            ScriptStep::respond(setup_complete()),
            go_away_step(10),
            ScriptStep::respond(model_turn("after", true)),
        ])],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    tokio::time::sleep(Duration::from_secs(1)).await;
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert_eq!(got.events, 1, "{got:?}");
    assert_eq!(got.texts, vec!["after"]);
    assert_eq!(llm.connects(), 1, "a GoAway without a handle redialled");
}

/// R6 (a): a GoAway while idle redials at once with the handle, and spends no budget: two more
/// resumable failures still fit max_attempts = 2.
#[tokio::test(start_paused = true)]
async fn go_away_while_idle_redials_at_once_without_spending_the_budget() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![
            with_handle(vec![go_away_step(10)]),
            dies_at_once(),
            dies_at_once(),
        ],
    );
    let policy = test_live_reconnect_policy(2, 20)
        .with_initial_backoff(Duration::from_secs(1))
        .with_max_backoff(Duration::from_secs(1));
    let (ctx, _cancel) = live_ctx_with(reconnect_config(policy));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("four dials", || llm.connects() == 4).await;
    let times = llm.connect_times();
    assert_eq!(
        times[1] - times[0],
        Duration::ZERO,
        "the planned redial backed off"
    );
    assert_eq!(dial_handles(&llm)[1], "h1");
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R6 (b): a GoAway inside an open model turn waits for turn_complete; events stay in order.
#[tokio::test(start_paused = true)]
async fn go_away_mid_turn_waits_for_turn_complete() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![with_handle(vec![open_turn("part one"), go_away_step(10)])],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(llm.connects(), 1, "redialled inside an open turn");
    assert!(llm.push_steps(0, vec![ScriptStep::respond(model_turn("part two", true))]));
    wait_for("the planned redial", || llm.connects() == 2).await;
    let times = llm.connect_times();
    let gap = times[1] - times[0];
    assert!(
        gap >= Duration::from_secs(5) && gap < Duration::from_secs(9),
        "redialled after {gap:?}, not at the end of the turn"
    );
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert_eq!(got.texts, vec!["part one", "part two"]);
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R6 (c): a turn that never completes is cut at the deadline, time_left − 1 s.
#[tokio::test(start_paused = true)]
async fn go_away_redials_at_the_deadline_when_the_turn_stays_open() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![with_handle(vec![open_turn("partial"), go_away_step(2)])],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("the planned redial", || llm.connects() == 2).await;
    let times = llm.connect_times();
    assert_eq!(times[1] - times[0], Duration::from_secs(1));
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct NoArgs {}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct Pong {
    ok: bool,
}

fn ping_tool() -> Arc<dyn Tool> {
    FunctionTool::new(
        FunctionToolConfig::new("ping", "Answers ping."),
        |_ctx: Context, _args: NoArgs| async move { Ok::<_, ToolError>(Pong { ok: true }) },
    )
    .unwrap()
}

fn text_req(t: &str) -> LiveRequest {
    LiveRequest {
        content: Some(Content::from_text(t, "user")),
        ..Default::default()
    }
}

/// How many `ping` function responses `sent` holds.
fn ping_responses(sent: &[Content]) -> usize {
    sent.iter()
        .flat_map(|c| &c.parts)
        .filter(|p| {
            p.function_response
                .as_ref()
                .is_some_and(|fr| fr.name == "ping")
        })
        .count()
}

/// R6 (d): at the deadline a function response that could not be written on the old
/// connection (its sender is stuck in a held write) is delivered on the new one, exactly once.
#[tokio::test(start_paused = true)]
async fn the_deadline_moves_a_pending_function_response_to_the_new_connection() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![
            with_handle(vec![
                // The tool call comes once the sender is inside its first (held) write.
                ScriptStep::WaitForRequests(1),
                ScriptStep::respond(tool_call(&[("call_1", "ping")])),
                go_away_step(2),
            ]),
            stays_up(),
        ],
    );
    llm.hold_sends();
    let flow = Arc::new(Flow {
        model: Some(llm.clone() as Arc<dyn Llm>),
        request_processors: vec![live_config_processor as RequestProcessor],
        tools: parking_lot::RwLock::new(vec![ping_tool()]),
        ..Default::default()
    });
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(flow, ctx).unwrap();
    let drained = collect(stream);
    // "first" is taken and held mid-write; "second" waits in the input channel.
    let s1 = sess.clone();
    let first = tokio::spawn(async move { s1.send(text_req("first")).await });
    let s2 = sess.clone();
    let second = tokio::spawn(async move { s2.send(text_req("second")).await });
    wait_for("the planned redial", || llm.connects() == 2).await;
    llm.release_sends();
    wait_for("the function response on the new connection", || {
        ping_responses(&llm.connection_sent(1)) == 1
    })
    .await;
    // Room for a duplicate to show up.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(ping_responses(&llm.connection_sent(0)), 0);
    assert_eq!(ping_responses(&llm.connection_sent(1)), 1);
    assert_eq!(ping_responses(&llm.sent_contents()), 1);
    // "first" was cut mid-write when the deadline closed the old connection: send() returned Ok,
    // but neither connection received it. "second" was never taken by the old sender, so the new
    // connection delivers it.
    assert!(!sent_texts(&llm.sent_contents()).contains(&"first".to_string()));
    assert!(sent_texts(&llm.connection_sent(1)).contains(&"second".to_string()));
    assert!(first.await.unwrap().is_ok());
    assert!(second.await.unwrap().is_ok());
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R6 (e): a failed planned dial is charged and backed off like any failed redial; the session
/// goes on (it is not a first-dial failure).
#[tokio::test(start_paused = true)]
async fn a_failed_planned_dial_backs_off_and_retries() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![
            with_handle(vec![go_away_step(10)]),
            ScriptedDial::Fail(ModelError::Other("refused".into())),
            stays_up(),
        ],
    );
    let policy = test_live_reconnect_policy(5, 20)
        .with_initial_backoff(Duration::from_secs(1))
        .with_max_backoff(Duration::from_secs(1));
    let (ctx, _cancel) = live_ctx_with(reconnect_config(policy));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("the third dial", || llm.connects() == 3).await;
    let times = llm.connect_times();
    assert_eq!(times[1] - times[0], Duration::ZERO);
    assert_eq!(times[2] - times[1], Duration::from_secs(1));
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R7: a GoAway without a handle is only logged; the connection is used until it drops.
#[tokio::test(start_paused = true)]
async fn go_away_without_a_handle_waits_for_the_drop() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![ScriptedDial::Connect(vec![
            ScriptStep::respond(setup_complete()),
            go_away_step(2),
        ])],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(llm.connects(), 1, "redialled without a handle");
    assert!(llm.push_steps(0, vec![ScriptStep::FailResumable]));
    wait_for("the reactive redial", || llm.connects() == 2).await;
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R7: a second GoAway with a later time_left keeps the earlier deadline.
#[tokio::test(start_paused = true)]
async fn a_later_go_away_keeps_the_earlier_deadline() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![with_handle(vec![
            open_turn("partial"),
            go_away_step(4),
            go_away_step(10),
        ])],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("the planned redial", || llm.connects() == 2).await;
    let times = llm.connect_times();
    assert_eq!(times[1] - times[0], Duration::from_secs(3));
    sess.close().await.unwrap();
    drained.await.unwrap();
}

/// R7: a connection that fails before its planned redial takes the reactive path, budget
/// included (max_attempts = 0 gives up at once).
#[tokio::test(start_paused = true)]
async fn a_failure_before_the_planned_redial_is_reactive() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![with_handle(vec![
            open_turn("partial"),
            go_away_step(10),
            ScriptStep::FailResumable,
        ])],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(0, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let got = collect(stream).await.unwrap();
    let _ = sess.close().await;
    let err = got.err.expect("the session did not give up");
    assert!(is_live_reconnect_exhausted(&err), "{err}");
    assert_eq!(llm.connects(), 1);
}

/// R4: under `LiveReconnect::disabled()` a GoAway with a handle causes no redial.
#[tokio::test(start_paused = true)]
async fn go_away_with_reconnects_disabled_does_not_redial() {
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![with_handle(vec![go_away_step(2)])]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(LiveReconnect::disabled()));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(llm.connects(), 1);
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// One event the capture layer recorded.
#[derive(Clone, Debug)]
struct Logged {
    target: String,
    level: tracing::Level,
    message: String,
    fields: BTreeMap<String, String>,
}

/// Records every tracing event with its target, message and fields.
#[derive(Clone, Default)]
struct Capture(Arc<parking_lot::Mutex<Vec<Logged>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.insert(f.name().to_owned(), format!("{v:?}"));
            }
            fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
                self.0.insert(f.name().to_owned(), v.to_owned());
            }
        }
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        let message = fields.0.remove("message").unwrap_or_default();
        self.0.lock().push(Logged {
            target: event.metadata().target().to_owned(),
            level: *event.metadata().level(),
            message,
            fields: fields.0,
        });
    }
}

impl Capture {
    /// The recorded events whose message is `message`.
    fn named(&self, message: &str) -> Vec<Logged> {
        self.0
            .lock()
            .iter()
            .filter(|l| l.message == message)
            .cloned()
            .collect()
    }
}

fn field<'a>(l: &'a Logged, name: &str) -> &'a str {
    l.fields.get(name).map(String::as_str).unwrap_or("")
}

/// R8: reconnect activity is logged on target `adk` with its fields; the event stream holds
/// nothing about it.
#[tokio::test(start_paused = true)]
async fn reconnect_activity_is_logged_on_target_adk() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![
            with_handle(vec![go_away_step(10)]),
            dies_at_once(),
            stays_up(),
        ],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("three dials", || llm.connects() == 3).await;
    sess.close().await.unwrap();
    let got = drained.await.unwrap();

    let go_away = capture.named("live session: go_away received");
    assert_eq!(go_away.len(), 1, "{go_away:?}");
    assert_eq!(go_away[0].target, "adk");
    assert_eq!(field(&go_away[0], "time_left"), "10s");
    assert_eq!(field(&go_away[0], "has_handle"), "true");

    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(planned[0].target, "adk");
    assert_eq!(field(&planned[0], "reason"), "safe_point");

    let resumed = capture.named("live session: resumed");
    assert_eq!(resumed.len(), 2, "{resumed:?}");
    assert!(resumed.iter().all(|l| l.target == "adk"));
    assert_eq!(field(&resumed[0], "planned"), "true");
    assert_eq!(field(&resumed[0], "with_handle"), "true");
    assert_eq!(field(&resumed[1], "planned"), "false");
    assert_eq!(field(&resumed[1], "with_handle"), "true");

    let attempts = capture.named("live session: reconnect attempt");
    assert_eq!(attempts.len(), 1, "{attempts:?}");
    assert_eq!(attempts[0].target, "adk");
    assert_eq!(field(&attempts[0], "cause"), "EOF");

    // Only the resumption-handle event: nothing about reconnects reaches the stream.
    assert_eq!(got.events, 1, "{got:?}");
    assert!(got.texts.is_empty());
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R6: a response the reader already queued behind the GoAway is delivered before the planned
/// redial.
#[tokio::test(start_paused = true)]
async fn a_response_queued_behind_the_go_away_is_delivered() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![
            with_handle(vec![
                go_away_step(10),
                ScriptStep::respond(model_turn("tail", true)),
            ]),
            stays_up(),
        ],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("the planned redial", || llm.connects() == 2).await;
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert_eq!(got.texts, vec!["tail".to_string()], "{got:?}");
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R6 (b): a GoAway during a write redials once the write ends, not at the deadline.
#[tokio::test(start_paused = true)]
async fn a_write_in_flight_delays_the_redial_only_until_it_ends() {
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![
            with_handle(vec![ScriptStep::WaitForRequests(1), go_away_step(30)]),
            stays_up(),
        ],
    );
    llm.hold_sends();
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    let s1 = sess.clone();
    let first = tokio::spawn(async move { s1.send(text_req("first")).await });
    // The GoAway arrives while "first" is held mid-write: no redial yet.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(llm.connects(), 1, "redialled during a write");
    let released = tokio::time::Instant::now();
    llm.release_sends();
    // The model answers "first" at once, so the redial waits for nothing but the write.
    assert!(llm.push_steps(0, vec![ScriptStep::respond(model_turn("reply", true))]));
    wait_for("the planned redial", || llm.connects() == 2).await;
    let waited = llm.connect_times()[1] - released;
    assert!(
        waited < Duration::from_secs(1),
        "the redial waited {waited:?} after the write ended"
    );
    assert!(first.await.unwrap().is_ok());
    assert_eq!(llm.connection_sent(0).len(), 1);
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// The text of every part in `sent`, in order.
fn sent_texts(sent: &[Content]) -> Vec<String> {
    sent.iter()
        .flat_map(|c| &c.parts)
        .filter(|p| !p.text.is_empty())
        .map(|p| p.text.clone())
        .collect()
}

/// A dial with a handle that sends a GoAway (10 s left) once the flow has started writing.
fn go_away_after_a_write() -> ScriptedDial {
    with_handle(vec![ScriptStep::WaitForRequests(1), go_away_step(10)])
}

/// R6: a user turn written just before a GoAway waits for its reply; the redial comes at the
/// safe point once the model turn completes.
#[tokio::test(start_paused = true)]
async fn a_user_turn_awaiting_its_reply_delays_the_redial_until_the_turn_completes() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![go_away_after_a_write(), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    sess.send(text_req("question")).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(llm.connects(), 1, "redialled before the model answered");
    assert!(llm.push_steps(0, vec![ScriptStep::respond(model_turn("answer", true))]));
    wait_for("the planned redial", || llm.connects() == 2).await;
    let gap = llm.connect_times()[1] - llm.connect_times()[0];
    assert!(
        gap >= Duration::from_secs(3) && gap < Duration::from_secs(9),
        "redialled after {gap:?}, not when the turn completed"
    );
    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(field(&planned[0], "reason"), "safe_point");
    assert_eq!(sent_texts(&llm.connection_sent(0)), vec!["question"]);
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert_eq!(got.texts, vec!["answer"]);
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R6: a user turn the model never answers is cut at the deadline, time_left − 1 s.
#[tokio::test(start_paused = true)]
async fn a_user_turn_never_answered_redials_at_the_deadline() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![go_away_after_a_write(), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    sess.send(text_req("question")).await.unwrap();
    wait_for("the planned redial", || llm.connects() == 2).await;
    assert_eq!(
        llm.connect_times()[1] - llm.connect_times()[0],
        Duration::from_secs(9)
    );
    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(field(&planned[0], "reason"), "deadline");
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// A response with only `interrupted` set: the server cut the model turn short (a barge-in).
fn interrupted() -> ScriptStep {
    ScriptStep::respond(LlmResponse {
        interrupted: true,
        ..Default::default()
    })
}

/// A dial for the barge-in tests: once the flow wrote user turn A, the model starts answering it
/// (no turn_complete); once the flow wrote user turn B too, the server interrupts that answer and
/// sends a GoAway (10 s left).
fn barge_in_dial() -> ScriptedDial {
    with_handle(vec![
        ScriptStep::WaitForRequests(1),
        open_turn("answer to A"),
        ScriptStep::WaitForRequests(2),
        interrupted(),
        go_away_step(10),
    ])
}

/// Sends user turn A, waits until the start of the model's answer to it is on the stream (so
/// that model turn started before B), then sends user turn B. Returns when B was taken; the
/// GoAway of [`barge_in_dial`] arrives at that same (paused) instant.
async fn barge_in(sess: &Arc<dyn LiveSession>, seen: &AtomicUsize) -> Instant {
    sess.send(text_req("A")).await.unwrap();
    // The resumption-handle event, then the start of the answer to A.
    wait_for("the answer to A on the stream", || {
        seen.load(Ordering::SeqCst) == 2
    })
    .await;
    sess.send(text_req("B")).await.unwrap();
    Instant::now()
}

/// R1: a user turn sent while the model answers the previous one (a barge-in) is not answered by
/// that turn's `interrupted`: the redial waits until a later model turn completes, then happens at
/// the safe point.
#[tokio::test(start_paused = true)]
async fn a_barge_in_waits_for_the_reply_to_the_newer_user_turn() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![barge_in_dial(), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let (drained, seen) = collect_counting(stream);
    let sent_b = barge_in(&sess, &seen).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(llm.connects(), 1, "redialled while B waited for its reply");
    assert!(llm.push_steps(
        0,
        vec![ScriptStep::respond(model_turn("answer to B", true))]
    ));
    wait_for("the planned redial", || llm.connects() == 2).await;
    let waited = llm.connect_times()[1] - sent_b;
    assert!(
        waited >= Duration::from_secs(3) && waited < Duration::from_secs(9),
        "redialled {waited:?} after B, not when its reply completed"
    );
    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(field(&planned[0], "reason"), "safe_point");
    assert_eq!(sent_texts(&llm.connection_sent(0)), vec!["A", "B"]);
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert_eq!(got.texts, vec!["answer to A", "answer to B"]);
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R3: a barge-in the model never answers is cut at the deadline, time_left − 1 s.
#[tokio::test(start_paused = true)]
async fn a_barge_in_never_answered_redials_at_the_deadline() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![barge_in_dial(), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let (drained, seen) = collect_counting(stream);
    let sent_b = barge_in(&sess, &seen).await;
    wait_for("the planned redial", || llm.connects() == 2).await;
    assert_eq!(llm.connect_times()[1] - sent_b, Duration::from_secs(9));
    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(field(&planned[0], "reason"), "deadline");
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R2: user turns sent before the model's reply started are all answered by it: its
/// turn_complete makes the safe point at once.
#[tokio::test(start_paused = true)]
async fn user_turns_sent_before_the_reply_are_answered_by_it() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![
            with_handle(vec![
                ScriptStep::WaitForRequests(2),
                ScriptStep::respond(model_turn("answer", true)),
                go_away_step(10),
            ]),
            stays_up(),
        ],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    sess.send(text_req("A")).await.unwrap();
    sess.send(text_req("B")).await.unwrap();
    let sent_b = Instant::now();
    wait_for("the planned redial", || llm.connects() == 2).await;
    assert_eq!(llm.connect_times()[1] - sent_b, Duration::ZERO);
    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(field(&planned[0], "reason"), "safe_point");
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert_eq!(got.texts, vec!["answer"]);
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R1: a function response sent inside an open model turn (a tool round-trip) is answered by
/// that turn: its turn_complete makes the safe point at once.
#[tokio::test(start_paused = true)]
async fn a_tool_round_trip_is_answered_by_its_own_turn() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![
            with_handle(vec![
                ScriptStep::respond(tool_call(&[("call_1", "ping")])),
                // The flow wrote the function response.
                ScriptStep::WaitForRequests(1),
                ScriptStep::respond(model_turn("pong", true)),
                go_away_step(10),
            ]),
            stays_up(),
        ],
    );
    let flow = Arc::new(Flow {
        model: Some(llm.clone() as Arc<dyn Llm>),
        request_processors: vec![live_config_processor as RequestProcessor],
        tools: parking_lot::RwLock::new(vec![ping_tool()]),
        ..Default::default()
    });
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(flow, ctx).unwrap();
    let drained = collect(stream);
    wait_for("the planned redial", || llm.connects() == 2).await;
    let times = llm.connect_times();
    assert_eq!(times[1] - times[0], Duration::ZERO);
    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(field(&planned[0], "reason"), "safe_point");
    assert_eq!(ping_responses(&llm.connection_sent(0)), 1);
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert_eq!(got.texts, vec!["pong"]);
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// A dial with a handle whose server sends a GoAway (10 s left) right away.
fn go_away_at_once() -> ScriptedDial {
    with_handle(vec![go_away_step(10)])
}

/// R5: planned redials of connections that lived less than healthy_uptime count as short-lived:
/// past max_short_lived the session ends with the budget error instead of redialing, with no
/// backoff before that and no `planned redial` line for the refused one.
#[tokio::test(start_paused = true)]
async fn short_planned_redials_count_toward_max_short_lived() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(
        MODEL,
        vec![go_away_at_once(), go_away_at_once(), go_away_at_once()],
    );
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 2)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    wait_for("the session to end", || drained.is_finished()).await;
    let got = drained.await.unwrap();
    let _ = sess.close().await;
    let err = got.err.expect("the session did not give up");
    assert!(is_live_reconnect_exhausted(&err), "{err}");
    assert_eq!(
        err.to_string(),
        "live session: reconnect budget exhausted: 2 short-lived connections in one invocation"
    );
    assert_eq!(llm.connects(), 3);
    let times = llm.connect_times();
    assert!(
        times.iter().all(|t| *t == times[0]),
        "a planned redial backed off: {times:?}"
    );
    let planned = capture.named("live session: planned redial");
    let counts: Vec<&str> = planned.iter().map(|l| field(l, "short_lived")).collect();
    assert_eq!(counts, vec!["1", "2"], "{planned:?}");
}

/// R5: a planned redial after a connection that outlived healthy_uptime (1 s here) is not
/// short-lived.
#[tokio::test(start_paused = true)]
async fn a_planned_redial_after_a_long_connection_is_not_short_lived() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![with_handle(Vec::new()), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let drained = collect(stream);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(llm.push_steps(0, vec![go_away_step(10)]));
    wait_for("the planned redial", || llm.connects() == 2).await;
    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(field(&planned[0], "reason"), "safe_point");
    assert_eq!(field(&planned[0], "short_lived"), "0");
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert!(got.err.is_none(), "{:?}", got.err);
}

/// R1 when the consumer lags: the start of the answer to A was already read from the connection
/// (but not yet handled, because the caller is not draining the stream) when user turn B was
/// sent. That turn answers A only, so its `interrupted` keeps the redial waiting for B's reply.
#[tokio::test(start_paused = true)]
async fn a_barge_in_while_the_consumer_lags_waits_for_the_newer_user_turn() {
    crate::telemetry::span_digest::pin_tracing_interest();
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![barge_in_dial(), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(5, 20)));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    // Nothing drains the stream yet: the consumer blocks pushing the resumption-handle event.
    sess.send(text_req("A")).await.unwrap();
    // Paused time advances only once every task is parked: by then the reader has read the
    // start of the answer to A and queued it behind the blocked consumer.
    tokio::time::sleep(Duration::from_millis(10)).await;
    sess.send(text_req("B")).await.unwrap();
    let sent_b = Instant::now();
    let drained = collect(stream);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(llm.connects(), 1, "redialled while B waited for its reply");
    assert!(llm.push_steps(
        0,
        vec![ScriptStep::respond(model_turn("answer to B", true))]
    ));
    wait_for("the planned redial", || llm.connects() == 2).await;
    let waited = llm.connect_times()[1] - sent_b;
    assert!(
        waited >= Duration::from_secs(3) && waited < Duration::from_secs(9),
        "redialled {waited:?} after B, not when its reply completed"
    );
    let planned = capture.named("live session: planned redial");
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(field(&planned[0], "reason"), "safe_point");
    assert_eq!(sent_texts(&llm.connection_sent(0)), vec!["A", "B"]);
    sess.close().await.unwrap();
    let got = drained.await.unwrap();
    assert_eq!(got.texts, vec!["answer to A", "answer to B"]);
    assert!(got.err.is_none(), "{:?}", got.err);
}
