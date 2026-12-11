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

//! The live (bidi) flow, `run_live`. The
//! session task preprocesses the request, connects, and runs the connect/reconnect loop; each
//! connection has a reader task and a sender task feeding one consumer loop.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures::StreamExt;
use gadk_agent::fiber::{self, LIVE_SESSION_CREATOR};
use gadk_agent::{
    AgentError, EventStream, InvocationContext, LiveReconnect, LiveRequest, LiveRunConfig,
    LiveSession, Tool,
};
use gadk_genai::{LiveConnectConfig, SessionResumptionConfig};
use gadk_model::{
    Backend, LiveConnError, LiveConnection, Llm, LlmRequest, LlmResponse, ModelError,
    RealtimeInput, is_gemini_3x_live,
};
use gadk_session::Event;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::llm::flow::{Flow, find_long_running_function_call_ids};
use crate::llm::functions::handle_function_calls_live;
use crate::llm::live::reconnect::{
    LiveReconnectPolicy, live_reconnect_disabled_error, live_reconnect_gave_up_error,
    wait_before_reconnect,
};
use crate::llm::live::session::{InputClosed, LiveSessionImpl};
use crate::tool::utils::function_calls;

/// Error text when the model has no live connection support.
pub(crate) const ERR_MODEL_DOES_NOT_SUPPORT_LIVE: &str = "model does not support live connection";
/// Error text when the run config has no live settings.
pub(crate) const ERR_LIVE_RUN_CONFIG_NOT_FOUND: &str = "live run config not found";
/// The function whose response ends the live flow (injected by SequentialAgent::run_live).
const TASK_COMPLETED: &str = "task_completed";
/// Grace period before ending on task_completed (the session already takes no more input).
const TASK_COMPLETED_GRACE: Duration = Duration::from_millis(100);
/// Upper bound on closing a connection during cleanup (a wedged write cannot stall teardown).
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long before the server's GoAway deadline a planned redial happens at the latest.
const GO_AWAY_MARGIN: Duration = Duration::from_secs(1);

/// What a connection's reader and sender report to the consumer loop (events and errors).
/// `Event` is boxed (clippy::large_enum_variant), as runner/mod.rs `Processed::Event(Box<Event>)` does.
enum ConnMsg {
    /// An event, and how many user turns the sender had taken (`SenderCtl::sent`) when the
    /// reader received its response: the user turns a model turn opened by it answers.
    Event(Box<Event>, u64),
    /// The failure and when it was produced.
    Error(LiveConnError, Instant),
    /// The server's GoAway: the time it says is left, and when it arrived.
    GoAway(Duration, Instant),
}

/// How the consumer loop for one connection ended.
enum Outcome {
    /// The session is over (error reported, closed, cancelled, or task_completed).
    Stop,
    /// A resumable error: dial again.
    Reconnect,
    /// A GoAway-driven redial at a safe point or at the deadline: dial again at once, keeping
    /// the pending function response and the held events for the next connection.
    Planned,
}

/// Why a planned redial happened (the `reason` of the `live session: planned redial` log).
#[derive(Clone, Copy)]
enum PlannedReason {
    /// No model turn open, no user turn or function response waiting for its reply, no pending
    /// function response, no held events, no write in flight.
    SafePoint,
    /// The GoAway deadline passed first.
    Deadline,
}

impl PlannedReason {
    fn as_str(self) -> &'static str {
        match self {
            PlannedReason::SafePoint => "safe_point",
            PlannedReason::Deadline => "deadline",
        }
    }
}

/// How the consumer loop stops a connection's sender for a planned redial, and sees whether it
/// is writing.
#[derive(Clone)]
struct SenderCtl {
    /// Cancelled for a planned redial: the sender takes no further request.
    drain: CancellationToken,
    /// Cancelled once the sender task has ended (a drop guard in the task).
    exited: CancellationToken,
    /// True while the sender writes a request it took.
    writing: Arc<AtomicBool>,
    /// True from the moment the sender takes a content (a user turn or a function response,
    /// which the model answers) until a model turn that answers it completes or is interrupted:
    /// the safe point needs no user turn or function response waiting for its reply. A model
    /// turn answers the user turns taken before its first content (see [`SenderCtl::sent`]) and
    /// the function responses taken while it is open. Realtime input does not raise it. Per
    /// connection: a new connection starts with it lowered, and the deadline still bounds a
    /// planned redial waiting on it.
    awaiting_reply: Arc<AtomicBool>,
    /// How many user turns (contents with no function response part) the sender took on this
    /// connection, counted before `awaiting_reply` is raised. The reader stamps each response
    /// with it the moment `recv` returns (so a lagging consumer does not count a later user turn
    /// as answered); the stamp of a model turn's first content is what that turn answers, and its
    /// end lowers `awaiting_reply` only if no user turn was taken since (a barge-in keeps it
    /// raised for a later model turn).
    sent: Arc<AtomicU64>,
    /// Signalled when a write ends, so a planned redial waiting for it wakes at once.
    idle: Arc<Notify>,
}

impl SenderCtl {
    fn new() -> Self {
        Self {
            drain: CancellationToken::new(),
            exited: CancellationToken::new(),
            writing: Arc::new(AtomicBool::new(false)),
            awaiting_reply: Arc::new(AtomicBool::new(false)),
            sent: Arc::new(AtomicU64::new(0)),
            idle: Arc::new(Notify::new()),
        }
    }

    fn is_writing(&self) -> bool {
        self.writing.load(Ordering::SeqCst)
    }

    fn is_awaiting_reply(&self) -> bool {
        self.awaiting_reply.load(Ordering::SeqCst)
    }

