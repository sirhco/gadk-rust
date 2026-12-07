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

//! A sequential agent: runs its sub-agents once each, in the order they are listed.

use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use gadk_agent::{
    Agent, AgentConfig, AgentError, AgentState, AgentType, Context, ContextDelta, EventStream,
    InvocationContext, LiveAgent, LiveRequest, LiveSession, Tool, ToolError,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agents::graph_resume::graph_resume_indexes;
use crate::llm::live::session::{eof, is_end_of_input};
use crate::llm::state::reveal;
use crate::runner::wrap;
use crate::tool::{FunctionTool, FunctionToolConfig};

/// The configuration of a sequential agent.
#[derive(Clone, Default)]
pub struct SequentialAgentConfig {
    /// Basic agent setup; `run` must be `None`.
    pub agent: AgentConfig,
}

/// An agent that runs its sub-agents once, in the order they are listed. Use it when execution
/// must happen in a fixed, strict order.
pub fn new(cfg: SequentialAgentConfig) -> Result<Arc<dyn Agent>, AgentError> {
    if cfg.agent.run.is_some() {
        return Err(AgentError::Config(
            "SequentialAgent doesn't allow custom Run implementations".into(),
        ));
    }
    let mut agent_cfg = cfg.agent.clone();
    agent_cfg.run = Some(Arc::new(run));
    gadk_agent::new_with_state(
        agent_cfg,
        AgentState {
            agent_type: AgentType::SequentialAgent,
            config: Some(Arc::new(cfg)),
            on_before_agent_callback_event: None,
            // The returned agent supports live runs.
            live: Some(Arc::new(SequentialLive)),
        },
    )
    .map_err(|e| AgentError::Config(format!("failed to create base agent: {e}")))
}

/// Runs the sub-agents in order.
fn run(ctx: InvocationContext) -> EventStream {
    Box::pin(async_stream::stream! {
        let mut subs: Vec<Arc<dyn Agent>> = ctx.agent().sub_agents().to_vec();
        // Resuming a nested graph workflow starts from the sub-agent holding the lowest-indexed
        // caller.
        if let Some(&first) = graph_resume_indexes(&ctx).as_ref().and_then(|ix| ix.first()) {
            subs.drain(..first);
        }
        for sub in subs {
            let mut s = sub.run(ctx.clone());
            while let Some(item) = s.next().await {
                // A failed sub-agent ends the sequence, as in adk-python: later sub-agents would
                // run without the output they depend on.
                let failed = item.is_err();
                yield item;
                if failed {
                    return;
                }
            }
        }
    })
}

/// Name of the `task_completed` tool.
const TASK_COMPLETED_NAME: &str = "task_completed";
/// Description of the `task_completed` tool.
const TASK_COMPLETED_DESCRIPTION: &str =
    "Signals that the agent has successfully completed the user's question or task.";
/// Instruction suffix appended once to each LLM agent the `task_completed` tool is injected into.
pub(crate) const TASK_COMPLETED_INSTRUCTION_SUFFIX: &str = "\nIf you finished the user's request according to its description, call the task_completed function to exit so the next agents can take over. When calling this function, do not generate any text other than the function call.";

// The arguments of `task_completed`. Live models call it with arguments (for example
// `{"result": "…"}`); they are accepted and ignored: the declared input schema is a bare object
// schema (see `task_completed_tool`) and serde skips unknown fields. A plain comment: a doc
// comment would become the inferred schema's `description`.
#[derive(Deserialize, JsonSchema)]
struct TaskCompletedArgs {}

// The result of `task_completed`: `{"result": "<text>"}`.
#[derive(Serialize, JsonSchema)]
struct TaskCompletedResults {
    result: String,
}

/// Builds the `task_completed` function tool, which the model calls to hand over to the next
/// sub-agent. Its input schema is `{"type": "object"}`, so any arguments are accepted (and
/// ignored).
pub(crate) fn task_completed_tool() -> Result<Arc<dyn Tool>, ToolError> {
    FunctionTool::new(
        FunctionToolConfig {
            input_schema: Some(serde_json::json!({"type": "object"})),
            ..FunctionToolConfig::new(TASK_COMPLETED_NAME, TASK_COMPLETED_DESCRIPTION)
        },
        |_ctx: Context, _args: TaskCompletedArgs| async move {
            Ok::<_, ToolError>(TaskCompletedResults {
                result: "Task completion signaled.".into(),
            })
        },
    )
}

/// Each LLM agent gets the tool and the suffix exactly once, through its `live_injection` latch
/// (a caller-provided `task_completed` is left untouched); live-capable composites with children
/// are recursed into; anything else is left alone. `visited` is keyed by the agent's `Arc`
/// address.
fn inject_sub_agents(
    agents: &[Arc<dyn Agent>],
    tool: &Arc<dyn Tool>,
    visited: &mut HashSet<usize>,
) {
    for sub in agents {
        if !visited.insert(Arc::as_ptr(sub).cast::<()>() as usize) {
            continue;
        }
        if let Some(state) = reveal(&**sub) {
            // Live callers must observe the completed injection before using the shared tool
            // list and instruction: do_once blocks concurrent callers until it finishes.
            state.live_injection.do_once(|| {
                let has_completion_tool = state
                    .tools
                    .read()
                    .iter()
                    .any(|t| t.name() == TASK_COMPLETED_NAME);
                if has_completion_tool {
                    return;
                }
                state.tools.write().push(Arc::clone(tool));
                state
                    .instruction_suffix
                    .write()
                    .push_str(TASK_COMPLETED_INSTRUCTION_SUFFIX);
            });
        } else if sub.as_live().is_some() && !sub.sub_agents().is_empty() {
            inject_sub_agents(sub.sub_agents(), tool, visited);
        }
    }
}

/// Where a sequential live run is.
enum SeqState {
    /// No sub-agent session is active yet; a `send` waits for the first one.
    Starting,
    /// `sess` takes the sends; `generation` numbers the sub-sessions activated so far (from 1).
    Active {
        sess: Arc<dyn LiveSession>,
        generation: u64,
    },
    /// The previous sub-session ended normally and the next one is not active yet.
    Between,
    /// No sub-agent will start any more (the last one ended, one failed, the session was
    /// closed, or the event stream was dropped).
    Finished,
}

/// The mutable part of a [`SequentialLiveSession`].
struct SeqInner {
    state: SeqState,
    closed: bool,
    /// Sub-sessions activated so far.
    generations: u64,
}

/// The live session of a sequential agent: forwards `send` to the active sub-agent's session.
///
/// A send that arrives before the first sub-agent's session is active, or while one sub-agent
/// hands over to the next (the previous sub-session ended, or refused the request with the
/// end-of-input `EOF` error because it stopped taking input, as it does once `task_completed` is
/// handled), waits for the next sub-session and is delivered to it once; any other refusal from a
/// sub-session is returned at once. It fails when no next sub-agent will start: the last one
/// ended, one failed, the session was closed, or the event stream was dropped (even if it was
/// never polled). Sub-agents start, and hand-overs happen, only while the event stream is polled.
///
/// `close()` stops the sequence: it closes the active sub-session and no later sub-agent starts,
/// so the event stream ends once the active sub-agent's stream ends. After `close()`, `send`
/// fails with "session is closed".
pub(crate) struct SequentialLiveSession {
    inner: parking_lot::Mutex<SeqInner>,
    /// Bumped after every change of `inner`; a waiting `send` looks again when it moves.
    changed: tokio::sync::watch::Sender<u64>,
}

impl Default for SequentialLiveSession {
    fn default() -> Self {
        Self {
            inner: parking_lot::Mutex::new(SeqInner {
                state: SeqState::Starting,
                closed: false,
                generations: 0,
            }),
            changed: tokio::sync::watch::channel(0).0,
        }
    }
}

/// The end-of-run error of a sequential live session: the shared end-of-input error.
fn ended() -> AgentError {
    eof()
}

/// What `send` does next, decided under the lock.
enum Next {
    Forward(Arc<dyn LiveSession>, u64),
    Wait,
    Fail(AgentError),
}

/// What `send` does after the sub-session refused the request.
enum Retry {
    To(Arc<dyn LiveSession>),
    Wait,
    /// `close()` ran.
    Closed,
    GiveUp,
}

impl SequentialLiveSession {
    /// Applies `f` under the lock, then wakes every waiting `send`.
    fn update(&self, f: impl FnOnce(&mut SeqInner)) {
        {
            let mut g = self.inner.lock();
            f(&mut g);
        }
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Records the sub-agent session that `send` forwards to. `false` (and the run finished)
    /// when `close()` already ran: the caller closes `sess` and stops.
    fn set_active(&self, sess: Arc<dyn LiveSession>) -> bool {
        let mut activated = false;
        self.update(|g| {
            if g.closed {
                g.state = SeqState::Finished;
            } else {
                g.generations += 1;
                g.state = SeqState::Active {
                    sess,
                    generation: g.generations,
                };
                activated = true;
            }
        });
        activated
    }

    /// The active sub-agent's stream ended and another sub-agent follows: `Finished` when
    /// `close()` ran (no later sub-agent starts), otherwise `Between`. One update under the lock,
    /// so `close()` cannot run between the check and the change.
    fn end_active(&self) {
        self.update(|g| {
            g.state = if g.closed {
                SeqState::Finished
            } else {
                SeqState::Between
            };
        });
    }

    /// No sub-agent will start any more.
    fn finish(&self) {
        self.update(|g| g.state = SeqState::Finished);
    }

    /// Whether `close()` ran.
    fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }
}

#[async_trait]
impl LiveSession for SequentialLiveSession {
    /// Forwards the request to the active sub-session, waiting through a hand-over (see
    /// [`SequentialLiveSession`]). A request the sub-session accepted is never forwarded again.
    /// The lock is never held across an await.
    async fn send(&self, req: LiveRequest) -> Result<(), AgentError> {
        // Subscribed before the first look, so a change between a look and the wait is seen.
        let mut changes = self.changed.subscribe();
        let (sess, generation) = loop {
            let next = {
                let g = self.inner.lock();
                if g.closed {
                    Next::Fail(AgentError::other("session is closed"))
                } else {
                    match &g.state {
                        SeqState::Active { sess, generation } => {
                            Next::Forward(Arc::clone(sess), *generation)
                        }
                        SeqState::Starting | SeqState::Between => Next::Wait,
                        SeqState::Finished => Next::Fail(ended()),
                    }
                }
            };
            match next {
                Next::Forward(sess, generation) => break (sess, generation),
                Next::Wait => {
                    // Cannot fail: `self.changed` (the sender) lives as long as `&self`.
                    if changes.changed().await.is_err() {
                        return Err(ended());
                    }
                }
                Next::Fail(e) => return Err(e),
            }
        };
        let err = match sess.send(req.clone()).await {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        // Any other refusal (a failed sub-session's "live session failed: …", a cancellation,
        // "session is closed") is the answer.
        if !is_end_of_input(&err) {
            return Err(err);
        }
        // The sub-session stopped taking input: hand the request once to the next sub-session,
        // if one starts; otherwise report the refusal.
        loop {
            let retry = {
                let g = self.inner.lock();
                match &g.state {
                    SeqState::Active {
                        sess,
                        generation: newer,
                    } if !g.closed && *newer > generation => Retry::To(Arc::clone(sess)),
                    SeqState::Active { .. } | SeqState::Between if !g.closed => Retry::Wait,
                    _ if g.closed => Retry::Closed,
                    _ => Retry::GiveUp,
                }
            };
            match retry {
                Retry::To(next) => return next.send(req).await,
                Retry::Wait => {
                    // Cannot fail: `self.changed` (the sender) lives as long as `&self`.
                    if changes.changed().await.is_err() {
                        return Err(err);
                    }
                }
                Retry::Closed => return Err(AgentError::other("session is closed")),
                Retry::GiveUp => return Err(err),
            }
        }
    }

    /// Marks the session closed (no later sub-agent starts) and closes the active sub-session.
    async fn close(&self) -> Result<(), AgentError> {
        let mut active = None;
        self.update(|g| {
            g.closed = true;
            if let SeqState::Active { sess, .. } = &g.state {
                active = Some(Arc::clone(sess));
            }
        });
        match active {
            Some(s) => s.close().await,
            None => Ok(()),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Finishes the run when the sequential stream ends or is dropped, so a waiting `send` learns
/// that no sub-agent will start. Created when `run_live` returns, so dropping a stream that was
/// never polled finishes the run too.
struct FinishOnEnd(Arc<SequentialLiveSession>);

impl Drop for FinishOnEnd {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// Closes a sub-session: inline through [`CloseOnDrop::close`], or, when the consumer drops the
/// stream mid-sub-agent, from a spawned task.
struct CloseOnDrop(Option<Arc<dyn LiveSession>>);

impl CloseOnDrop {
    async fn close(mut self) {
        if let Some(s) = self.0.take()
            && let Err(e) = s.close().await
        {
            tracing::warn!("error closing sub-session: {e}");
        }
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let Some(s) = self.0.take() else {
            return;
        };
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async move {
                if let Err(e) = s.close().await {
                    tracing::warn!("error closing sub-session: {e}");
                }
            });
        }
    }
}

/// The live entry point of a sequential agent, installed as `AgentState.live` by [`new`].
/// Stateless: it reads the sub-agents from `ctx.agent()`.
pub(crate) struct SequentialLive;

#[async_trait]
impl LiveAgent for SequentialLive {
    /// Runs the sub-agents' live sessions in turn.
    ///
    /// Before any sub-agent runs, every LLM sub-agent (recursing into live-capable composites
    /// with children) is given the `task_completed` tool and an instruction suffix telling the
    /// model to call it. This injection is permanent: it changes that agent's later non-live runs
    /// too, and it happens at most once per agent (a panicking injection is retried by the next
    /// caller).
    ///
    /// The returned stream runs each sub-agent's live session in turn; the returned session
    /// forwards `send` to the active one, waits through a hand-over, and stops the sequence on
    /// `close()` (see [`SequentialLiveSession`]). A sub-agent that is not live-capable ends the
    /// stream with `sub-agent <name> does not support Live Run` when its turn comes, after the
    /// earlier sub-agents have run (the check is lazy, per sub-agent). A sub-agent's error is
    /// forwarded and ends the sequence, closing that sub-agent's live session, as in Run.
    async fn run_live(
        &self,
        ctx: InvocationContext,
    ) -> Result<(Arc<dyn LiveSession>, EventStream), AgentError> {
        let sub_agents: Vec<Arc<dyn Agent>> = ctx.agent().sub_agents().to_vec();
        if sub_agents.is_empty() {
            return Err(AgentError::other("sequential agent has no sub-agents"));
        }
        let tool =
            task_completed_tool().map_err(|e| wrap("failed to create task_completed tool", e))?;
        inject_sub_agents(&sub_agents, &tool, &mut HashSet::new());

        let seq_sess = Arc::new(SequentialLiveSession::default());
        let finish = FinishOnEnd(Arc::clone(&seq_sess));
        let stream = sequential_live_stream(ctx, sub_agents, Arc::clone(&seq_sess), finish);
        Ok((seq_sess, stream))
    }
}

/// The event stream of a sequential live run: runs each sub-agent's live session in turn, records
/// it as the active one, and moves the session's state along (between sub-agents, finished).
fn sequential_live_stream(
    ctx: InvocationContext,
    sub_agents: Vec<Arc<dyn Agent>>,
    seq_sess: Arc<SequentialLiveSession>,
    finish: FinishOnEnd,
) -> EventStream {
    Box::pin(async_stream::stream! {
        // However the stream ends (finished, failed, closed or dropped, even before its first
        // poll: `finish` is moved into the stream), the run is finished.
        let _finish = finish;
        let count = sub_agents.len();
        for (i, sub) in sub_agents.into_iter().enumerate() {
            // After close() no further sub-agent starts.
            if seq_sess.is_closed() {
                return;
            }
            let Some(live) = sub.as_live() else {
                seq_sess.finish();
                yield Err(AgentError::other(format!(
                    "sub-agent {} does not support Live Run",
                    sub.name()
                )));
                return;
            };
            let sub_ctx = ctx.with_delta(ContextDelta {
                agent: Some(Arc::clone(&sub)),
                ..Default::default()
            });
            let (sub_sess, mut inner) = match live.run_live(sub_ctx).await {
                Ok(v) => v,
                Err(e) => {
                    seq_sess.finish();
                    yield Err(wrap(format!("sub-agent {} live run failed", sub.name()), e));
                    return;
                }
            };
            // Dropping the stream here closes the sub-session from a spawned task.
            let guard = CloseOnDrop(Some(Arc::clone(&sub_sess)));
            if !seq_sess.set_active(sub_sess) {
                // close() ran while this sub-agent was starting: close it and stop.
                guard.close().await;
                return;
            }
            while let Some(item) = inner.next().await {
                if item.is_err() {
                    // A failed sub-agent ends the sequence, as in Run: its live session is closed
                    // and no later sub-agent starts. Finished before the error is yielded, so a
                    // send waiting for a hand-over fails now.
                    seq_sess.finish();
                    yield item;
                    guard.close().await;
                    return;
                }
                yield item;
            }
            if i + 1 == count {
                seq_sess.finish();
            } else {
                seq_sess.end_active();
            }
            guard.close().await;
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use gadk_agent::{LiveRunConfig, RunConfig, StreamingMode};
    use gadk_genai::Content;
    use gadk_model::Llm;
    use gadk_session::Event;
    use serde_json::{Value, json};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::llm::{LlmAgentConfig, agent as llm_agent};
    use crate::testutil::live::{ScriptedLiveLlm, go_live_test_llm, tool_call};

    /// Live models call `task_completed` with arguments (for example `{"result": "…"}`); any
    /// object is accepted and ignored.
    #[tokio::test]
    async fn task_completed_accepts_and_ignores_any_arguments() {
        let tool = task_completed_tool().unwrap();
        let runnable = tool.as_runnable().expect("task_completed is runnable");
        for args in [json!({"result": "x"}), json!({})] {
            let got = runnable
                .run(Context::builder().build(), args.clone())
                .await
                .unwrap_or_else(|e| panic!("task_completed({args}) failed: {e}"));
            assert_eq!(
                Value::Object(got),
                json!({"result": "Task completion signaled."}),
                "args {args}"
            );
        }
    }

    /// The declared schema is an object schema that does not forbid properties.
    #[test]
    fn task_completed_declares_an_object_schema_that_allows_properties() {
        let decl = task_completed_tool()
            .unwrap()
            .declaration()
            .expect("a declaration");
        let schema = decl
            .parameters_json_schema
            .expect("a parameters JSON schema");
        assert_eq!(schema, json!({"type": "object"}));
    }

    const WAIT: Duration = Duration::from_secs(10);

    fn text(t: &str) -> LiveRequest {
        LiveRequest {
            content: Some(Content::from_text(t, "user")),
            ..Default::default()
        }
    }

    /// A sub-agent's live session: records what it is sent until it ends (its stream ended or it
    /// was closed), then refuses with `EOF`, as an ended live flow session does.
    struct FakeSub {
        ended: CancellationToken,
        got: parking_lot::Mutex<Vec<String>>,
        closed: AtomicBool,
        /// When set, `close` ends the sub-session and then waits until this token is cancelled.
        close_gate: parking_lot::Mutex<Option<CancellationToken>>,
    }

    impl FakeSub {
        fn new() -> Arc<FakeSub> {
            Arc::new(FakeSub {
                ended: CancellationToken::new(),
                got: parking_lot::Mutex::new(Vec::new()),
                closed: AtomicBool::new(false),
                close_gate: parking_lot::Mutex::new(None),
            })
        }
        fn got(&self) -> Vec<String> {
            self.got.lock().clone()
        }
        fn closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl LiveSession for FakeSub {
        async fn send(&self, req: LiveRequest) -> Result<(), AgentError> {
            if self.ended.is_cancelled() {
                return Err(eof());
            }
            let t = req
                .content
                .map(|c| c.parts[0].text.clone())
                .unwrap_or_default();
            self.got.lock().push(t);
            Ok(())
        }
        async fn close(&self) -> Result<(), AgentError> {
            self.closed.store(true, Ordering::SeqCst);
            self.ended.cancel();
            let gate = self.close_gate.lock().clone();
            if let Some(gate) = gate {
                gate.cancelled().await;
            }
            Ok(())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// The live half of a fake sub-agent. `run_live` counts the start, signals `entered`, waits
    /// for `gate` when `gated`, fails when `fails_to_start`, and otherwise returns `sub` with a
    /// stream that yields one event authored by `name` and ends once `sub` ends.
    struct FakeLive {
        name: &'static str,
        sub: Arc<FakeSub>,
        starts: AtomicUsize,
        entered: Notify,
        gated: bool,
        gate: Notify,
        fails_to_start: AtomicBool,
    }

    #[async_trait]
    impl LiveAgent for FakeLive {
        async fn run_live(
            &self,
            ctx: InvocationContext,
        ) -> Result<(Arc<dyn LiveSession>, EventStream), AgentError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            if self.gated {
                self.gate.notified().await;
            }
            if self.fails_to_start.load(Ordering::SeqCst) {
                return Err(AgentError::other("start failed"));
            }
            let mut ev = Event::new(ctx.platform(), ctx.invocation_id());
            ev.author = self.name.to_owned();
            let ended = self.sub.ended.clone();
            let stream: EventStream = Box::pin(async_stream::stream! {
                yield Ok(ev);
                ended.cancelled().await;
            });
            Ok((self.sub.clone() as Arc<dyn LiveSession>, stream))
        }
    }

    fn fake_agent(name: &'static str, gated: bool) -> (Arc<dyn Agent>, Arc<FakeLive>) {
        let live = Arc::new(FakeLive {
            name,
            sub: FakeSub::new(),
            starts: AtomicUsize::new(0),
            entered: Notify::new(),
            gated,
            gate: Notify::new(),
            fails_to_start: AtomicBool::new(false),
        });
        let agent = gadk_agent::new_with_state(
            AgentConfig {
                name: name.into(),
                ..Default::default()
            },
            AgentState {
                agent_type: AgentType::CustomAgent,
                config: None,
                on_before_agent_callback_event: None,
                live: Some(live.clone() as Arc<dyn LiveAgent>),
            },
        )
        .unwrap();
        (agent, live)
    }

    fn seq_named(name: &str, subs: Vec<Arc<dyn Agent>>) -> Arc<dyn Agent> {
        new(SequentialAgentConfig {
            agent: AgentConfig {
                name: name.into(),
                sub_agents: subs,
                ..Default::default()
            },
        })
        .unwrap()
    }

    fn seq_of(subs: Vec<Arc<dyn Agent>>) -> Arc<dyn Agent> {
        seq_named("seq", subs)
    }

    async fn start(seq: &Arc<dyn Agent>) -> (Arc<dyn LiveSession>, EventStream) {
        let ctx = InvocationContext::builder()
            .agent(seq.clone())
            .invocation_id("inv")
            .build_invocation();
        seq.as_live().unwrap().run_live(ctx).await.unwrap()
    }

    /// Polls `events` on its own task until it ends; returns each item as the author, or
    /// `error: <text>`.
    fn drain(mut events: EventStream) -> tokio::task::JoinHandle<Vec<String>> {
        tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(item) = events.next().await {
                seen.push(match item {
                    Ok(ev) => ev.author,
                    Err(e) => format!("error: {e}"),
                });
            }
            seen
        })
    }

    async fn first_author(events: &mut EventStream) -> String {
        tokio::time::timeout(WAIT, events.next())
            .await
            .expect("no first event")
            .expect("the stream ended before the first event")
            .unwrap()
            .author
    }

    /// R4: close() during the first sub-agent ends the stream once that sub-agent's stream
    /// ends; the second never starts.
    #[tokio::test(start_paused = true)]
    async fn close_during_the_first_sub_agent_stops_the_sequence() {
        let (a1, l1) = fake_agent("first", false);
        let (a2, l2) = fake_agent("second", false);
        let seq = seq_of(vec![a1, a2]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "first");
        sess.close().await.unwrap();
        let rest = tokio::time::timeout(WAIT, drain(events))
            .await
            .expect("the sequential stream did not end after close")
            .unwrap();
        assert!(rest.is_empty(), "events after close: {rest:?}");
        assert!(l1.sub.closed(), "the active sub-session was not closed");
        assert_eq!(
            l2.starts.load(Ordering::SeqCst),
            0,
            "the second sub-agent started after close"
        );
        let err = sess.send(text("late")).await.unwrap_err();
        assert_eq!(err.to_string(), "session is closed");
    }

    /// The state of the sequential session behind `sess`.
    fn seq_state(sess: &Arc<dyn LiveSession>) -> &'static str {
        let seq = sess
            .as_any()
            .downcast_ref::<SequentialLiveSession>()
            .expect("a sequential live session");
        match seq.inner.lock().state {
            SeqState::Starting => "starting",
            SeqState::Active { .. } => "active",
            SeqState::Between => "between",
            SeqState::Finished => "finished",
        }
    }

    /// R3: when close() ends the active (not last) sub-agent, the run moves straight to
    /// Finished, in one locked update, while the sub-session's close is still running.
    #[tokio::test(start_paused = true)]
    async fn close_during_a_sub_agent_finishes_before_its_close_returns() {
        let (a1, l1) = fake_agent("first", false);
        let (a2, l2) = fake_agent("second", false);
        let gate = CancellationToken::new();
        *l1.sub.close_gate.lock() = Some(gate.clone());
        let seq = seq_of(vec![a1, a2]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "first");
        let drained = drain(events);
        let closer = Arc::clone(&sess);
        let closing = tokio::spawn(async move { closer.close().await });
        tokio::time::timeout(WAIT, async {
            while seq_state(&sess) == "active" {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the first sub-agent's stream never ended");
        assert_eq!(seq_state(&sess), "finished");
        gate.cancel();
        closing.await.unwrap().unwrap();
        let rest = tokio::time::timeout(WAIT, drained)
            .await
            .expect("the sequential stream did not end")
            .unwrap();
        assert!(rest.is_empty(), "events after close: {rest:?}");
        assert_eq!(l2.starts.load(Ordering::SeqCst), 0);
        let err = sess.send(text("late")).await.unwrap_err();
        assert_eq!(err.to_string(), "session is closed");
    }

    /// R4: close() racing the start of the next sub-agent closes that sub-session and ends the
    /// stream.
    #[tokio::test(start_paused = true)]
    async fn close_while_the_next_sub_agent_starts_closes_it_and_ends() {
        let (a1, l1) = fake_agent("first", false);
        let (a2, l2) = fake_agent("second", true);
        let seq = seq_of(vec![a1, a2]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "first");
        l1.sub.ended.cancel(); // the first sub-agent ends normally
        let drained = drain(events);
        tokio::time::timeout(WAIT, l2.entered.notified())
            .await
            .expect("the second sub-agent never started");
        sess.close().await.unwrap();
        l2.gate.notify_one();
        let rest = tokio::time::timeout(WAIT, drained)
            .await
            .expect("the sequential stream did not end")
            .unwrap();
        assert!(rest.is_empty(), "events after close: {rest:?}");
        assert!(l2.sub.closed(), "the second sub-session was not closed");
    }

    /// R5: a send after sub-agent 1 ended and before sub-agent 2 is active reaches sub-agent 2
    /// exactly once.
    #[tokio::test(start_paused = true)]
    async fn a_send_between_sub_agents_reaches_the_next_one_once() {
        let (a1, l1) = fake_agent("first", false);
        let (a2, l2) = fake_agent("second", true);
        let seq = seq_of(vec![a1, a2]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "first");
        l1.sub.ended.cancel();
        let drained = drain(events);
        tokio::time::timeout(WAIT, l2.entered.notified())
            .await
            .expect("the second sub-agent never started");
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("hello")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the send did not wait for the next sub-agent"
        );
        l2.gate.notify_one();
        tokio::time::timeout(WAIT, send)
            .await
            .expect("the send never reached the next sub-agent")
            .unwrap()
            .unwrap();
        assert_eq!(l2.sub.got(), vec!["hello".to_string()]);
        assert!(l1.sub.got().is_empty());
        sess.close().await.unwrap();
        let seen = tokio::time::timeout(WAIT, drained).await.unwrap().unwrap();
        assert_eq!(seen, vec!["second".to_string()]);
    }

    /// R5: a send refused by a sub-session that stopped taking input, before the sequence moved
    /// on, is delivered once to the next sub-agent.
    #[tokio::test(start_paused = true)]
    async fn a_send_refused_by_an_ended_sub_agent_is_retried_on_the_next_one() {
        let (a1, l1) = fake_agent("first", false);
        let (a2, l2) = fake_agent("second", false);
        let seq = seq_of(vec![a1, a2]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "first");
        // Sub-agent 1 stops taking input; nobody polls the stream yet.
        l1.sub.ended.cancel();
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("hello")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the refused send did not wait for the hand-over"
        );
        let drained = drain(events);
        tokio::time::timeout(WAIT, send)
            .await
            .expect("the send never reached the next sub-agent")
            .unwrap()
            .unwrap();
        assert_eq!(l2.sub.got(), vec!["hello".to_string()]);
        assert!(l1.sub.got().is_empty());
        sess.close().await.unwrap();
        tokio::time::timeout(WAIT, drained).await.unwrap().unwrap();
    }

    /// Waits (up to 10 s) until `cond` holds.
    async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        for _ in 0..2000 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting until {what}");
    }

    fn sent_count(llm: &ScriptedLiveLlm, t: &str) -> usize {
        llm.sent_contents()
            .iter()
            .flat_map(|c| c.parts.iter())
            .filter(|p| p.text == t)
            .count()
    }

    /// R5: a send in the task_completed grace window reaches sub-agent 2 exactly once and never
    /// sub-agent 1 (real live flows over scripted models).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_send_in_the_task_completed_grace_window_reaches_the_next_sub_agent_once() {
        let llm1 = go_live_test_llm(vec![tool_call(&[("call_1", "task_completed")])]);
        let llm2 = go_live_test_llm(Vec::new());
        let first = llm_agent::new(LlmAgentConfig {
            name: "first".into(),
            model: Some(llm1.clone() as Arc<dyn Llm>),
            ..Default::default()
        })
        .unwrap();
        let second = llm_agent::new(LlmAgentConfig {
            name: "second".into(),
            model: Some(llm2.clone() as Arc<dyn Llm>),
            ..Default::default()
        })
        .unwrap();
        let seq = seq_of(vec![first, second]);
        let ctx = InvocationContext::builder()
            .agent(seq.clone())
            .run_config(RunConfig {
                streaming_mode: StreamingMode::Bidi,
                live: Some(LiveRunConfig::default()),
                ..Default::default()
            })
            .build_invocation();
        let (sess, mut events) = seq.as_live().unwrap().run_live(ctx).await.unwrap();
        // Read up to sub-agent 1's task_completed function response: from here it takes no input.
        tokio::time::timeout(WAIT, async {
            loop {
                let ev = events
                    .next()
                    .await
                    .expect("the stream ended before the task_completed response")
                    .unwrap();
                let handed_over = ev.author == "first"
                    && ev.response.content.as_ref().is_some_and(|c| {
                        c.parts.iter().any(|p| {
                            p.function_response
                                .as_ref()
                                .is_some_and(|fr| fr.name == "task_completed")
                        })
                    });
                if handed_over {
                    return;
                }
            }
        })
        .await
        .expect("no task_completed response");
        let drained = drain(events);
        tokio::time::timeout(WAIT, sess.send(text("hello")))
            .await
            .expect("the send never reached the next sub-agent")
            .unwrap();
        wait_until("sub-agent 2 received the request", || {
            sent_count(&llm2, "hello") > 0
        })
        .await;
        assert_eq!(sent_count(&llm2, "hello"), 1);
        assert_eq!(sent_count(&llm1, "hello"), 0);
        sess.close().await.unwrap();
        tokio::time::timeout(WAIT, drained)
            .await
            .expect("the stream did not end after close")
            .unwrap();
    }

    /// R5: a send after the last sub-agent ended fails promptly.
    #[tokio::test(start_paused = true)]
    async fn a_send_after_the_last_sub_agent_ends_fails_promptly() {
        let (a1, l1) = fake_agent("only", false);
        let seq = seq_of(vec![a1]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "only");
        l1.sub.ended.cancel();
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("late")).await });
        let drained = drain(events);
        let err = tokio::time::timeout(WAIT, send)
            .await
            .expect("the send waited for a sub-agent that will never start")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), "EOF");
        assert!(
            tokio::time::timeout(WAIT, drained)
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );
        let err = tokio::time::timeout(WAIT, sess.send(text("later")))
            .await
            .expect("a send after the run ended waited")
            .unwrap_err();
        assert_eq!(err.to_string(), "EOF");
    }

    /// R5: a send waiting for a hand-over fails when the event stream is dropped.
    #[tokio::test(start_paused = true)]
    async fn a_send_waiting_for_a_hand_over_fails_when_the_stream_is_dropped() {
        let (a1, l1) = fake_agent("first", false);
        let (a2, l2) = fake_agent("second", true); // never released
        let seq = seq_of(vec![a1, a2]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "first");
        l1.sub.ended.cancel();
        let drained = drain(events);
        tokio::time::timeout(WAIT, l2.entered.notified())
            .await
            .expect("the second sub-agent never started");
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("hello")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the send did not wait for the hand-over"
        );
        drained.abort(); // drops the event stream
        let err = tokio::time::timeout(WAIT, send)
            .await
            .expect("the send kept waiting after the stream was dropped")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), "EOF");
        assert!(l2.sub.got().is_empty());
    }

    /// A send while a nested sequential agent has not started its first sub-agent yet waits for
    /// that sub-agent and reaches it exactly once; the next outer sub-agent never receives it.
    #[tokio::test(start_paused = true)]
    async fn a_send_while_a_nested_sequence_is_starting_reaches_its_first_sub_agent_once() {
        let (a, la) = fake_agent("a", true);
        let (c, lc) = fake_agent("c", false);
        let inner = seq_named("inner", vec![a]);
        let outer = seq_named("outer", vec![inner, c]);
        let (sess, events) = start(&outer).await;
        let drained = drain(events);
        // The outer session is Active(inner); the inner one is still Starting (A is gated).
        tokio::time::timeout(WAIT, la.entered.notified())
            .await
            .expect("the inner sequence never started its first sub-agent");
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("hello")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the send did not wait for the inner sequence's first sub-agent"
        );
        la.gate.notify_one();
        tokio::time::timeout(WAIT, send)
            .await
            .expect("the send never reached the inner sequence's first sub-agent")
            .unwrap()
            .unwrap();
        assert_eq!(la.sub.got(), vec!["hello".to_string()]);
        sess.close().await.unwrap();
        tokio::time::timeout(WAIT, drained)
            .await
            .expect("the stream did not end after close")
            .unwrap();
        assert_eq!(lc.starts.load(Ordering::SeqCst), 0, "c started");
        assert!(lc.sub.got().is_empty());
    }

    /// R5: a send before the first sub-agent's session is active waits for it and is delivered
    /// to it once the event stream is polled.
    #[tokio::test(start_paused = true)]
    async fn a_send_before_the_first_sub_agent_starts_is_delivered_to_it() {
        let (a1, l1) = fake_agent("first", false);
        let seq = seq_of(vec![a1]);
        let (sess, events) = start(&seq).await; // not polled: no sub-agent has started
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("early")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the send did not wait for the first sub-agent"
        );
        assert_eq!(l1.starts.load(Ordering::SeqCst), 0);
        let drained = drain(events);
        tokio::time::timeout(WAIT, send)
            .await
            .expect("the send never reached the first sub-agent")
            .unwrap()
            .unwrap();
        assert_eq!(l1.sub.got(), vec!["early".to_string()]);
        sess.close().await.unwrap();
        let seen = tokio::time::timeout(WAIT, drained)
            .await
            .expect("the stream did not end after close")
            .unwrap();
        assert_eq!(seen, vec!["first".to_string()]);
    }

    /// R5: a send waiting for the first sub-agent fails when the event stream is dropped without
    /// ever being polled.
    #[tokio::test(start_paused = true)]
    async fn a_send_waiting_for_the_first_sub_agent_fails_when_the_unpolled_stream_is_dropped() {
        let (a1, l1) = fake_agent("first", false);
        let seq = seq_of(vec![a1]);
        let (sess, events) = start(&seq).await;
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("early")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the send did not wait for the first sub-agent"
        );
        drop(events);
        let err = tokio::time::timeout(WAIT, send)
            .await
            .expect("the send kept waiting after the stream was dropped")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), "EOF");
        assert_eq!(l1.starts.load(Ordering::SeqCst), 0);
        assert!(l1.sub.got().is_empty());
    }

    /// R4/R5: close() releases a send waiting for the first sub-agent, and no sub-agent starts.
    #[tokio::test(start_paused = true)]
    async fn close_releases_a_send_waiting_for_the_first_sub_agent() {
        let (a1, l1) = fake_agent("first", false);
        let seq = seq_of(vec![a1]);
        let (sess, events) = start(&seq).await;
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("early")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the send did not wait for the first sub-agent"
        );
        sess.close().await.unwrap();
        let err = tokio::time::timeout(WAIT, send)
            .await
            .expect("the send kept waiting after close")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), "session is closed");
        let rest = tokio::time::timeout(WAIT, drain(events))
            .await
            .expect("the stream did not end after close")
            .unwrap();
        assert!(rest.is_empty(), "events after close: {rest:?}");
        assert_eq!(
            l1.starts.load(Ordering::SeqCst),
            0,
            "a sub-agent started after close"
        );
        assert!(l1.sub.got().is_empty());
    }

    /// Parks a send in the wait between sub-agents: sub-agent 1 ended, the gated sub-agent 2 is
    /// starting. Returns the session, the send, the stream's drain task and sub-agent 2.
    async fn park_between(
        second_fails: bool,
    ) -> (
        Arc<dyn LiveSession>,
        tokio::task::JoinHandle<Result<(), AgentError>>,
        tokio::task::JoinHandle<Vec<String>>,
        Arc<FakeLive>,
    ) {
        let (a1, l1) = fake_agent("first", false);
        let (a2, l2) = fake_agent("second", true);
        l2.fails_to_start.store(second_fails, Ordering::SeqCst);
        let seq = seq_of(vec![a1, a2]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "first");
        l1.sub.ended.cancel();
        let drained = drain(events);
        tokio::time::timeout(WAIT, l2.entered.notified())
            .await
            .expect("the second sub-agent never started");
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("hello")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the send did not wait between sub-agents"
        );
        (sess, send, drained, l2)
    }

    /// Parks a send in the retry wait: sub-agent 1 stopped taking input and refused it with
    /// `EOF`, and the stream is not polled yet, so the sequence has not moved on. Returns the
    /// session, the send, the undrained stream and sub-agent 2.
    async fn park_in_retry(
        second_fails: bool,
    ) -> (
        Arc<dyn LiveSession>,
        tokio::task::JoinHandle<Result<(), AgentError>>,
        EventStream,
        Arc<FakeLive>,
    ) {
        let (a1, l1) = fake_agent("first", false);
        let (a2, l2) = fake_agent("second", false);
        l2.fails_to_start.store(second_fails, Ordering::SeqCst);
        let seq = seq_of(vec![a1, a2]);
        let (sess, mut events) = start(&seq).await;
        assert_eq!(first_author(&mut events).await, "first");
        l1.sub.ended.cancel();
        let s = sess.clone();
        let send = tokio::spawn(async move { s.send(text("hello")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!send.is_finished(), "the refused send did not wait");
        assert!(l1.sub.got().is_empty());
        (sess, send, events, l2)
    }

    async fn send_error(send: tokio::task::JoinHandle<Result<(), AgentError>>) -> String {
        tokio::time::timeout(WAIT, send)
            .await
            .expect("the send kept waiting")
            .unwrap()
            .unwrap_err()
            .to_string()
    }

    /// R5: a send waiting between sub-agents fails promptly when the next sub-agent fails to
    /// start.
    #[tokio::test(start_paused = true)]
    async fn a_send_waiting_between_sub_agents_fails_when_the_next_one_fails_to_start() {
        let (_sess, send, drained, l2) = park_between(true).await;
        l2.gate.notify_one();
        assert_eq!(send_error(send).await, "EOF");
        let seen = tokio::time::timeout(WAIT, drained).await.unwrap().unwrap();
        assert_eq!(
            seen,
            vec!["error: sub-agent second live run failed: start failed".to_string()]
        );
    }

    /// R5: a send in the retry wait fails promptly when the next sub-agent fails to start.
    #[tokio::test(start_paused = true)]
    async fn a_refused_send_fails_when_the_next_sub_agent_fails_to_start() {
        let (_sess, send, events, l2) = park_in_retry(true).await;
        let drained = drain(events);
        assert_eq!(send_error(send).await, "EOF");
        assert_eq!(l2.starts.load(Ordering::SeqCst), 1);
        assert!(l2.sub.got().is_empty());
        tokio::time::timeout(WAIT, drained).await.unwrap().unwrap();
    }

    /// R4: close() releases a send waiting between sub-agents with "session is closed".
    #[tokio::test(start_paused = true)]
    async fn close_releases_a_send_waiting_between_sub_agents() {
        let (sess, send, drained, l2) = park_between(false).await;
        sess.close().await.unwrap();
        assert_eq!(send_error(send).await, "session is closed");
        l2.gate.notify_one();
        tokio::time::timeout(WAIT, drained)
            .await
            .expect("the stream did not end after close")
            .unwrap();
        assert!(l2.sub.got().is_empty());
    }

    /// R4: close() releases a send in the retry wait with "session is closed".
    #[tokio::test(start_paused = true)]
    async fn close_releases_a_refused_send_waiting_for_the_hand_over() {
        let (sess, send, events, l2) = park_in_retry(false).await;
        sess.close().await.unwrap();
        assert_eq!(send_error(send).await, "session is closed");
        let rest = tokio::time::timeout(WAIT, drain(events))
            .await
            .expect("the stream did not end after close")
            .unwrap();
        assert!(rest.is_empty(), "events after close: {rest:?}");
        assert_eq!(l2.starts.load(Ordering::SeqCst), 0);
        assert!(l2.sub.got().is_empty());
    }
}
