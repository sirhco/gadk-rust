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

//! The live flow's session: input and output channels, the streaming-tool registry and the
//! event stream.

use std::any::Any;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};

use async_trait::async_trait;
use futures::Stream;
use gadk_agent::{AgentError, EventStream, LiveRequest, LiveSession};
use gadk_session::Event;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::llm::live::audio_cache::AudioCacheManager;

type InputMsg = (LiveRequest, oneshot::Sender<()>);
type OutputMsg = (Result<Event, AgentError>, oneshot::Sender<()>);

/// Task accounting for tests.
#[derive(Debug, Default)]
pub(crate) struct LiveProbe {
    /// Tasks spawned by the live flow that are still alive.
    pub(crate) live_tasks: AtomicUsize,
    /// Reconnect waits in progress.
    pub(crate) in_backoff: AtomicUsize,
    /// Completed session teardowns (the flow's drop guard has drained the tool registry).
    pub(crate) teardowns: AtomicUsize,
}

impl LiveProbe {
    /// Counts one live task until the guard is dropped.
    pub(crate) fn task_guard(self: &Arc<Self>) -> LiveTaskGuard {
        self.live_tasks.fetch_add(1, Ordering::SeqCst);
        LiveTaskGuard(self.clone())
    }
}

/// Decrements [`LiveProbe::live_tasks`] on drop (including when the task is aborted).
pub(crate) struct LiveTaskGuard(Arc<LiveProbe>);