    /// How many user turns the sender has taken on this connection (see [`SenderCtl::sent`]).
    fn user_turns_sent(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }

    /// Ends a model turn that answers the first `answers_upto` user turns: lowers
    /// `awaiting_reply` unless a newer user turn was taken. Store, then re-check, so a user turn
    /// the sender takes during the clear raises it again rather than being lost.
    fn end_model_turn(&self, answers_upto: u64) {
        if self.user_turns_sent() != answers_upto {
            return;
        }
        self.awaiting_reply.store(false, Ordering::SeqCst);
        if self.user_turns_sent() != answers_upto {
            self.awaiting_reply.store(true, Ordering::SeqCst);
        }
    }

    /// Stops the sender after its current write and waits (up to [`CLOSE_TIMEOUT`]) until it
    /// has ended.
    async fn drain_and_wait(&self) {
        self.drain.cancel();
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.exited.cancelled()).await;
    }
}

/// Raises [`SenderCtl::writing`] for one write; lowers it and signals [`SenderCtl::idle`]
/// however the write ends.
struct Writing<'a>(&'a SenderCtl);

impl<'a> Writing<'a> {
    fn start(ctl: &'a SenderCtl) -> Self {
        ctl.writing.store(true, Ordering::SeqCst);
        Self(ctl)
    }
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.writing.store(false, Ordering::SeqCst);
        // notify_one keeps a permit when nobody waits yet, so the wake-up is never lost.
        self.0.idle.notify_one();
    }
}

/// "failed to connect live session: <cause>" for the first dial.
#[derive(Debug)]
struct LiveConnectFailed(ModelError);

impl fmt::Display for LiveConnectFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "failed to connect live session: {}", self.0)
    }
}

