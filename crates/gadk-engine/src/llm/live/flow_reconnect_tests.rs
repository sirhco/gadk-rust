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

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gadk_agent::{AgentError, EventStream, LiveReconnect, LiveRunConfig};
use gadk_model::Llm;
use tokio::task::JoinHandle;

use crate::llm::live::flow::run_live;
use crate::llm::live::test_server::{
    live_ctx_with, live_flow, reconnect_config, test_live_reconnect_policy,
};
use crate::testutil::live::{ScriptStep, ScriptedDial, ScriptedLiveLlm, setup_complete};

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
fn collect(mut stream: EventStream) -> JoinHandle<Collected> {
    tokio::spawn(async move {
        let mut got = Collected::default();
        while let Some(item) = stream.next().await {
            match item {
                Ok(ev) => {
                    got.events += 1;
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
    })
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

/// R4: with reconnects disabled the first resumable error ends the session; no redial.
#[tokio::test(start_paused = true)]
async fn disabled_reconnects_end_the_session_on_the_first_resumable_error() {
    let llm = ScriptedLiveLlm::with_dials(MODEL, vec![dies_at_once(), stays_up()]);
    let (ctx, _cancel) = live_ctx_with(reconnect_config(LiveReconnect::disabled()));
    let (sess, stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
    let got = collect(stream).await.unwrap();
    let _ = sess.close().await;
    let err = got.err.expect("the session ended without an error");
    assert_eq!(err.to_string(), "live session: reconnect disabled: EOF");
    assert_eq!(llm.connects(), 1);
    assert_eq!(got.events, 0);
    assert!(got.texts.is_empty());
}
