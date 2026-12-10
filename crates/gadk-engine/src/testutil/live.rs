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

//! Scripted in-memory live model (a stand-in for a live server where no socket is needed), plus the
//! responses that server messages decode to.
//!
//! A [`ScriptedLiveLlm`](crate::testutil::live::ScriptedLiveLlm) connection yields its scripted
//! responses in order, then parks until the flow closes it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use gadk_genai::{Content, FunctionCall, LiveConnectConfig, Part};
use gadk_model::{
    LiveConnError, LiveConnErrorKind, LiveConnection, Llm, LlmRequest, LlmResponse, ModelError,
    RealtimeInput,
};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::Instant;

/// One step of a per-connection script (see [`ScriptedLiveLlm::with_dials`]).
#[derive(Debug)]
#[non_exhaustive]
pub enum ScriptStep {
    /// `recv` returns this response (boxed: a response is large; build it with
    /// [`ScriptStep::respond`]).
    Respond(Box<LlmResponse>),
    /// `recv` fails with a resumable error (kind `ConnectionLost`, text `EOF`), as a dropped
    /// socket does.
    FailResumable,
    /// `recv` waits until the flow has started this many writes (`send_content` or
    /// `send_realtime`) on this connection in total; a write held by
    /// [`ScriptedLiveLlm::hold_sends`] counts from the moment it starts.
    WaitForRequests(usize),
}

impl ScriptStep {
    /// A [`ScriptStep::Respond`] step.
    pub fn respond(r: LlmResponse) -> ScriptStep {
        ScriptStep::Respond(Box::new(r))
    }
}

/// What one `connect_live` call of a [`ScriptedLiveLlm`] built with
/// [`ScriptedLiveLlm::with_dials`] does.
#[derive(Debug)]
#[non_exhaustive]
pub enum ScriptedDial {
    /// The dial succeeds; the connection runs these steps, then parks until it is closed.
    Connect(Vec<ScriptStep>),
    /// The dial fails with this error.
    Fail(ModelError),
}

/// One dial of a [`ScriptedLiveLlm`]: its script (with-dials mode), the contents sent on it,
/// the writes started on it, and whether it was closed.
struct ConnState {
    steps: Mutex<VecDeque<ScriptStep>>,
    sent: Mutex<Vec<Content>>,
    writes_started: AtomicUsize,
    closed: AtomicBool,
    notify: Notify,
}