impl Error for LiveConnectFailed {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

fn conn_err(err: LiveConnError) -> AgentError {
    AgentError::Other(Box::new(err))
}

/// Closes the session, and once the session task ends no streaming tool outlives
/// the flow. A drop guard rather than trailing code, so it also runs if the task is dropped
/// unfinished (a runtime shutting down). A tool task still running on another worker can
/// register a streaming tool after the drain; `done` is cancelled before the drain so that
/// `start_live_streaming`, which checks it after registering, cancels such a late tool.
/// Equivalent to `LiveSession::close`, which is async only for the trait.
struct Teardown(Arc<LiveSessionImpl>);

impl Drop for Teardown {
    fn drop(&mut self) {
        self.0.done().cancel();
        self.0.cancel_every_streaming_tool();
        self.0.probe().teardowns.fetch_add(1, Ordering::SeqCst);
    }
}

/// Starts the live flow. Returns at once; the work runs on a spawned session task, so this
/// must be called inside a tokio runtime. Dropping the returned stream cancels the session.
pub(crate) fn run_live(
    flow: Arc<Flow>,
    ctx: InvocationContext,
) -> Result<(Arc<dyn LiveSession>, EventStream), AgentError> {
    // The model must be a live-capable model before anything else.
    let Some(model) = flow.model.clone() else {
        return Err(AgentError::other(ERR_MODEL_DOES_NOT_SUPPORT_LIVE));
    };
    let Some(live_cfg) = ctx.run_config().live.clone() else {
        return Err(AgentError::other(ERR_LIVE_RUN_CONFIG_NOT_FOUND));
    };
    // An invalid reconnect policy fails here, before any stream exists or any dial.
    if let Some(policy) = &live_cfg.reconnect
        && let Err(reason) = policy.validate()
    {
        return Err(AgentError::Config(format!(
            "invalid live reconnect policy: {reason}"
        )));
    }

    let sess = LiveSessionImpl::new();
    let guard = sess.probe().task_guard();
    let task_sess = sess.clone();
    // The session work runs on a new task: a fresh fiber
    // started by this spawn site, child of the caller's.
    let task = tokio::spawn(fiber::spawn_child(LIVE_SESSION_CREATOR).scope(async move {
        let _guard = guard;
        // Declared after `_guard`, so it runs first; see `Teardown`.
        let _teardown = Teardown(task_sess.clone());
        session_task(flow, model, ctx, live_cfg, task_sess).await;
    }));
    let stream = sess.event_stream(Some(task));
    let sess: Arc<dyn LiveSession> = sess;
    Ok((sess, stream))
}

/// The session task: preprocesses the request, connects, and runs the connect/reconnect loop.
/// Every terminal error goes through [`LiveSessionImpl::fail`], which closes the input side
/// before the error is pushed, so a caller waiting in `send` is released without polling the
/// event stream.
async fn session_task(
    flow: Arc<Flow>,
    model: Arc<dyn Llm>,
    ctx: InvocationContext,
    live_cfg: LiveRunConfig,
    sess: Arc<LiveSessionImpl>,
) {
    let mut req = LlmRequest {
        model: model.name().to_owned(),
        ..Default::default()
    };
    {
        let mut pre = flow.preprocess(&ctx, &mut req);
        while let Some(item) = pre.next().await {
            match item {
                Err(e) => {
                    sess.fail(e).await;
                    return;
                }
                Ok(ev) => {
                    if !sess.push_event(ev).await {
                        return;
                    }
                }
            }
        }
    }

    // Exactly these fields are copied from the run config.
    let gen_cfg = req.config.clone().unwrap_or_default();
    let mut connect_cfg = LiveConnectConfig {
        response_modalities: live_cfg.response_modalities.clone(),
        speech_config: live_cfg.speech_config.clone(),
        system_instruction: gen_cfg.system_instruction,
        tools: gen_cfg.tools,
        session_resumption: live_cfg.session_resumption.clone(),
        input_audio_transcription: live_cfg.input_audio_transcription.clone(),
        output_audio_transcription: live_cfg.output_audio_transcription.clone(),
        realtime_input_config: live_cfg.realtime_input_config.clone(),
        ..Default::default()
    };
    // Affective dialog and proactivity stay unset for the models
    // `is_gemini_3x_live` matches (affective dialog is not supported on them; proactive audio is
    // always on or not supported). Live Translate is excluded by it and still gets both.
    if !is_gemini_3x_live(model.name()) {
        if live_cfg.enable_affective_dialog {
            connect_cfg.enable_affective_dialog = Some(true);
        }
        connect_cfg.proactivity = live_cfg.proactivity.clone();
    }

    let policy = live_cfg
        .reconnect
        .as_ref()
        .map(LiveReconnectPolicy::from)
        .unwrap_or_default();
    // No policy on the run config keeps reconnects on, with the defaults.
    let reconnect_enabled = live_cfg
        .reconnect
        .as_ref()
        .is_none_or(LiveReconnect::is_enabled);
    let ctx_token = ctx.cancellation_token().clone();
    // reconnect_attempts counts consecutive reconnects since a connection last worked (content,
    // or outliving healthy_uptime) and drives the backoff; short_lived counts only connections
    // that died, or were replaced by a planned redial, inside healthy_uptime and never resets.
    let mut reconnect_attempts = 0usize;
    let mut short_lived = 0usize;
    let mut current_backoff = policy.initial_backoff;
    let mut last_conn_was_brief = false;
    let mut last_err: Option<Box<dyn Error + Send + Sync>> = None;
    // False only for the very first dial: a first-ever connect failure is fatal, a failed redial
    // is charged to the budget.
    let mut is_reconnect = false;
    // A function response awaiting delivery to the model, queued on the
    // session's input channel so the sender task is the connection's only writer (a write
    // from this loop could overtake user input queued there). While one is pending, the
    // events that arrive are held in order; errors are handled at once. A planned redial
    // carries both over to the next connection; a reactive reconnect drops them.
    let mut pending_send: Option<LiveRequest> = None;
    // Each held event keeps the stamp the reader gave it (see `ConnMsg::Event`).
    let mut held: VecDeque<(Box<Event>, u64)> = VecDeque::new();
    // Set by a planned (GoAway) redial: the next dial skips the budget and the backoff once.
    let mut planned_redial = false;

    loop {
        let planned_now = std::mem::take(&mut planned_redial);
        if is_reconnect && !planned_now {
            reconnect_attempts += 1;
            if last_conn_was_brief {
                short_lived += 1;
            }
            if reconnect_attempts > policy.max_attempts {
                // Resumable errors are swallowed while retrying, so without this the caller's
                // stream just goes quiet.
                sess.fail(live_reconnect_gave_up_error(
                    format!(
                        "{} consecutive attempts delivered no content",
                        policy.max_attempts
                    ),
                    last_err.take(),
                ))
                .await;
                return;
            }
            if short_lived > policy.max_total {
                sess.fail(live_reconnect_gave_up_error(
                    format!(
                        "{} short-lived connections in one invocation",
                        policy.max_total
                    ),
                    last_err.take(),
                ))
                .await;
                return;
            }
            let sleep = policy.jittered(current_backoff);
            current_backoff = policy.next_backoff(current_backoff);
            tracing::warn!(
                target: "adk",
                attempt = reconnect_attempts,
                max_attempts = policy.max_attempts,
                short_lived,
                delay = ?sleep,
                cause = %last_err.as_ref().map(ToString::to_string).unwrap_or_default(),
                "live session: reconnect attempt"
            );
            if !wait_before_reconnect(&ctx_token, &sess, sleep).await {
                // Cancellation reports itself; close() is a clean teardown.
                if ctx_token.is_cancelled() {
                    sess.fail(AgentError::Cancelled).await;
                }
                return;
            }
        }

        let handle = ctx.live_session_resumption_handle();
        let with_handle = !handle.is_empty();
        if with_handle {
            let sr = connect_cfg
                .session_resumption
                .get_or_insert_with(SessionResumptionConfig::default);
            sr.handle = handle;
            if model.google_variant() == Some(Backend::VertexAi) {
                sr.transparent = true;
            }
        }
        if let Some(sr) = &connect_cfg.session_resumption {
            tracing::debug!(target: "adk", handle = %sr.handle, "connecting with live session handle");
        }

        // The connection's cancellation token.
        let conn_token = ctx_token.child_token();
        let connected = tokio::select! {
            r = model.connect_live(connect_cfg.clone()) => r,
            _ = sess.done().cancelled() => return,
            _ = ctx_token.cancelled() => {
                sess.fail(AgentError::Cancelled).await;
                return;
            }
        };
        let conn: Arc<dyn LiveConnection> = match connected {
            Ok(c) => Arc::from(c),
            Err(err) => {
                conn_token.cancel();
                tracing::warn!(error = %err, "failed to connect live session");
                if is_reconnect {
                    last_err = Some(Box::new(err));
                    last_conn_was_brief = true;
                    continue;
                }
                sess.fail(AgentError::Other(Box::new(LiveConnectFailed(err))))
                    .await;
                return;
            }
        };
        let connected_at = Instant::now();
        if is_reconnect {
            tracing::info!(
                target: "adk",
                planned = planned_now,
                with_handle,
                "live session: resumed"
            );
        }

        // Send the preprocessed contents as history, if any.
        if !req.contents.is_empty()
            && let Err(e) = conn.send_history(&req.contents).await
        {
            tracing::warn!(target: "adk", error = %e, "failed to send history");
            // Close the connection before reporting.
            conn_token.cancel();
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, conn.close()).await;
            sess.fail(conn_err(e)).await;
            return;
        }

        let (tx, mut rx) = mpsc::channel::<ConnMsg>(1);
        let ctl = SenderCtl::new();
        let mut tasks = JoinSet::new();
        tasks.spawn(reader(
            conn.clone(),
            conn_token.clone(),
            ctl.sent.clone(),
            tx.clone(),
            ctx.clone(),
            sess.clone(),
            live_cfg.save_live_blob,
        ));
        tasks.spawn(sender(
            conn.clone(),
            conn_token.clone(),
            ctl.clone(),
            tx,
            ctx.clone(),
            sess.clone(),
        ));

        // Whether a model turn is open: model content arrived since the last turn_complete or
        // interrupted.
        let mut turn_open = false;
        // How many user turns the sender had taken when the reader received the first response
        // of the open (or last) model turn: that turn answers those, not one taken after it
        // started (a barge-in).
        let mut answers_upto: u64 = 0;
        // The deadline of a planned redial, set by a GoAway.
        let mut planned: Option<Instant> = None;

        let outcome = 'consume: loop {
            if let Some(deadline) = planned {
                // rx.is_empty(): a response the reader already queued is handled first.
                let safe = !turn_open
                    && pending_send.is_none()
                    && held.is_empty()
                    && !ctl.is_writing()
                    && !ctl.is_awaiting_reply()
                    && rx.is_empty();
                let reason = if safe {
                    Some(PlannedReason::SafePoint)
                } else if Instant::now() >= deadline {
                    Some(PlannedReason::Deadline)
                } else {
                    None
                };
                if let Some(reason) = reason {
                    // A server that keeps sending GoAway right after connecting would otherwise
                    // loop forever: a short connection counts toward max_short_lived (but never
                    // toward max_attempts, and a planned redial never backs off).
                    if Instant::now().saturating_duration_since(connected_at)
                        < policy.healthy_uptime
                    {
                        short_lived += 1;
                    }
                    if short_lived > policy.max_total {
                        sess.fail(live_reconnect_gave_up_error(
                            format!(
                                "{} short-lived connections in one invocation",
                                policy.max_total
                            ),
                            None,
                        ))
                        .await;
                        break 'consume Outcome::Stop;
                    }
                    tracing::info!(
                        target: "adk",
                        reason = reason.as_str(),
                        short_lived,
                        "live session: planned redial"
                    );
                    ctl.drain_and_wait().await;
                    break 'consume Outcome::Planned;
                }
            }
            let held_ev = if pending_send.is_none() {
                held.pop_front()
            } else {
                None
            };
            let msg = match held_ev {
                Some((ev, stamp)) => Some(ConnMsg::Event(ev, stamp)),
                None => tokio::select! {
                    queued = queue_pending(&sess, pending_send.clone()) => {
                        if !queued {
                            break 'consume Outcome::Stop;
                        }
                        pending_send = None;
                        continue 'consume;
                    }
                    m = rx.recv() => m,
                    // The deadline and the safe point are checked at the top of the loop.
                    _ = sleep_until_planned(planned) => continue 'consume,
                    _ = ctl.idle.notified(), if planned.is_some() => continue 'consume,
                    _ = sess.done().cancelled() => break 'consume Outcome::Stop,
                    _ = ctx_token.cancelled() => {
                        sess.fail(AgentError::Cancelled).await;
                        break 'consume Outcome::Stop;
                    }
                },
            };
            match msg {
                Some(ConnMsg::Event(ev, stamp)) if pending_send.is_some() => {
                    held.push_back((ev, stamp));
                }
                Some(ConnMsg::Event(ev, stamp)) => {
                    let mut ev = *ev;
                    let has_calls = !function_calls(ev.response.content.as_ref()).is_empty();
                    let mut tools: HashMap<String, Arc<dyn Tool>> = HashMap::new();
                    if has_calls {
                        for t in flow.tools.read().iter() {
                            tools.insert(t.name().to_owned(), t.clone());
                        }
                        ev.long_running_tool_ids = find_long_running_function_call_ids(
                            ev.response.content.as_ref(),
                            &tools,
                        );
                    }
                    let has_content = ev.response.content.is_some();
                    let interrupted = ev.response.interrupted;
                    let turn_complete = ev.response.turn_complete;
                    let call_ev = has_calls.then(|| ev.clone());
                    if turn_complete || interrupted {
                        if !turn_open {
                            // A turn that no earlier content opened (a bare end, or content and
                            // its end in one response) answers every user turn taken before the
                            // reader received it.
                            answers_upto = stamp;
                        }
                        turn_open = false;
                        ctl.end_model_turn(answers_upto);
                    } else if has_content {
                        if !turn_open {
                            answers_upto = stamp;
                        }
                        turn_open = true;
                    }
                    if !sess.push_event(ev).await {
                        break 'consume Outcome::Stop;
                    }
                    // Content proves the connection is serving: the consecutive budget starts
                    // over (short_lived does not).
                    if has_content {
                        reconnect_attempts = 0;
                        current_backoff = policy.initial_backoff;
                    }
                    // flush_caches is snapshot-then-drain, so it must have one caller at a time:
                    // this consumer loop is the only one.
                    if live_cfg.save_live_blob {
                        let flush_model = interrupted || turn_complete;
                        let flush_user = turn_complete;
                        if flush_user || flush_model {
                            match sess
                                .audio()
                                .flush_caches(&ctx, flush_user, flush_model)
                                .await
                            {
                                Err(e) => {
                                    sess.fail(e).await;
                                    break 'consume Outcome::Stop;
                                }
                                Ok(flushed) => {
                                    for fev in flushed {
                                        if !sess.push_event(fev).await {
                                            break 'consume Outcome::Stop;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(call_ev) = call_ev {
                        // Once the session is closed, start no tool: a streaming tool registered
                        // now could miss close()'s cancellation. Every later push would be
                        // refused anyway.
                        if sess.done().is_cancelled() {
                            break 'consume Outcome::Stop;
                        }
                        let live: Arc<dyn LiveSession> = sess.clone();
                        match handle_function_calls_live(&ctx, &flow, &tools, &call_ev, live).await
                        {
                            Err(e) => {
                                sess.fail(e).await;
                                break 'consume Outcome::Stop;
                            }
                            Ok(None) => {}
                            Ok(Some(resp_ev)) => {
                                let content = resp_ev.response.content.clone();
                                let task_completed = content.as_ref().is_some_and(|c| {
                                    c.parts.iter().any(|p| {
                                        p.function_response
                                            .as_ref()
                                            .is_some_and(|fr| fr.name == TASK_COMPLETED)
                                    })
                                });
                                if task_completed {
                                    // The next sub-agent takes the input from here on: closed
                                    // before the response is pushed, so a send made once the
                                    // caller sees it fails with EOF instead of reaching this
                                    // connection during the grace period.
                                    sess.close_input(InputClosed::HandedOver);
                                }
                                if !sess.push_event(resp_ev).await {
                                    break 'consume Outcome::Stop;
                                }
                                if task_completed {
                                    tokio::time::sleep(TASK_COMPLETED_GRACE).await;
                                    break 'consume Outcome::Stop;
                                }
                                // Queue the function response for the sender task, the
                                // connection's only writer.
                                if let Some(c) = content {
                                    pending_send = Some(LiveRequest {
                                        content: Some(c),
                                        realtime_input: None,
                                    });
                                }
                            }
                        }
                    }
                }
                Some(ConnMsg::GoAway(time_left, at)) => {
                    let has_handle = !ctx.live_session_resumption_handle().is_empty();
                    tracing::info!(
                        target: "adk",
                        time_left = ?time_left,
                        has_handle,
                        "live session: go_away received"
                    );
                    // Without a handle (or with reconnects off) the connection is used until it
                    // drops; a later GoAway can only move the deadline earlier.
                    if reconnect_enabled && has_handle {
                        let deadline = at + time_left.saturating_sub(GO_AWAY_MARGIN);
                        planned = Some(planned.map_or(deadline, |d| d.min(deadline)));
                    }
                    // Give the reader a turn to queue a response it already has, so the safe-point
                    // check (rx.is_empty) sees it rather than cutting it off.
                    tokio::task::yield_now().await;
                }
                Some(ConnMsg::Error(err, at)) => {
                    if err.is_resumable() && !reconnect_enabled {
                        tracing::warn!(target: "adk", cause = %err, "live session: reconnect disabled");
                        sess.fail(live_reconnect_disabled_error(err)).await;
                        break 'consume Outcome::Stop;
                    }
                    if err.is_resumable() {
                        tracing::warn!(target: "adk", error = %err, "live connection error, attempting to resume");
                        // Score the connection's life from where the error was produced, not
                        // from here (this loop also runs tools and blocks on the caller).
                        last_conn_was_brief =
                            at.saturating_duration_since(connected_at) < policy.healthy_uptime;
                        if !last_conn_was_brief {
                            // Served as long as a healthy connection: routine cycling spends
                            // neither budget and clears the consecutive one.
                            reconnect_attempts = 0;
                            current_backoff = policy.initial_backoff;
                        }
                        last_err = Some(Box::new(err));
                        break 'consume Outcome::Reconnect;
                    }
                    sess.fail(conn_err(err)).await;
                    break 'consume Outcome::Stop;
                }
                // Both tasks gone without a report: only after the connection was torn down.
                None => break 'consume Outcome::Stop,
            }
        };

        // Cleanup before ending or reconnecting.
        conn_token.cancel();
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, conn.close()).await;
        tasks.shutdown().await;

        match outcome {
            Outcome::Stop => return,
            Outcome::Reconnect => {
                pending_send = None;
                held.clear();
                is_reconnect = true;
            }
            Outcome::Planned => {
                // The new connection counts its user turns from zero, and every held event was
                // received before any of them.
                for (_, stamp) in held.iter_mut() {
                    *stamp = 0;
                }
                planned_redial = true;
                is_reconnect = true;
            }
        }
    }
}

/// Queues `req` on the session's input channel for the sender task;
/// never completes without a request, so a select branch over it stays idle. `false` once the
/// session is done.
async fn queue_pending(sess: &LiveSessionImpl, req: Option<LiveRequest>) -> bool {
    match req {
        Some(req) => sess.queue_input(req).await,
        None => std::future::pending().await,
    }
}

/// Sleeps until the planned-redial deadline; never completes without one, so a select branch
/// over it stays idle.
async fn sleep_until_planned(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Whether `r` carries nothing worth an event,
/// as the response built from the Live API's setupComplete does. adk-python's live flow skips
/// the same responses.
pub(crate) fn is_empty_live_response(r: &LlmResponse) -> bool {
    r.content.is_none()
        && r.error_code.is_empty()
        && !r.interrupted
        && !r.turn_complete
        && r.input_transcription.is_none()
        && r.output_transcription.is_none()
        && r.usage_metadata.is_none()
        && r.session_resumption_handle.is_empty()
        && r.grounding_metadata.is_none()
}

/// Reports `err` to the consumer, stamped now; gives up when the connection is torn down.
async fn report(token: &CancellationToken, tx: &mpsc::Sender<ConnMsg>, err: LiveConnError) {
    let at = Instant::now();
    tokio::select! {
        _ = token.cancelled() => {}
        _ = tx.send(ConnMsg::Error(err, at)) => {}
    }
}

/// The reader task: reads responses from the model connection. Each event carries the value of
/// `sent` (the sender's user-turn count) read the moment its response was received.
async fn reader(
    conn: Arc<dyn LiveConnection>,
    token: CancellationToken,
    sent: Arc<AtomicU64>,
    tx: mpsc::Sender<ConnMsg>,
    ctx: InvocationContext,
    sess: Arc<LiveSessionImpl>,
    save_live_blob: bool,
) {
    let _guard = sess.probe().task_guard();
    loop {
        let res = tokio::select! {
            _ = token.cancelled() => return,
            r = conn.recv() => r,
        };
        let mut resp = match res {
            Ok(Some(r)) => r,
            // The stream ended without a close frame: end of stream.
            Ok(None) => {
                report(&token, &tx, LiveConnError::eof()).await;
                return;
            }
            Err(e) => {
                report(&token, &tx, e).await;
                return;
            }
        };
        // Read before anything else: a user turn the sender takes after this is not answered by
        // a model turn this response opens.
        let user_turns = sent.load(Ordering::SeqCst);
        if !resp.session_resumption_handle.is_empty() {
            tracing::debug!(handle = %resp.session_resumption_handle, "received session resumption handle");
            ctx.set_live_session_resumption_handle(&resp.session_resumption_handle);
        }
        // A GoAway goes to the consumer, which plans the redial; it never reaches an event, and a
        // response that carried only it is empty below. Sent after the handle above is stored,
        // so a handle in the same response counts.
        if let Some(time_left) = resp.go_away.take() {
            let at = Instant::now();
            tokio::select! {
                _ = token.cancelled() => return,
                r = tx.send(ConnMsg::GoAway(time_left, at)) => if r.is_err() { return; },
            }
        }
        if save_live_blob && let Some(content) = &resp.content {
            for part in &content.parts {
                if let Some(blob) = &part.inline_data {
                    sess.audio()
                        .cache_output(ctx.platform(), &blob.data, &blob.mime_type);
                }
            }
        }
        if is_empty_live_response(&resp) {
            continue;
        }
        // Author and response only (no branch).
        let mut ev = Event::new(ctx.platform(), ctx.invocation_id());
        ev.author = ctx.agent().name().to_owned();
        ev.response = resp;
        tokio::select! {
            _ = token.cancelled() => return,
            r = tx.send(ConnMsg::Event(Box::new(ev), user_turns)) => if r.is_err() { return; },
        }
    }
}

/// The sender task: sends requests to the model connection.
///
/// `next_input` acknowledges a request when it takes it, so a caller that abandons its
/// `LiveSession::send` future after the request was queued (for example a streaming tool whose
/// token was cancelled mid-send) still has it delivered by whichever connection's sender takes it,
/// unless the input side closed (a terminal error or the hand-over) or the session was closed
/// first: then it is never taken. A taken request is lost only if its write fails, or if a
/// planned redial's deadline interrupts the write (the old connection is closed after
/// [`CLOSE_TIMEOUT`]); `send` may already have returned `Ok` for it.
///
/// A planned redial cancels `ctl.drain`: an idle sender returns at once without taking a
/// request; a write in progress finishes first (only `token` interrupts it). `ctl.writing` is
/// raised while a taken request is written; `ctl.awaiting_reply` is
/// raised when a content is taken, before its write, after a user turn is counted in `ctl.sent`.
async fn sender(
    conn: Arc<dyn LiveConnection>,
    token: CancellationToken,
    ctl: SenderCtl,
    tx: mpsc::Sender<ConnMsg>,
    ctx: InvocationContext,
    sess: Arc<LiveSessionImpl>,
) {
    let _guard = sess.probe().task_guard();
    let _exited = ctl.exited.clone().drop_guard();
    loop {
        // Biased: once drained, the sender takes no further request.
        let next = tokio::select! {
            biased;
            _ = ctl.drain.cancelled() => return,
            r = sess.next_input(&token) => r,
        };
        let Some(req) = next else {
            return;
        };
        let _writing = Writing::start(&ctl);
        if let Some(content) = req.content {
            // A user turn is counted first, so a model turn that started before it cannot
            // lower the flag for it (a function response belongs to the open turn and is not
            // counted). Raised before the write, so a reply that overtakes the write's return
            // still lowers it.
            if !content.parts.iter().any(|p| p.function_response.is_some()) {
                ctl.sent.fetch_add(1, Ordering::SeqCst);
            }
            ctl.awaiting_reply.store(true, Ordering::SeqCst);
            let sent = tokio::select! {
                _ = token.cancelled() => return,
                r = conn.send_content(content) => r,
            };
            if let Err(e) = sent {
                report(&token, &tx, e).await;
                return;
            }
        }
        if let Some(input) = req.realtime_input {
            // Input audio is always cached.
            if let RealtimeInput::Blob(blob) = &input {
                sess.audio()
                    .cache_input(ctx.platform(), &blob.data, &blob.mime_type);
            }
            let sent = tokio::select! {
                _ = token.cancelled() => return,
                r = conn.send_realtime(input) => r,
            };
            if let Err(e) = sent {
                report(&token, &tx, e).await;
                return;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::any::Any;
    use std::sync::{Mutex, OnceLock};

    use futures::stream::BoxStream;
    use gadk_agent::{Context, StreamingTool, ToolError};
    use serde_json::Value;
    use tokio::sync::oneshot;

    use gadk_genai::Content;

    use super::*;
    use crate::agents::sequential_agent::task_completed_tool;
    use crate::llm::flow::RequestProcessor;
    use crate::llm::live::reconnect::is_live_reconnect_exhausted;
    use crate::llm::live::test_server::{
        DRAIN_TIMEOUT, FakeConn, FakeLiveServer, ScriptedLiveLlm, assert_no_run_live_leak,
        live_config_processor, live_ctx, live_ctx_with, live_flow, probe_of, reconnect_config,
        serve, test_live_reconnect_policy,
    };
    use crate::testutil::live::{go_live_test_llm, tool_call};

    const NEVER_CALL: &str =
        r#"{"toolCall":{"functionCalls":[{"id":"never_1","name":"never_yields","args":{}}]}}"#;

    /// A streaming tool that never yields. Its first `as_streaming` (made by the tool-call task,
    /// right before `start_live_streaming` registers it, with no await in between) reports that
    /// the tool is starting, then blocks its worker until the event stream has been dropped
    /// (`done` cancelled): the tool registers after the session was closed. The session task is
    /// not aborted (Go's goroutine finishes the call), so it is its teardown that must cancel it.
    struct NeverYields {
        dropped: OnceLock<CancellationToken>,
        entered: Mutex<Option<oneshot::Sender<()>>>,
    }

    impl Tool for NeverYields {
        fn name(&self) -> &str {
            "never_yields"
        }
        fn description(&self) -> &str {
            "never yields"
        }
        fn as_streaming(&self) -> Option<&dyn StreamingTool> {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    if self.dropped.get().is_some_and(|d| d.is_cancelled()) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Some(self)
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    impl StreamingTool for NeverYields {
        fn run_stream(
            &self,
            _ctx: Context,
            _args: Value,
        ) -> BoxStream<'static, Result<String, ToolError>> {
            Box::pin(futures::stream::pending())
        }
    }

    /// R9 on the drop path: dropping the event stream while a streaming tool is starting must
    /// not leave the tool's task running, even for a direct `run_live` caller whose invocation is
    /// never cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_the_stream_while_a_streaming_tool_starts_does_not_leak_it() {
        let server = FakeLiveServer::start(serve(|_n: usize, mut conn: FakeConn| async move {
            assert!(conn.write_text(NEVER_CALL).await, "writing toolCall failed");
            conn.block_until_client_closes().await;
        }))
        .await;
        let (entered_tx, mut entered_rx) = oneshot::channel();
        let tool = Arc::new(NeverYields {
            dropped: OnceLock::new(),
            entered: Mutex::new(Some(entered_tx)),
        });
        let flow = Arc::new(Flow {
            model: Some(server.model().await),
            request_processors: vec![live_config_processor as RequestProcessor],
            tools: parking_lot::RwLock::new(vec![tool.clone() as Arc<dyn Tool>]),
            ..Default::default()
        });
        // The invocation is deliberately never cancelled (no `cancel_on_drop` safety net).
        let (ctx, _cancel) = live_ctx();
        let (sess, mut stream) = run_live(flow, ctx).unwrap();
        let probe = probe_of(&sess);
        let done = sess
            .as_any()
            .downcast_ref::<LiveSessionImpl>()
            .unwrap()
            .done()
            .clone();
        tool.dropped.set(done).unwrap();

        // Consume events (pushes are rendezvous) until the tool is starting.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    _ = &mut entered_rx => return,
                    item = stream.next() => assert!(item.is_some(), "stream ended before the tool call"),
                }
            }
        })
        .await
        .expect("the streaming tool never started");
        drop(stream);

        assert_no_run_live_leak(&probe).await;
        assert_eq!(probe.teardowns.load(Ordering::SeqCst), 1);
        assert_eq!(
            sess.as_any()
                .downcast_ref::<LiveSessionImpl>()
                .unwrap()
                .active_streaming_tool_count("never_yields"),
            0,
            "the late registration is cancelled, then unregistered by its task"
        );
    }

    fn text_req(t: &str) -> LiveRequest {
        LiveRequest {
            content: Some(Content::from_text(t, "user")),
            ..Default::default()
        }
    }

    /// The next stream item within the drain timeout (`None` once the stream ended).
    async fn next_item(stream: &mut EventStream) -> Option<Result<Event, AgentError>> {
        tokio::time::timeout(DRAIN_TIMEOUT, stream.next())
            .await
            .expect("the event stream neither yielded nor ended")
    }

    /// R1: a failed first connect releases a send awaited before the stream is polled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_connect_releases_a_waiting_send() {
        let server = FakeLiveServer::start(serve(|_n: usize, _conn: FakeConn| async {})).await;
        let model = server.model().await;
        server.close_listener().await; // the first dial is refused
        let (ctx, _cancel) = live_ctx();
        let (sess, mut stream) = run_live(live_flow(model), ctx).unwrap();

        let err = tokio::time::timeout(DRAIN_TIMEOUT, sess.send(text_req("hello")))
            .await
            .expect("send hung after a failed connect")
            .unwrap_err();
        let text = err.to_string();
        assert!(
            text.starts_with("live session failed: failed to connect live session: "),
            "send error = {text}"
        );
        let streamed = next_item(&mut stream)
            .await
            .expect("the stream ended without the connect error")
            .unwrap_err();
        assert_eq!(text, format!("live session failed: {streamed}"));
        assert!(
            next_item(&mut stream).await.is_none(),
            "the stream did not end"
        );
    }

    /// R1: giving up on reconnects releases a send that waits while the stream is not polled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn giving_up_on_reconnects_releases_a_waiting_send() {
        // Hard close straight after setupComplete on every connection.
        let server = FakeLiveServer::start(serve(|_n: usize, _conn: FakeConn| async {})).await;
        let flow = live_flow(server.model().await);
        let (ctx, _cancel) = live_ctx_with(reconnect_config(test_live_reconnect_policy(4, 20)));
        let (sess, mut stream) = run_live(flow, ctx).unwrap();
        // The last allowed dial (1 + 4 reconnects). Its sender may still take a request (`Ok`);
        // once the budget is spent every send must fail.
        server.wait_for_conns(5).await;
        let err = tokio::time::timeout(DRAIN_TIMEOUT, async {
            loop {
                if let Err(e) = sess.send(text_req("hello")).await {
                    return e;
                }
            }
        })
        .await
        .expect("send hung after the reconnect budget ran out");
        let streamed = next_item(&mut stream)
            .await
            .expect("the stream ended without the give-up error")
            .unwrap_err();
        assert!(
            is_live_reconnect_exhausted(&streamed),
            "stream error = {streamed}"
        );
        assert_eq!(err.to_string(), format!("live session failed: {streamed}"));
        assert!(
            next_item(&mut stream).await.is_none(),
            "the stream did not end"
        );
    }

    /// R1: cancelling the invocation while the flow waits in connect releases a waiting send
    /// with `Cancelled`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelling_during_connect_releases_a_waiting_send() {
        let llm = ScriptedLiveLlm::never_connecting("test-live-model");
        let (ctx, cancel) = live_ctx();
        let (sess, mut stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
        // The session task is parked in the connect wait once the dial was made.
        tokio::time::timeout(DRAIN_TIMEOUT, async {
            while llm.connects() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the flow never dialled");
        let s2 = sess.clone();
        let send = tokio::spawn(async move { s2.send(text_req("hello")).await });
        cancel.cancel();
        let err = tokio::time::timeout(DRAIN_TIMEOUT, send)
            .await
            .expect("send hung after the cancellation")
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, AgentError::Cancelled), "send error = {err}");
        let streamed = next_item(&mut stream)
            .await
            .expect("the stream ended without the cancellation")
            .unwrap_err();
        assert!(
            matches!(streamed, AgentError::Cancelled),
            "stream error = {streamed}"
        );
        assert!(
            next_item(&mut stream).await.is_none(),
            "the stream did not end"
        );
    }

    /// R1: a request queued but not yet taken when a connected session fails is never written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_queued_at_a_terminal_error_is_never_sent() {
        let llm = go_live_test_llm(Vec::new());
        llm.hold_sends();
        let (ctx, _cancel) = live_ctx();
        let (sess, mut stream) = run_live(live_flow(llm.clone() as Arc<dyn Llm>), ctx).unwrap();
        // "first" is taken by the sender task, which then waits inside the held write.
        tokio::time::timeout(DRAIN_TIMEOUT, sess.send(text_req("first")))
            .await
            .expect("the first send was never taken")
            .unwrap();
        // "second" is queued; the busy sender cannot take it.
        let s2 = sess.clone();
        let second = tokio::spawn(async move { s2.send(text_req("second")).await });
        let live = sess
            .as_any()
            .downcast_ref::<LiveSessionImpl>()
            .expect("the live flow's session");
        tokio::time::timeout(DRAIN_TIMEOUT, async {
            while live.queued_inputs() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the second request was never queued");
        assert!(!second.is_finished(), "the second request was taken");
        llm.fail_connections("scripted connection failed");
        let err = tokio::time::timeout(DRAIN_TIMEOUT, second)
            .await
            .expect("the queued send was not released by the failure")
            .unwrap()
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "live session failed: scripted connection failed"
        );
        llm.release_sends();
        let streamed = next_item(&mut stream)
            .await
            .expect("the stream ended without the connection error")
            .unwrap_err();
        assert_eq!(streamed.to_string(), "scripted connection failed");
        assert!(
            next_item(&mut stream).await.is_none(),
            "the stream did not end"
        );
        assert!(
            llm.sent_contents()
                .iter()
                .all(|c| c.parts.iter().all(|p| p.text != "second")),
            "the queued request was sent after the failure: {:?}",
            llm.sent_contents()
        );
    }

    /// R5: once `task_completed` is handled, the session takes no more input: a send in the
    /// grace window fails with `EOF` and never reaches the connection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn task_completed_stops_taking_input_before_the_grace_wait() {
        let llm = go_live_test_llm(vec![tool_call(&[("call_1", TASK_COMPLETED)])]);
        let flow = Arc::new(Flow {
            model: Some(llm.clone() as Arc<dyn Llm>),
            request_processors: vec![live_config_processor as RequestProcessor],
            tools: parking_lot::RwLock::new(vec![task_completed_tool().unwrap()]),
            ..Default::default()
        });
        let (ctx, _cancel) = live_ctx();
        let (sess, mut stream) = run_live(flow, ctx).unwrap();
        // Read up to the task_completed function response.
        loop {
            let ev = next_item(&mut stream)
                .await
                .expect("the stream ended before the task_completed response")
                .unwrap();
            let is_response = ev.response.content.as_ref().is_some_and(|c| {
                c.parts.iter().any(|p| {
                    p.function_response
                        .as_ref()
                        .is_some_and(|fr| fr.name == TASK_COMPLETED)
                })
            });
            if is_response {
                break;
            }
        }
        let err = tokio::time::timeout(Duration::from_secs(5), sess.send(text_req("late")))
            .await
            .expect("send hung in the task_completed grace window")
            .unwrap_err();
        assert_eq!(err.to_string(), "EOF");
        assert!(
            next_item(&mut stream).await.is_none(),
            "the stream did not end after the grace period"
        );
        assert!(
            llm.sent_contents()
                .iter()
                .all(|c| c.parts.iter().all(|p| p.text != "late")),
            "a send in the grace window reached the connection: {:?}",
            llm.sent_contents()
        );
    }
}