impl Drop for LiveTaskGuard {
    fn drop(&mut self) {
        self.0.live_tasks.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A running streaming tool: its call id and cancellation token.
struct ActiveTask {
    call_id: String,
    cancel: CancellationToken,
}

/// The live flow's session.
pub(crate) struct LiveSessionImpl {
    input_tx: mpsc::Sender<InputMsg>,
    input_rx: tokio::sync::Mutex<mpsc::Receiver<InputMsg>>,
    output_tx: mpsc::Sender<OutputMsg>,
    output_rx: parking_lot::Mutex<Option<mpsc::Receiver<OutputMsg>>>,
    done: CancellationToken,
    /// Cancelled when the input side closes (a terminal error, the `task_completed` hand-over,
    /// or `close()`, which closes it with `Closed`): `send` fails with the error for
    /// `input_closed_reason` and `next_input` takes nothing more.
    input_closed: CancellationToken,
    /// Why the input side closed; recorded before `input_closed` is cancelled, never replaced.
    input_closed_reason: parking_lot::Mutex<Option<InputClosed>>,
    audio: AudioCacheManager,
    active_tools: parking_lot::Mutex<HashMap<String, Vec<ActiveTask>>>,
    probe: Arc<LiveProbe>,
}

/// The end-of-input error. A live session's `send` that returns an error whose text is `EOF`
/// means the session's input side has ended (closed, finished or handed over). That text is the
/// contract: the sequential live session waits for the next sub-agent on it, and a custom
/// `LiveSession` signals the same thing by returning `AgentError::Other` with that text.
pub(crate) fn eof() -> AgentError {
    AgentError::other("EOF")
}

/// Whether `e` is the end-of-input error (see [`eof`]): `AgentError::Other` whose text is `EOF`.
pub(crate) fn is_end_of_input(e: &AgentError) -> bool {
    matches!(e, AgentError::Other(_)) && e.to_string() == "EOF"
}

/// The result of a `send` whose wait for the acknowledgement was ended by `err` (the input side
/// closed or `done` was cancelled): success if a sender task took the request in the same
/// instant. Closing the receiver first settles the race: a sender task that acknowledges after
/// this sees the acknowledgement fail and drops the request (see `LiveSessionImpl::acknowledge`).
fn refused_unless_taken(
    mut ack_rx: oneshot::Receiver<()>,
    err: AgentError,
) -> Result<(), AgentError> {
    ack_rx.close();
    match ack_rx.try_recv() {
        Ok(()) => Ok(()),
        Err(_) => Err(err),
    }
}

/// Why the input side of a [`LiveSessionImpl`] was closed. The first reason recorded wins.
pub(crate) enum InputClosed {
    /// The session ended with an error; the text is that error's display text.
    Failed(String),
    /// The invocation was cancelled.
    Cancelled,
    /// `task_completed` was handled: the next sub-agent takes the input from here on.
    HandedOver,
    /// `close()` ran: `send` fails with `EOF`.
    Closed,
}

impl LiveSessionImpl {
    /// Creates a session with empty channels.
    pub(crate) fn new() -> Arc<LiveSessionImpl> {
        let (input_tx, input_rx) = mpsc::channel(1);
        let (output_tx, output_rx) = mpsc::channel(1);
        Arc::new(LiveSessionImpl {
            input_tx,
            input_rx: tokio::sync::Mutex::new(input_rx),
            output_tx,
            output_rx: parking_lot::Mutex::new(Some(output_rx)),
            done: CancellationToken::new(),
            input_closed: CancellationToken::new(),
            input_closed_reason: parking_lot::Mutex::new(None),
            audio: AudioCacheManager::new(),
            active_tools: parking_lot::Mutex::new(HashMap::new()),
            probe: Arc::new(LiveProbe::default()),
        })
    }

    /// Cancelled by `close` (and by dropping the event stream).
    pub(crate) fn done(&self) -> &CancellationToken {
        &self.done
    }

    /// The audio cache manager.
    pub(crate) fn audio(&self) -> &AudioCacheManager {
        &self.audio
    }

    /// Test probe shared by every task of this session.
    pub(crate) fn probe(&self) -> &Arc<LiveProbe> {
        &self.probe
    }

    /// Rendezvous with the event stream. `done` is checked first while queueing, so nothing is
    /// handed over after `close`; once queued, an acknowledgement wins over `done`, because a
    /// completed handoff reports delivery.
    async fn push(&self, item: Result<Event, AgentError>) -> bool {
        let (ack_tx, ack_rx) = oneshot::channel();
        tokio::select! {
            biased;
            _ = self.done.cancelled() => return false,
            sent = self.output_tx.send((item, ack_tx)) => if sent.is_err() { return false; },
        }
        tokio::select! {
            biased;
            acked = ack_rx => acked.is_ok(),
            _ = self.done.cancelled() => false,
        }
    }

    /// Hands `ev` to the event stream; `false` once the session is done.
    pub(crate) async fn push_event(&self, ev: Event) -> bool {
        self.push(Ok(ev)).await
    }

    /// Hands `err` to the event stream; `false` once the session is done.
    pub(crate) async fn push_error(&self, err: AgentError) -> bool {
        self.push(Err(err)).await
    }

    /// Closes the input side: from now on `send` fails with the error for `reason` (a request a
    /// sender task already took still reports success) and `next_input` takes nothing more, so a
    /// request still queued is never sent. The first reason recorded wins.
    pub(crate) fn close_input(&self, reason: InputClosed) {
        {
            let mut current = self.input_closed_reason.lock();
            if current.is_none() {
                *current = Some(reason);
            }
        }
        self.input_closed.cancel();
    }

    /// Ends the session with a terminal error: closes the input side (`Cancelled` for
    /// [`AgentError::Cancelled`], otherwise `Failed` with the error's text), so every waiting and
    /// later `send` fails at once even while nobody polls the event stream, then hands `err` to
    /// the event stream. `close()` closes the input side with `Closed` first, so a failure after
    /// (or racing) `close` records nothing and `send` keeps failing with `EOF`. The
    /// `done` check keeps a stream dropped without `close()` at `EOF` too.
    /// `false` once the session is done.
    pub(crate) async fn fail(&self, err: AgentError) -> bool {
        if !self.done.is_cancelled() {
            let reason = match &err {
                AgentError::Cancelled => InputClosed::Cancelled,
                other => InputClosed::Failed(other.to_string()),
            };
            self.close_input(reason);
        }
        self.push_error(err).await
    }

    /// Requests waiting in the input channel, not yet taken by a sender task.
    #[cfg(test)]
    pub(crate) fn queued_inputs(&self) -> usize {
        self.input_tx.max_capacity() - self.input_tx.capacity()
    }

    /// The error `send` returns once the input side is closed.
    fn input_closed_error(&self) -> AgentError {
        match &*self.input_closed_reason.lock() {
            Some(InputClosed::Failed(cause)) => {
                AgentError::other(format!("live session failed: {cause}"))
            }
            Some(InputClosed::Cancelled) => AgentError::Cancelled,
            Some(InputClosed::HandedOver | InputClosed::Closed) | None => eof(),
        }
    }

    /// Queues `req` on the input channel for a sender task without waiting for it to be taken
    /// (the live flow's function responses): it is sent after the requests queued before
    /// it. `false` once the session is done.
    pub(crate) async fn queue_input(&self, req: LiveRequest) -> bool {
        let (ack_tx, _ack_rx) = oneshot::channel();
        tokio::select! {
            biased;
            _ = self.done.cancelled() => false,
            sent = self.input_tx.send((req, ack_tx)) => sent.is_ok(),
        }
    }

    /// The receiving side of the input channel for one connection's sender task: the next request
    /// (acknowledged, so the caller's `send` returns), or `None` once `conn_token` or `done` is
    /// cancelled or the input side is closed. Requests not yet taken stay queued for the next
    /// connection's sender; after the input side closed they are never taken.
    pub(crate) async fn next_input(&self, conn_token: &CancellationToken) -> Option<LiveRequest> {
        let mut rx = tokio::select! {
            biased;
            _ = conn_token.cancelled() => return None,
            _ = self.done.cancelled() => return None,
            _ = self.input_closed.cancelled() => return None,
            guard = self.input_rx.lock() => guard,
        };
        tokio::select! {
            biased;
            _ = conn_token.cancelled() => None,
            _ = self.done.cancelled() => None,
            _ = self.input_closed.cancelled() => None,
            msg = rx.recv() => {
                let (req, ack) = msg?;
                self.acknowledge(req, ack)
            }
        }
    }

    /// Acknowledges a request `next_input` took and returns it for writing. When the
    /// acknowledgement fails while the input side is closed or `done` is cancelled, the `send`
    /// that queued it already returned an error (the input side closed, or `done` was cancelled,
    /// at the instant it was taken), so the request is dropped: it was reported as not sent. A
    /// request whose `send` was abandoned while the session is open is still returned.
    fn acknowledge(&self, req: LiveRequest, ack: oneshot::Sender<()>) -> Option<LiveRequest> {
        if ack.send(()).is_err() && (self.input_closed.is_cancelled() || self.done.is_cancelled()) {
            return None;
        }
        Some(req)
    }

    /// The pushed items until `done`. Called once per session (later calls get an
    /// empty stream). Dropping the stream cancels `done` and detaches `task`, which finishes the
    /// work in flight (closing only cancels `done`; the session task returns on its own).
    pub(crate) fn event_stream(
        self: &Arc<Self>,
        task: Option<tokio::task::JoinHandle<()>>,
    ) -> EventStream {
        let rx = self.output_rx.lock().take();
        let done = self.done.clone();
        let inner: EventStream = Box::pin(async_stream::stream! {
            let Some(mut rx) = rx else { return; };
            loop {
                tokio::select! {
                    biased;
                    _ = done.cancelled() => return,
                    msg = rx.recv() => match msg {
                        None => return,
                        Some((item, ack)) => {
                            let _ = ack.send(());
                            yield item;
                        }
                    },
                }
            }
        });
        Box::pin(GuardedStream {
            inner,
            done: self.done.clone(),
            task,
        })
    }

    /// Registers a running streaming tool instance.
    pub(crate) fn register_streaming_tool(
        &self,
        tool_name: &str,
        call_id: &str,
        cancel: CancellationToken,
    ) {
        self.active_tools
            .lock()
            .entry(tool_name.to_owned())
            .or_default()
            .push(ActiveTask {
                call_id: call_id.to_owned(),
                cancel,
            });
    }

    /// Removes the first entry with `call_id` (without cancelling it) and deletes an emptied
    /// name.
    pub(crate) fn unregister_streaming_tool(&self, tool_name: &str, call_id: &str) {
        let mut tools = self.active_tools.lock();
        let Some(tasks) = tools.get_mut(tool_name) else {
            return;
        };
        if let Some(i) = tasks.iter().position(|t| t.call_id == call_id) {
            tasks.remove(i);
        }
        if tasks.is_empty() {
            tools.remove(tool_name);
        }
    }

    /// Cancels every running instance of `tool_name`; `false` when there was none.
    pub(crate) fn cancel_all_streaming_tools(&self, tool_name: &str) -> bool {
        let mut tools = self.active_tools.lock();
        match tools.remove(tool_name) {
            Some(tasks) if !tasks.is_empty() => {
                for t in &tasks {
                    t.cancel.cancel();
                }
                true
            }
            _ => false,
        }
    }

    /// Teardown: cancels every registered streaming tool, so none outlives the flow.
    pub(crate) fn cancel_every_streaming_tool(&self) {
        let drained: Vec<ActiveTask> = self
            .active_tools
            .lock()
            .drain()
            .flat_map(|(_, tasks)| tasks)
            .collect();
        for t in drained {
            t.cancel.cancel();
        }
    }
}

#[cfg(test)]
impl LiveSessionImpl {
    /// How many instances of `tool_name` are registered.
    pub(crate) fn active_streaming_tool_count(&self, tool_name: &str) -> usize {
        self.active_tools.lock().get(tool_name).map_or(0, Vec::len)
    }
}

#[async_trait]
impl LiveSession for LiveSessionImpl {
    /// Returns once the flow's sender task has taken `req`. Fails with `EOF` after `close` (and
    /// after the `task_completed` hand-over), with `live session failed: <cause>` after a terminal
    /// error, and with [`AgentError::Cancelled`] after a cancellation, both for a request already
    /// waiting and for a later one, whether or not the event stream is polled. While queueing, the
    /// input-closed signal is checked first (a failed session keeps reporting its failure after
    /// teardown), then `done`; once queued, an acknowledgement wins, so a taken request reports
    /// success, even one taken in the same instant as the input side closed (a request this
    /// reports as not sent is never written).
    async fn send(&self, req: LiveRequest) -> Result<(), AgentError> {
        let (ack_tx, mut ack_rx) = oneshot::channel();
        tokio::select! {
            biased;
            _ = self.input_closed.cancelled() => return Err(self.input_closed_error()),
            _ = self.done.cancelled() => return Err(eof()),
            sent = self.input_tx.send((req, ack_tx)) => if sent.is_err() { return Err(eof()); },
        }
        tokio::select! {
            biased;
            acked = &mut ack_rx => acked.map_err(|_| eof()),
            _ = self.input_closed.cancelled() => {
                refused_unless_taken(ack_rx, self.input_closed_error())
            }
            _ = self.done.cancelled() => refused_unless_taken(ack_rx, eof()),
        }
    }

    /// Closes the session: closes the input side with `Closed` first (so `send` fails with `EOF`
    /// even if a terminal error is recorded in the same instant, because the first reason wins),
    /// then cancels `done` and every streaming tool.
    async fn close(&self) -> Result<(), AgentError> {
        self.close_input(InputClosed::Closed);
        self.done.cancel();
        self.cancel_every_streaming_tool();
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The event stream plus the teardown its drop performs.
struct GuardedStream {
    inner: EventStream,
    done: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Stream for GuardedStream {
    type Item = Result<Event, AgentError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl Drop for GuardedStream {
    /// Closing the session (or dropping its stream) cancels `done` and nothing more; the
    /// session task finishes its in-flight function-call handling (after-tool callbacks
    /// included) and returns. The task is detached, not aborted.
    fn drop(&mut self) {
        self.done.cancel();
        drop(self.task.take());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::task::Poll;

    use futures::{StreamExt, poll};
    use gadk_genai::Content;
    use gadk_platform::Platform;

    use super::*;

    fn text_req(t: &str) -> LiveRequest {
        LiveRequest {
            content: Some(Content::from_text(t, "user")),
            ..Default::default()
        }
    }

    /// R1: a failure recorded after close (the race where `fail` checked `done` just before
    /// `close` cancelled it) leaves sends at `EOF`.
    #[tokio::test]
    async fn close_wins_over_a_failure_recorded_after_it() {
        let sess = LiveSessionImpl::new();
        sess.close().await.unwrap();
        sess.close_input(InputClosed::Failed("x".into()));
        assert_eq!(
            sess.send(text_req("late")).await.unwrap_err().to_string(),
            "EOF"
        );
    }

    /// R1: the first reason still wins the other way round. (`fail` is not called here: with no
    /// event stream polled its `push_error` would wait; this records the failure as `fail` does.)
    #[tokio::test]
    async fn a_failure_before_close_is_still_reported() {
        let sess = LiveSessionImpl::new();
        sess.close_input(InputClosed::Failed("x".into()));
        sess.close().await.unwrap();
        assert_eq!(
            sess.send(text_req("late")).await.unwrap_err().to_string(),
            "live session failed: x"
        );
    }

    /// R2: the end-of-input contract is the error text `EOF` on `AgentError::Other`.
    #[test]
    fn eof_is_the_end_of_input_contract() {
        assert!(is_end_of_input(&eof()));
        assert!(is_end_of_input(&AgentError::Other("EOF".into())));
        assert!(!is_end_of_input(&AgentError::other("x")));
        assert!(!is_end_of_input(&AgentError::Cancelled));
    }

    fn event(author: &str) -> Event {
        let mut ev = Event::new(&Platform::default(), "inv");
        ev.author = author.into();
        ev
    }

    // The rendezvous tests poll the futures by hand, so they never depend on timing.

    #[tokio::test]
    async fn send_is_a_rendezvous_with_next_input() {
        let sess = LiveSessionImpl::new();
        let mut send = std::pin::pin!(sess.send(text_req("hi")));
        assert!(
            poll!(send.as_mut()).is_pending(),
            "send returned before anyone took the request"
        );
        assert!(
            poll!(send.as_mut()).is_pending(),
            "send returned before anyone took the request"
        );
        let req = sess
            .next_input(&CancellationToken::new())
            .await
            .expect("request");
        assert_eq!(req.content.unwrap().parts[0].text, "hi");
        assert!(
            matches!(poll!(send.as_mut()), Poll::Ready(Ok(()))),
            "send returns once taken"
        );
    }

    #[tokio::test]
    async fn a_second_send_waits_for_its_own_rendezvous() {
        let sess = LiveSessionImpl::new();
        let mut first = std::pin::pin!(sess.send(text_req("1")));
        let mut second = std::pin::pin!(sess.send(text_req("2")));
        assert!(poll!(first.as_mut()).is_pending());
        assert!(poll!(second.as_mut()).is_pending());
        let conn = CancellationToken::new();
        assert_eq!(
            sess.next_input(&conn).await.unwrap().content.unwrap().parts[0].text,
            "1"
        );
        assert!(matches!(poll!(first.as_mut()), Poll::Ready(Ok(()))));
        assert!(
            poll!(second.as_mut()).is_pending(),
            "the second send is not taken yet"
        );
        assert_eq!(
            sess.next_input(&conn).await.unwrap().content.unwrap().parts[0].text,
            "2"
        );
        assert!(matches!(poll!(second.as_mut()), Poll::Ready(Ok(()))));
    }

    #[tokio::test]
    async fn a_waiting_send_is_released_by_close_with_eof() {
        let sess = LiveSessionImpl::new();
        let mut send = std::pin::pin!(sess.send(text_req("never taken")));
        assert!(poll!(send.as_mut()).is_pending());
        sess.close().await.unwrap();
        match poll!(send.as_mut()) {
            Poll::Ready(Err(e)) => assert_eq!(e.to_string(), "EOF"),
            other => panic!("want EOF, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_untaken_request_stays_queued_for_the_next_connection() {
        let sess = LiveSessionImpl::new();
        let mut send = std::pin::pin!(sess.send(text_req("carry")));
        assert!(poll!(send.as_mut()).is_pending());
        let old_conn = CancellationToken::new();
        old_conn.cancel();
        assert!(sess.next_input(&old_conn).await.is_none());
        assert!(
            poll!(send.as_mut()).is_pending(),
            "a cancelled connection does not take the request"
        );
        let req = sess.next_input(&CancellationToken::new()).await.unwrap();
        assert_eq!(req.content.unwrap().parts[0].text, "carry");
        assert!(matches!(poll!(send.as_mut()), Poll::Ready(Ok(()))));
    }

    #[tokio::test]
    async fn push_is_a_rendezvous_with_the_stream() {
        let sess = LiveSessionImpl::new();
        let mut stream = sess.event_stream(None);
        let mut push = std::pin::pin!(sess.push_event(event("a")));
        assert!(
            poll!(push.as_mut()).is_pending(),
            "push returned before the stream took the event"
        );
        assert!(
            poll!(push.as_mut()).is_pending(),
            "push returned before the stream took the event"
        );
        assert_eq!(stream.next().await.unwrap().unwrap().author, "a");
        assert!(matches!(poll!(push.as_mut()), Poll::Ready(true)));
    }

    #[tokio::test]
    async fn a_waiting_push_is_released_by_close() {
        let sess = LiveSessionImpl::new();
        let mut stream = sess.event_stream(None);
        let mut push = std::pin::pin!(sess.push_event(event("never taken")));
        assert!(poll!(push.as_mut()).is_pending());
        sess.close().await.unwrap();
        assert!(matches!(poll!(push.as_mut()), Poll::Ready(false)));
        assert!(
            stream.next().await.is_none(),
            "the stream never yields after close"
        );
    }

    #[tokio::test]
    async fn send_after_close_is_eof() {
        let sess = LiveSessionImpl::new();
        sess.close().await.unwrap();
        sess.close().await.unwrap(); // idempotent
        let err = sess.send(text_req("late")).await.unwrap_err();
        assert_eq!(err.to_string(), "EOF");
    }

    #[tokio::test(start_paused = true)]
    async fn fail_releases_a_waiting_send_and_the_stream_still_yields_the_error() {
        let sess = LiveSessionImpl::new();
        let mut stream = sess.event_stream(None);
        let mut send = std::pin::pin!(sess.send(text_req("never taken")));
        assert!(poll!(send.as_mut()).is_pending());
        let s2 = sess.clone();
        let failing = tokio::spawn(async move { s2.fail(AgentError::other("boom")).await });
        // Released without the event stream being polled.
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), send)
            .await
            .expect("the waiting send was not released by the failure")
            .unwrap_err();
        assert_eq!(err.to_string(), "live session failed: boom");
        let later = sess.send(text_req("later")).await.unwrap_err();
        assert_eq!(later.to_string(), "live session failed: boom");
        assert_eq!(
            stream.next().await.unwrap().unwrap_err().to_string(),
            "boom"
        );
        assert!(failing.await.unwrap(), "fail reports delivery");
        assert!(
            sess.next_input(&CancellationToken::new()).await.is_none(),
            "a request queued before the failure is never taken"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_session_fails_sends_with_cancelled() {
        let sess = LiveSessionImpl::new();
        let _stream = sess.event_stream(None);
        let mut send = std::pin::pin!(sess.send(text_req("waiting")));
        assert!(poll!(send.as_mut()).is_pending());
        let s2 = sess.clone();
        let failing = tokio::spawn(async move { s2.fail(AgentError::Cancelled).await });
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), send)
            .await
            .expect("the waiting send was not released by the cancellation")
            .unwrap_err();
        assert!(matches!(err, AgentError::Cancelled), "got {err}");
        // Nobody polls the stream: close releases the pending push.
        sess.close().await.unwrap();
        assert!(!failing.await.unwrap());
    }

    #[tokio::test]
    async fn an_acknowledged_send_returns_ok_even_if_the_input_closes_first() {
        let sess = LiveSessionImpl::new();
        let mut send = std::pin::pin!(sess.send(text_req("taken")));
        assert!(poll!(send.as_mut()).is_pending());
        let req = sess
            .next_input(&CancellationToken::new())
            .await
            .expect("request");
        assert_eq!(req.content.unwrap().parts[0].text, "taken");
        sess.close_input(InputClosed::Failed("boom".into()));
        assert!(
            matches!(poll!(send.as_mut()), Poll::Ready(Ok(()))),
            "a taken and acknowledged request reports success"
        );
    }

    #[tokio::test]
    async fn next_input_takes_nothing_once_the_input_is_closed() {
        let sess = LiveSessionImpl::new();
        let mut send = std::pin::pin!(sess.send(text_req("queued")));
        assert!(poll!(send.as_mut()).is_pending());
        sess.close_input(InputClosed::Failed("boom".into()));
        assert!(sess.next_input(&CancellationToken::new()).await.is_none());
        match poll!(send.as_mut()) {
            Poll::Ready(Err(e)) => assert_eq!(e.to_string(), "live session failed: boom"),
            other => panic!("want the failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_handed_over_session_refuses_sends_with_eof() {
        let sess = LiveSessionImpl::new();
        let mut send = std::pin::pin!(sess.send(text_req("waiting")));
        assert!(poll!(send.as_mut()).is_pending());
        sess.close_input(InputClosed::HandedOver);
        match poll!(send.as_mut()) {
            Poll::Ready(Err(e)) => assert_eq!(e.to_string(), "EOF"),
            other => panic!("want EOF, got {other:?}"),
        }
        let late = sess.send(text_req("late")).await.unwrap_err();
        assert_eq!(late.to_string(), "EOF");
    }

    #[tokio::test]
    async fn the_first_input_closed_reason_wins() {
        let sess = LiveSessionImpl::new();
        sess.close_input(InputClosed::HandedOver);
        sess.close_input(InputClosed::Failed("late failure".into()));
        assert_eq!(
            sess.send(text_req("x")).await.unwrap_err().to_string(),
            "EOF"
        );
        let sess = LiveSessionImpl::new();
        sess.close_input(InputClosed::Cancelled);
        sess.close_input(InputClosed::HandedOver);
        assert!(matches!(
            sess.send(text_req("x")).await.unwrap_err(),
            AgentError::Cancelled
        ));
    }

    #[tokio::test]
    async fn a_failed_session_reports_its_failure_after_close() {
        let sess = LiveSessionImpl::new();
        sess.close_input(InputClosed::Failed("boom".into()));
        sess.close().await.unwrap();
        assert_eq!(
            sess.send(text_req("late")).await.unwrap_err().to_string(),
            "live session failed: boom"
        );
    }

    #[tokio::test]
    async fn a_failure_after_close_keeps_sends_at_eof() {
        let sess = LiveSessionImpl::new();
        sess.close().await.unwrap();
        assert!(
            !sess.fail(AgentError::other("boom")).await,
            "nothing is delivered after close"
        );
        assert_eq!(
            sess.send(text_req("late")).await.unwrap_err().to_string(),
            "EOF"
        );
        assert!(sess.next_input(&CancellationToken::new()).await.is_none());
    }

    #[test]
    fn a_refused_send_reports_success_for_a_request_taken_in_the_same_instant() {
        let (ack, ack_rx) = oneshot::channel();
        ack.send(()).unwrap();
        assert!(refused_unless_taken(ack_rx, eof()).is_ok());
        let (_ack, ack_rx) = oneshot::channel::<()>();
        let err = refused_unless_taken(ack_rx, eof()).unwrap_err();
        assert_eq!(err.to_string(), "EOF");
    }

    #[test]
    fn a_request_whose_send_was_refused_is_dropped_not_written() {
        // The input side closed at the instant the sender task took the request: the `send`
        // returned its error and closed its receiver before the acknowledgement.
        let sess = LiveSessionImpl::new();
        sess.close_input(InputClosed::HandedOver);
        let (ack, mut ack_rx) = oneshot::channel();
        ack_rx.close();
        assert!(sess.acknowledge(text_req("refused"), ack).is_none());
        // The same after close.
        let sess = LiveSessionImpl::new();
        sess.done().cancel();
        let (ack, mut ack_rx) = oneshot::channel();
        ack_rx.close();
        assert!(sess.acknowledge(text_req("refused"), ack).is_none());
    }

    #[test]
    fn an_abandoned_send_on_an_open_session_is_still_delivered() {
        let sess = LiveSessionImpl::new();
        let (ack, ack_rx) = oneshot::channel();
        drop(ack_rx);
        let req = sess.acknowledge(text_req("abandoned"), ack).unwrap();
        assert_eq!(req.content.unwrap().parts[0].text, "abandoned");
    }

    /// R1/R5: a request is taken by a sender task exactly when its `send` reports success, even
    /// when the input side closes at the instant the sender task takes it. The outcome of each
    /// round is checked, never timed: every interleaving must satisfy the rule.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_is_taken_exactly_when_its_send_reports_success() {
        use std::sync::atomic::AtomicBool;
        for round in 0..20_000 {
            let sess = LiveSessionImpl::new();
            let s = sess.clone();
            let send = tokio::spawn(async move { s.send(text_req("x")).await });
            // Wait until the request is queued.
            while sess.input_tx.capacity() > 0 {
                tokio::task::yield_now().await;
            }
            let go = Arc::new(AtomicBool::new(false));
            let (s, g) = (sess.clone(), go.clone());
            let taker = tokio::spawn(async move {
                while !g.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                s.next_input(&CancellationToken::new()).await
            });
            let (s, g) = (sess.clone(), go.clone());
            let closer = tokio::spawn(async move {
                while !g.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                s.close_input(InputClosed::HandedOver);
            });
            go.store(true, Ordering::SeqCst);
            closer.await.unwrap();
            let taken = taker.await.unwrap().is_some();
            let sent = send.await.unwrap().is_ok();
            assert_eq!(
                taken, sent,
                "round {round}: taken by the sender task = {taken}, send reported success = {sent}"
            );
        }
    }

    #[tokio::test]
    async fn next_input_returns_none_when_the_connection_ends() {
        let sess = LiveSessionImpl::new();
        let conn = CancellationToken::new();
        conn.cancel();
        assert!(sess.next_input(&conn).await.is_none());
        let open = CancellationToken::new();
        sess.close().await.unwrap();
        assert!(sess.next_input(&open).await.is_none());
    }

    #[tokio::test]
    async fn pushed_event_reaches_the_stream_which_ends_at_close() {
        let sess = LiveSessionImpl::new();
        let mut stream = sess.event_stream(None);
        let s2 = sess.clone();
        let pusher = tokio::spawn(async move { s2.push_event(event("a")).await });
        let got = stream.next().await.unwrap().unwrap();
        assert_eq!(got.author, "a");
        assert!(pusher.await.unwrap(), "push_event reports delivery");
        sess.close().await.unwrap();
        assert!(stream.next().await.is_none(), "the stream ends at close");
        assert!(
            !sess.push_error(AgentError::other("late")).await,
            "nothing is delivered after close"
        );
    }

    #[tokio::test]
    async fn pushed_error_is_delivered_before_close() {
        let sess = LiveSessionImpl::new();
        let mut stream = sess.event_stream(None);
        let s2 = sess.clone();
        tokio::spawn(async move {
            s2.push_error(AgentError::other("boom")).await;
            s2.close().await.unwrap();
        });
        assert_eq!(
            stream.next().await.unwrap().unwrap_err().to_string(),
            "boom"
        );
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn dropping_the_stream_cancels_done_and_lets_the_task_finish() {
        let sess = LiveSessionImpl::new();
        // The task observes `done`, then finishes its in-flight work (Go's session goroutine
        // after Close): an aborted task would never send `finished`.
        let (finished_tx, finished) = oneshot::channel::<()>();
        let done = sess.done().clone();
        let task = tokio::spawn(async move {
            done.cancelled().await;
            tokio::task::yield_now().await;
            let _ = finished_tx.send(());
        });
        let stream = sess.event_stream(Some(task));
        drop(stream);
        assert!(sess.done().is_cancelled());
        // The timeout only turns an aborted task into a failure instead of a hang.
        let got = tokio::time::timeout(std::time::Duration::from_secs(30), finished).await;
        assert!(matches!(got, Ok(Ok(()))), "the session task was aborted");
    }

    #[test]
    fn streaming_tool_registry_matches_go() {
        let sess = LiveSessionImpl::new();
        let (c1, c2) = (CancellationToken::new(), CancellationToken::new());
        sess.register_streaming_tool("count", "call_1", c1.clone());
        sess.register_streaming_tool("count", "call_2", c2.clone());
        sess.unregister_streaming_tool("count", "call_1");
        sess.unregister_streaming_tool("count", "missing"); // no-op
        sess.unregister_streaming_tool("other", "call_1"); // no-op
        assert!(!c1.is_cancelled(), "unregistering does not cancel");
        assert!(sess.cancel_all_streaming_tools("count"));
        assert!(c2.is_cancelled());
        assert!(
            !sess.cancel_all_streaming_tools("count"),
            "the name was deleted"
        );
        assert!(!sess.cancel_all_streaming_tools("never_registered"));
        // Unregistering the last instance deletes the name.
        let c3 = CancellationToken::new();
        sess.register_streaming_tool("solo", "call_3", c3.clone());
        sess.unregister_streaming_tool("solo", "call_3");
        assert!(!sess.cancel_all_streaming_tools("solo"));
        assert!(!c3.is_cancelled());
    }

    #[tokio::test]
    async fn close_cancels_every_streaming_tool() {
        let sess = LiveSessionImpl::new();
        let (a, b) = (CancellationToken::new(), CancellationToken::new());
        sess.register_streaming_tool("x", "1", a.clone());
        sess.register_streaming_tool("y", "2", b.clone());
        sess.close().await.unwrap();
        assert!(a.is_cancelled() && b.is_cancelled());
    }

    #[test]
    fn probe_counts_task_guards() {
        let sess = LiveSessionImpl::new();
        let g1 = sess.probe().task_guard();
        let g2 = sess.probe().task_guard();
        assert_eq!(sess.probe().live_tasks.load(Ordering::SeqCst), 2);
        drop(g1);
        drop(g2);
        assert_eq!(sess.probe().live_tasks.load(Ordering::SeqCst), 0);
    }
}