impl ConnState {
    fn new(steps: Vec<ScriptStep>) -> Arc<ConnState> {
        Arc::new(ConnState {
            steps: Mutex::new(steps.into()),
            sent: Mutex::new(Vec::new()),
            writes_started: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    /// Counts a started write and wakes a `recv` waiting for it.
    fn write_started(&self) {
        self.writes_started.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// Shared state of a [`ScriptedLiveLlm`] and every connection it opened.
struct ScriptedState {
    responses: Mutex<VecDeque<LlmResponse>>,
    sent: Mutex<Vec<Content>>,
    closed: AtomicBool,
    close_notify: Notify,
    fail_history: bool,
    never_connect: bool,
    connects: AtomicUsize,
    sends_held: AtomicBool,
    sends_released: Notify,
    recv_error: Mutex<Option<String>>,
    /// `Some` in with-dials mode: what the next dials do, in order.
    dials: Option<Mutex<VecDeque<ScriptedDial>>>,
    /// One entry per dial, failed dials included.
    conns: Mutex<Vec<Arc<ConnState>>>,
    /// The config of every dial, in order.
    connect_cfgs: Mutex<Vec<LiveConnectConfig>>,
    /// When every dial was made, in order.
    connect_times: Mutex<Vec<Instant>>,
}

/// An [`Llm`] whose `connect_live` returns an in-memory connection that yields `responses` in order
/// and records what the flow sends. Its `generate_content` yields nothing: it is for live runs
/// only. All connections share one script, unless the model is built with
/// [`with_dials`](Self::with_dials), which gives each dial its own.
pub struct ScriptedLiveLlm {
    name: String,
    state: Arc<ScriptedState>,
}

impl ScriptedLiveLlm {
    fn build(
        name: &str,
        responses: Vec<LlmResponse>,
        fail_history: bool,
        never_connect: bool,
        dials: Option<Vec<ScriptedDial>>,
    ) -> Arc<ScriptedLiveLlm> {
        Arc::new(ScriptedLiveLlm {
            name: name.to_owned(),
            state: Arc::new(ScriptedState {
                responses: Mutex::new(responses.into()),
                sent: Mutex::new(Vec::new()),
                closed: AtomicBool::new(false),
                close_notify: Notify::new(),
                fail_history,
                never_connect,
                connects: AtomicUsize::new(0),
                sends_held: AtomicBool::new(false),
                sends_released: Notify::new(),
                recv_error: Mutex::new(None),
                dials: dials.map(|d| Mutex::new(d.into())),
                conns: Mutex::new(Vec::new()),
                connect_cfgs: Mutex::new(Vec::new()),
                connect_times: Mutex::new(Vec::new()),
            }),
        })
    }

    /// A model named `name` whose connections yield `responses` in order, then park until closed.
    pub fn new(name: &str, responses: Vec<LlmResponse>) -> Arc<ScriptedLiveLlm> {
        Self::build(name, responses, false, false, None)
    }

    /// `send_history` fails client-side, as a history holding a NaN value (which JSON cannot
    /// encode) does.
    pub fn failing_history(name: &str) -> Arc<ScriptedLiveLlm> {
        Self::build(name, Vec::new(), true, false, None)
    }

    /// A model whose `connect_live` never resolves (the dial is still counted by
    /// [`connects`](Self::connects)), so the live flow stays in its connect wait.
    pub fn never_connecting(name: &str) -> Arc<ScriptedLiveLlm> {
        Self::build(name, Vec::new(), false, true, None)
    }

    /// A model whose dials follow `dials` in order: each [`ScriptedDial::Connect`] gives a
    /// connection with its own script and close state, each [`ScriptedDial::Fail`] fails that
    /// dial. Dials past the list connect with an empty script (they park until closed).
    pub fn with_dials(name: &str, dials: Vec<ScriptedDial>) -> Arc<ScriptedLiveLlm> {
        Self::build(name, Vec::new(), false, false, Some(dials))
    }

    /// Appends `steps` to the script of dial `conn` (0-based, failed dials included) and wakes
    /// its `recv`; `false` when there is no such dial. Only a model built with
    /// [`with_dials`](Self::with_dials) runs per-dial scripts.
    pub fn push_steps(&self, conn: usize, steps: Vec<ScriptStep>) -> bool {
        let Some(state) = self.state.conns.lock().get(conn).cloned() else {
            return false;
        };
        state.steps.lock().extend(steps);
        state.notify.notify_waiters();
        true
    }

    /// The config of every dial, in order.
    pub fn connect_configs(&self) -> Vec<LiveConnectConfig> {
        self.state.connect_cfgs.lock().clone()
    }

    /// When every dial was made (tokio time, so paused tests see exact offsets), in order.
    pub fn connect_times(&self) -> Vec<Instant> {
        self.state.connect_times.lock().clone()
    }

    /// The contents the flow sent on dial `conn` (0-based, failed dials included); empty when
    /// there is no such dial.
    pub fn connection_sent(&self, conn: usize) -> Vec<Content> {
        self.state
            .conns
            .lock()
            .get(conn)
            .map(|c| c.sent.lock().clone())
            .unwrap_or_default()
    }

    /// From now on every connection's `send_content` and `send_realtime` wait until
    /// [`release_sends`](Self::release_sends): a request the flow's sender task takes stays in
    /// flight.
    pub fn hold_sends(&self) {
        self.state.sends_held.store(true, Ordering::SeqCst);
    }

    /// Lets held and later sends through.
    pub fn release_sends(&self) {
        self.state.sends_held.store(false, Ordering::SeqCst);
        self.state.sends_released.notify_waiters();
    }

    /// Makes every connection's `recv` (pending or later, once the scripted responses are used
    /// up) fail with a non-resumable error whose text is `message`. `message` must not contain a
    /// text that marks an error resumable ("EOF", "broken pipe", "connection reset", "GoAway").
    pub fn fail_connections(&self, message: &str) {
        debug_assert!(
            !LiveConnError::new(LiveConnErrorKind::Other, message).is_resumable(),
            "fail_connections needs a non-resumable message, got {message:?}"
        );
        *self.state.recv_error.lock() = Some(message.to_owned());
        self.state.close_notify.notify_waiters();
    }

    /// Every content the flow sent on any connection (function responses included), in order.
    pub fn sent_contents(&self) -> Vec<Content> {
        self.state.sent.lock().clone()
    }

    /// Whether the flow closed a connection.
    pub fn closed(&self) -> bool {
        self.state.closed.load(Ordering::SeqCst)
    }

    /// How many connections the flow opened.
    pub fn connects(&self) -> usize {
        self.state.connects.load(Ordering::SeqCst)
    }
}

impl Llm for ScriptedLiveLlm {
    fn name(&self) -> &str {
        &self.name
    }

    fn generate_content(
        &self,
        _req: LlmRequest,
        _stream: bool,
    ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
        futures::stream::empty().boxed()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn connect_live<'a>(
        &'a self,
        cfg: LiveConnectConfig,
    ) -> BoxFuture<'a, Result<Box<dyn LiveConnection>, ModelError>> {
        self.state.connects.fetch_add(1, Ordering::SeqCst);
        self.state.connect_cfgs.lock().push(cfg);
        self.state.connect_times.lock().push(Instant::now());
        if self.state.never_connect {
            return Box::pin(std::future::pending());
        }
        let (steps, scripted) = match &self.state.dials {
            None => (Vec::new(), false),
            Some(dials) => {
                let next = dials.lock().pop_front();
                match next {
                    None => (Vec::new(), true),
                    Some(ScriptedDial::Connect(steps)) => (steps, true),
                    Some(ScriptedDial::Fail(err)) => {
                        let failed = ConnState::new(Vec::new());
                        failed.closed.store(true, Ordering::SeqCst);
                        self.state.conns.lock().push(failed);
                        return Box::pin(async move { Err(err) });
                    }
                }
            }
        };
        let own = ConnState::new(steps);
        self.state.conns.lock().push(own.clone());
        let conn: Box<dyn LiveConnection> = Box::new(ScriptedConn {
            shared: self.state.clone(),
            own,
            scripted,
        });
        Box::pin(async move { Ok(conn) })
    }
}

struct ScriptedConn {
    shared: Arc<ScriptedState>,
    own: Arc<ConnState>,
    /// With-dials mode: `recv` runs `own.steps`, and closing closes only this connection.
    scripted: bool,
}

impl ScriptedConn {
    /// Returns once sends are not held.
    async fn wait_while_held(&self) {
        loop {
            let released = self.shared.sends_released.notified();
            if !self.shared.sends_held.load(Ordering::SeqCst) {
                return;
            }
            released.await;
        }
    }

    /// The next step to run, or `None` while the script is empty or waits for writes.
    fn next_step(&self) -> Option<ScriptStep> {
        let mut steps = self.own.steps.lock();
        if let Some(ScriptStep::WaitForRequests(n)) = steps.front()
            && self.own.writes_started.load(Ordering::SeqCst) < *n
        {
            return None;
        }
        steps.pop_front()
    }

    fn is_closed(&self) -> bool {
        if self.scripted {
            self.own.closed.load(Ordering::SeqCst)
        } else {
            self.shared.closed.load(Ordering::SeqCst)
        }
    }
}

#[async_trait]
impl LiveConnection for ScriptedConn {
    async fn send_history(&self, _history: &[Content]) -> Result<(), LiveConnError> {
        if self.shared.fail_history {
            return Err(LiveConnError::new(
                LiveConnErrorKind::Other,
                "failed to send history: cannot encode NaN as JSON",
            ));
        }
        Ok(())
    }

    async fn send_content(&self, content: Content) -> Result<(), LiveConnError> {
        self.own.write_started();
        self.wait_while_held().await;
        self.shared.sent.lock().push(content.clone());
        self.own.sent.lock().push(content);
        Ok(())
    }

    async fn send_realtime(&self, _input: RealtimeInput) -> Result<(), LiveConnError> {
        self.own.write_started();
        self.wait_while_held().await;
        Ok(())
    }

    /// With-dials mode: this dial's script; otherwise the shared responses in order. Then the
    /// error set by `fail_connections`, if any; otherwise parks until `close`, then a
    /// non-resumable error.
    async fn recv(&self) -> Result<Option<LlmResponse>, LiveConnError> {
        loop {
            let shared_notified = self.shared.close_notify.notified();
            let own_notified = self.own.notify.notified();
            if self.scripted {
                match self.next_step() {
                    Some(ScriptStep::Respond(r)) => return Ok(Some(*r)),
                    Some(ScriptStep::FailResumable) => return Err(LiveConnError::eof()),
                    // A wait whose writes have started: go on with the next step.
                    Some(ScriptStep::WaitForRequests(_)) => continue,
                    None => {}
                }
            } else if let Some(r) = self.shared.responses.lock().pop_front() {
                return Ok(Some(r));
            }
            if let Some(message) = self.shared.recv_error.lock().clone() {
                return Err(LiveConnError::new(LiveConnErrorKind::Other, message));
            }
            if self.is_closed() {
                return Err(LiveConnError::new(
                    LiveConnErrorKind::Other,
                    "scripted connection closed",
                ));
            }
            tokio::select! {
                _ = shared_notified => {}
                _ = own_notified => {}
            }
        }
    }

    async fn close(&self) -> Result<(), LiveConnError> {
        self.own.closed.store(true, Ordering::SeqCst);
        self.own.notify.notify_waiters();
        self.shared.closed.store(true, Ordering::SeqCst);
        self.shared.close_notify.notify_waiters();
        Ok(())
    }
}

/// The response the Gemini live client delivers for the server's `{"setupComplete":{}}` (it buffers
/// that message for the first receive): an empty response. A live server sends it before any other
/// message, so a script that stands in for one starts with this.
pub fn setup_complete() -> LlmResponse {
    LlmResponse::default()
}

/// The response for `{"toolCall":{"functionCalls":[{"id":<id>,"name":<name>,"args":{}}, …]}}`:
/// a `"model"` content with one function-call part per `(id, name)`, in order, each with empty
/// args.
pub fn tool_call(calls: &[(&str, &str)]) -> LlmResponse {
    LlmResponse {
        content: Some(Content {
            role: "model".into(),
            parts: calls
                .iter()
                .map(|(id, name)| Part {
                    function_call: Some(FunctionCall {
                        id: (*id).to_owned(),
                        name: (*name).to_owned(),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .collect(),
        }),
        ..Default::default()
    }
}

/// The response for
/// `{"serverContent":{"modelTurn":{"parts":[{"text":<text>}],"role":"model"},"turnComplete":<turn_complete>}}`.
pub fn model_turn(text: &str, turn_complete: bool) -> LlmResponse {
    LlmResponse {
        content: Some(Content::from_text(text, "model")),
        turn_complete,
        ..Default::default()
    }
}

/// The response gadk-gemini maps the Live API's `{"goAway":{"timeLeft":…}}` to: only `go_away`
/// set.
pub fn go_away(time_left: Duration) -> LlmResponse {
    LlmResponse {
        go_away: Some(time_left),
        ..Default::default()
    }
}

/// The response for `{"sessionResumptionUpdate":{"newHandle":<handle>}}`: only
/// `session_resumption_handle` set.
pub fn resumption_handle(handle: &str) -> LlmResponse {
    LlmResponse {
        session_resumption_handle: handle.to_owned(),
        ..Default::default()
    }
}

/// A live model for scripts built from [`tool_call`] and [`model_turn`]: a [`ScriptedLiveLlm`]
/// named `"live-test-model"` that yields [`setup_complete`] and then `responses`.
pub fn go_live_test_llm(responses: Vec<LlmResponse>) -> Arc<ScriptedLiveLlm> {
    let mut script = Vec::with_capacity(responses.len() + 1);
    script.push(setup_complete());
    script.extend(responses);
    ScriptedLiveLlm::new("live-test-model", script)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::live::test_server::{FakeConn, FakeLiveServer, serve};

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "fail_connections needs a non-resumable message")]
    fn fail_connections_rejects_a_resumable_message() {
        go_live_test_llm(Vec::new()).fail_connections("connection reset");
    }

    /// What the real Gemini live client decodes from Go's fake Live server messages (the exact
    /// strings the agentanalytics live tests send) equals what the helpers script.
    #[tokio::test]
    async fn helpers_match_the_gemini_decoding_of_go_fake_server_messages() {
        const TOOL_CALL: &str =
            r#"{"toolCall":{"functionCalls":[{"id":"call-1","name":"run_helper","args":{}}]}}"#;
        const DONE: &str = r#"{"serverContent":{"modelTurn":{"parts":[{"text":"done"}],"role":"model"},"turnComplete":true}}"#;
        let server = FakeLiveServer::start(serve(|_, mut conn: FakeConn| async move {
            for msg in [TOOL_CALL, DONE] {
                assert!(conn.write_text(msg).await, "writing {msg}");
            }
            conn.block_until_client_closes().await;
        }))
        .await;
        let model = server.model().await;
        let conn = model
            .connect_live(LiveConnectConfig::default())
            .await
            .unwrap();
        let mut got = Vec::new();
        for _ in 0..3 {
            let resp = conn.recv().await.unwrap().unwrap();
            got.push(resp);
        }
        conn.close().await.unwrap();

        assert_eq!(
            got,
            vec![
                setup_complete(),
                tool_call(&[("call-1", "run_helper")]),
                model_turn("done", true),
            ]
        );
    }

    /// The scripted connection yields the script in order, records sends, and ends after close.
    #[tokio::test]
    async fn scripted_connection_yields_script_then_parks_until_closed() {
        let llm = go_live_test_llm(vec![tool_call(&[("call-1", "t")])]);
        assert_eq!(llm.name(), "live-test-model");
        let conn = llm
            .connect_live(LiveConnectConfig::default())
            .await
            .unwrap();
        assert_eq!(llm.connects(), 1);
        assert_eq!(conn.recv().await.unwrap(), Some(setup_complete()));
        assert_eq!(
            conn.recv().await.unwrap(),
            Some(tool_call(&[("call-1", "t")]))
        );
        conn.send_content(Content::from_text("hi", "user"))
            .await
            .unwrap();
        assert_eq!(llm.sent_contents(), vec![Content::from_text("hi", "user")]);
        let parked = tokio::time::timeout(std::time::Duration::from_millis(50), conn.recv()).await;
        assert!(parked.is_err(), "recv returned before close");
        conn.close().await.unwrap();
        assert!(llm.closed());
        assert!(conn.recv().await.is_err());
    }

    /// Held sends stay in flight until released; `fail_connections` ends `recv` with a
    /// non-resumable error.
    #[tokio::test]
    async fn scripted_connection_holds_sends_and_fails_on_demand() {
        let llm = go_live_test_llm(Vec::new());
        let conn = llm
            .connect_live(LiveConnectConfig::default())
            .await
            .unwrap();
        assert_eq!(conn.recv().await.unwrap(), Some(setup_complete()));
        llm.hold_sends();
        let mut send = conn.send_content(Content::from_text("held", "user"));
        assert!(
            futures::poll!(send.as_mut()).is_pending(),
            "a held send completed"
        );
        assert!(llm.sent_contents().is_empty());
        llm.release_sends();
        send.await.unwrap();
        assert_eq!(
            llm.sent_contents(),
            vec![Content::from_text("held", "user")]
        );
        llm.fail_connections("scripted connection failed");
        let err = conn.recv().await.unwrap_err();
        assert_eq!(err.to_string(), "scripted connection failed");
        assert!(!err.is_resumable());
    }

    /// A never-connecting model counts the dial and never returns a connection.
    #[tokio::test(start_paused = true)]
    async fn a_never_connecting_model_counts_the_dial_and_never_resolves() {
        let llm = ScriptedLiveLlm::never_connecting("never");
        let dial = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            llm.connect_live(LiveConnectConfig::default()),
        )
        .await;
        assert!(dial.is_err(), "connect_live resolved");
        assert_eq!(llm.connects(), 1);
    }

    fn step(r: LlmResponse) -> ScriptStep {
        ScriptStep::respond(r)
    }

    /// Each dial runs its own script with its own close state; a failed dial fails; dials past
    /// the list park until closed.
    #[tokio::test(start_paused = true)]
    async fn dials_follow_their_own_scripts() {
        let llm = ScriptedLiveLlm::with_dials(
            "dials",
            vec![
                ScriptedDial::Connect(vec![
                    step(model_turn("one", true)),
                    ScriptStep::FailResumable,
                ]),
                ScriptedDial::Fail(ModelError::Other("refused".into())),
                ScriptedDial::Connect(vec![step(model_turn("three", true))]),
            ],
        );
        let c1 = llm
            .connect_live(LiveConnectConfig::default())
            .await
            .unwrap();
        assert_eq!(c1.recv().await.unwrap(), Some(model_turn("one", true)));
        let err = c1.recv().await.unwrap_err();
        assert!(err.is_resumable());
        assert_eq!(err.to_string(), "EOF");
        let refused = llm
            .connect_live(LiveConnectConfig::default())
            .await
            .err()
            .expect("the second dial connected");
        assert_eq!(refused.to_string(), "refused");
        let c3 = llm
            .connect_live(LiveConnectConfig::default())
            .await
            .unwrap();
        c1.close().await.unwrap();
        assert_eq!(c3.recv().await.unwrap(), Some(model_turn("three", true)));
        let parked = tokio::time::timeout(std::time::Duration::from_millis(50), c3.recv()).await;
        assert!(parked.is_err(), "closing dial 1 closed dial 3");
        let c4 = llm
            .connect_live(LiveConnectConfig::default())
            .await
            .unwrap();
        let parked = tokio::time::timeout(std::time::Duration::from_millis(50), c4.recv()).await;
        assert!(parked.is_err(), "a dial past the list did not park");
        assert_eq!(llm.connects(), 4);
        assert_eq!(llm.connect_configs().len(), 4);
    }

    /// `WaitForRequests` releases once enough writes have started (a held write counts);
    /// contents are recorded per dial.
    #[tokio::test]
    async fn wait_for_requests_counts_started_writes() {
        let llm = ScriptedLiveLlm::with_dials(
            "writes",
            vec![ScriptedDial::Connect(vec![
                ScriptStep::WaitForRequests(1),
                step(model_turn("after", true)),
            ])],
        );
        let conn = llm
            .connect_live(LiveConnectConfig::default())
            .await
            .unwrap();
        let mut recv = conn.recv();
        assert!(
            futures::poll!(recv.as_mut()).is_pending(),
            "recv passed the wait before any write"
        );
        llm.hold_sends();
        let mut send = conn.send_content(Content::from_text("x", "user"));
        assert!(
            futures::poll!(send.as_mut()).is_pending(),
            "a held send completed"
        );
        assert_eq!(recv.await.unwrap(), Some(model_turn("after", true)));
        llm.release_sends();
        send.await.unwrap();
        assert_eq!(
            llm.connection_sent(0),
            vec![Content::from_text("x", "user")]
        );
        assert!(llm.connection_sent(1).is_empty());
    }

    /// `push_steps` feeds a parked dial; every dial's config and time are recorded.
    #[tokio::test(start_paused = true)]
    async fn push_steps_and_connect_records() {
        let llm = ScriptedLiveLlm::with_dials("records", Vec::new());
        let cfg = LiveConnectConfig {
            session_resumption: Some(gadk_genai::SessionResumptionConfig {
                handle: "h1".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let first = llm.connect_live(cfg).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let _second = llm
            .connect_live(LiveConnectConfig::default())
            .await
            .unwrap();
        let times = llm.connect_times();
        assert_eq!(times[1] - times[0], Duration::from_secs(1));
        assert_eq!(
            llm.connect_configs()[0]
                .session_resumption
                .as_ref()
                .map(|s| s.handle.as_str()),
            Some("h1")
        );
        assert!(llm.push_steps(
            0,
            vec![
                step(go_away(Duration::from_secs(5))),
                step(resumption_handle("h2")),
            ]
        ));
        assert!(!llm.push_steps(7, Vec::new()));
        assert_eq!(
            first.recv().await.unwrap().and_then(|r| r.go_away),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            first
                .recv()
                .await
                .unwrap()
                .map(|r| r.session_resumption_handle),
            Some("h2".to_owned())
        );
    }
}
