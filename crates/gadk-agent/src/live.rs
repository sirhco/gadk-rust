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

//! Live (bidirectional streaming) types.

use std::any::Any;
use std::time::Duration;

use async_trait::async_trait;
use gadk_genai::{
    AudioTranscriptionConfig, Content, Modality, ProactivityConfig, RealtimeInputConfig,
    SessionResumptionConfig, SpeechConfig,
};
use gadk_model::RealtimeInput;

use crate::error::AgentError;

/// One client message of a live session.
///
/// `realtime_input` is a [`RealtimeInput`] (blob or activity start/end); `content` is standard
/// text or multimodal content, or a reply to a tool call when it carries a function-response
/// part.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveRequest {
    /// Realtime input (audio/video blob or activity signal).
    pub realtime_input: Option<RealtimeInput>,
    /// Content from the user.
    pub content: Option<Content>,
}

/// The caller's handle on a running live session.
#[async_trait]
pub trait LiveSession: Send + Sync {
    /// Delivers `req` to the session.
    async fn send(&self, req: LiveRequest) -> Result<(), AgentError>;
    /// Ends the session.
    async fn close(&self) -> Result<(), AgentError>;
    /// Downcasting support (the engine reaches its own session type through it).
    fn as_any(&self) -> &dyn Any;
}

/// Default delay before the first reconnect attempt of a live session.
pub const DEFAULT_LIVE_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
/// Default cap on the delay between reconnect attempts, before jitter.
pub const DEFAULT_LIVE_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(2);
/// Default jitter fraction: each delay is spread over ±20 %.
pub const DEFAULT_LIVE_RECONNECT_JITTER: f64 = 0.2;
/// Default bound on consecutive reconnects that deliver no content.
pub const DEFAULT_LIVE_RECONNECT_MAX_ATTEMPTS: usize = 5;
/// Default bound on short-lived connections over one invocation.
pub const DEFAULT_LIVE_RECONNECT_MAX_TOTAL: usize = 20;
/// Default uptime after which a connection counts as healthy and spends no reconnect budget.
pub const DEFAULT_LIVE_RECONNECT_HEALTHY_UPTIME: Duration = Duration::from_secs(5);

/// How the live flow reconnects a session whose connection drops, set per run with
/// [`LiveRunConfig::reconnect`].
///
/// After a resumable connection error the flow dials again with the latest session resumption
/// handle, waiting [`initial_backoff`](Self::initial_backoff) before the first attempt and
/// doubling the delay up to [`max_backoff`](Self::max_backoff), each delay spread by
/// [`jitter`](Self::jitter). The session fails once [`max_attempts`](Self::max_attempts)
/// consecutive redials delivered no content, or once more than
/// [`max_short_lived`](Self::max_short_lived) connections died within
/// [`healthy_uptime`](Self::healthy_uptime). [`LiveReconnect::disabled`] turns reconnects off.
///
/// ```
/// use std::time::Duration;
/// use gadk_agent::{LiveReconnect, LiveRunConfig};
///
/// let cfg = LiveRunConfig {
///     reconnect: Some(
///         LiveReconnect::default()
///             .with_max_attempts(3)
///             .with_max_backoff(Duration::from_secs(5)),
///     ),
///     ..Default::default()
/// };
/// assert_eq!(cfg.reconnect.as_ref().map(LiveReconnect::max_attempts), Some(3));
/// ```
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct LiveReconnect {
    initial_backoff: Duration,
    max_backoff: Duration,
    jitter: f64,
    max_attempts: usize,
    max_short_lived: usize,
    healthy_uptime: Duration,
    enabled: bool,
}

impl Default for LiveReconnect {
    /// The default policy: the `DEFAULT_LIVE_RECONNECT_*` values, reconnects on.
    fn default() -> Self {
        Self {
            initial_backoff: DEFAULT_LIVE_RECONNECT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_LIVE_RECONNECT_MAX_BACKOFF,
            jitter: DEFAULT_LIVE_RECONNECT_JITTER,
            max_attempts: DEFAULT_LIVE_RECONNECT_MAX_ATTEMPTS,
            max_short_lived: DEFAULT_LIVE_RECONNECT_MAX_TOTAL,
            healthy_uptime: DEFAULT_LIVE_RECONNECT_HEALTHY_UPTIME,
            enabled: true,
        }
    }
}

impl LiveReconnect {
    /// A policy with reconnects turned off: the first resumable connection error ends the
    /// session, and a GoAway triggers no planned redial.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Whether the flow reconnects at all.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// The delay before the first reconnect attempt.
    pub fn initial_backoff(&self) -> Duration {
        self.initial_backoff
    }

    /// The cap on the delay between attempts, before jitter.
    pub fn max_backoff(&self) -> Duration {
        self.max_backoff
    }

    /// The fraction each delay is spread by (`0.0` means no jitter).
    pub fn jitter(&self) -> f64 {
        self.jitter
    }

    /// How many consecutive reconnects may deliver no content before the session fails.
    pub fn max_attempts(&self) -> usize {
        self.max_attempts
    }

    /// How many connections may die within [`healthy_uptime`](Self::healthy_uptime) over the
    /// invocation before the session fails.
    pub fn max_short_lived(&self) -> usize {
        self.max_short_lived
    }

    /// The uptime after which a connection counts as healthy.
    pub fn healthy_uptime(&self) -> Duration {
        self.healthy_uptime
    }

    /// Sets the delay before the first reconnect attempt.
    #[must_use]
    pub fn with_initial_backoff(mut self, d: Duration) -> Self {
        self.initial_backoff = d;
        self
    }

    /// Sets the cap on the delay between attempts.
    #[must_use]
    pub fn with_max_backoff(mut self, d: Duration) -> Self {
        self.max_backoff = d;
        self
    }

    /// Sets the jitter fraction (must be finite and within `0.0..=1.0`).
    #[must_use]
    pub fn with_jitter(mut self, jitter: f64) -> Self {
        self.jitter = jitter;
        self
    }

    /// Sets how many consecutive reconnects may deliver no content.
    #[must_use]
    pub fn with_max_attempts(mut self, n: usize) -> Self {
        self.max_attempts = n;
        self
    }

    /// Sets how many short-lived connections the invocation may have.
    #[must_use]
    pub fn with_max_short_lived(mut self, n: usize) -> Self {
        self.max_short_lived = n;
        self
    }

    /// Sets the uptime after which a connection counts as healthy.
    #[must_use]
    pub fn with_healthy_uptime(mut self, d: Duration) -> Self {
        self.healthy_uptime = d;
        self
    }

    /// Checks the policy: the jitter must be finite and within `0.0..=1.0`, and the initial
    /// backoff must not exceed the maximum. The error says which rule failed.
    pub fn validate(&self) -> Result<(), String> {
        if !(0.0..=1.0).contains(&self.jitter) {
            return Err(format!(
                "jitter must be a finite number within 0.0..=1.0, got {}",
                self.jitter
            ));
        }
        if self.initial_backoff > self.max_backoff {
            return Err(format!(
                "initial backoff {:?} exceeds max backoff {:?}",
                self.initial_backoff, self.max_backoff
            ));
        }
        Ok(())
    }
}

/// The configuration of one live run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveRunConfig {
    /// The response modalities.
    pub response_modalities: Vec<Modality>,
    /// The speech configuration.
    pub speech_config: Option<SpeechConfig>,
    /// The input audio transcription configuration.
    pub input_audio_transcription: Option<AudioTranscriptionConfig>,
    /// The output audio transcription configuration.
    pub output_audio_transcription: Option<AudioTranscriptionConfig>,
    /// The realtime input configuration (carried; the live flow does not send it).
    pub realtime_input_config: Option<RealtimeInputConfig>,
    /// Enables affective dialog (carried; the live flow does not send it).
    pub enable_affective_dialog: bool,
    /// The proactivity configuration (carried; the live flow does not send it).
    pub proactivity: Option<ProactivityConfig>,
    /// The session resumption configuration.
    pub session_resumption: Option<SessionResumptionConfig>,
    /// Cache model audio and save both caches as artifacts on flush.
    pub save_live_blob: bool,
    /// The LLM call limit (carried; the live run does not apply it).
    pub max_llm_calls: i32,
    /// How the flow reconnects after a dropped connection; `None` uses the defaults
    /// ([`LiveReconnect::default`]).
    pub reconnect: Option<LiveReconnect>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::any::Any;
    use std::sync::Arc;

    use async_trait::async_trait;
    use gadk_genai::{Blob, Content};
    use gadk_model::RealtimeInput;
    use parking_lot::Mutex;

    use super::{LiveRequest, LiveRunConfig, LiveSession};
    use crate::error::AgentError;
    use crate::run_config::{RunConfig, StreamingMode};

    #[derive(Default)]
    struct Recording(Mutex<Vec<LiveRequest>>);

    #[async_trait]
    impl LiveSession for Recording {
        async fn send(&self, req: LiveRequest) -> Result<(), AgentError> {
            self.0.lock().push(req);
            Ok(())
        }
        async fn close(&self) -> Result<(), AgentError> {
            Ok(())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn live_session_is_object_safe_and_downcastable() {
        let s: Arc<dyn LiveSession> = Arc::new(Recording::default());
        let req = LiveRequest {
            realtime_input: Some(RealtimeInput::Blob(Blob {
                mime_type: "audio/pcm".into(),
                ..Default::default()
            })),
            content: Some(Content::from_text("hi", "user")),
        };
        s.send(req.clone()).await.unwrap();
        s.close().await.unwrap();
        let rec = s.as_any().downcast_ref::<Recording>().expect("downcast");
        assert_eq!(rec.0.lock().clone(), vec![req]);
    }

    #[test]
    fn defaults_match_go_zero_values() {
        assert_eq!(
            LiveRequest::default(),
            LiveRequest {
                realtime_input: None,
                content: None
            }
        );
        let c = LiveRunConfig::default();
        assert!(c.response_modalities.is_empty());
        assert!(!c.save_live_blob && !c.enable_affective_dialog);
        assert_eq!(c.max_llm_calls, 0);
        let rc = RunConfig {
            streaming_mode: StreamingMode::Bidi,
            live: Some(c.clone()),
            ..Default::default()
        };
        assert_eq!(rc.live, Some(c));
        assert_eq!(RunConfig::default().live, None);
        assert_eq!(StreamingMode::default(), StreamingMode::None);
    }

    #[test]
    fn live_reconnect_defaults_setters_and_disabled() {
        use std::time::Duration;

        use super::{
            DEFAULT_LIVE_RECONNECT_HEALTHY_UPTIME, DEFAULT_LIVE_RECONNECT_INITIAL_BACKOFF,
            DEFAULT_LIVE_RECONNECT_JITTER, DEFAULT_LIVE_RECONNECT_MAX_ATTEMPTS,
            DEFAULT_LIVE_RECONNECT_MAX_BACKOFF, DEFAULT_LIVE_RECONNECT_MAX_TOTAL, LiveReconnect,
        };

        assert_eq!(
            DEFAULT_LIVE_RECONNECT_INITIAL_BACKOFF,
            Duration::from_millis(250)
        );
        assert_eq!(DEFAULT_LIVE_RECONNECT_MAX_BACKOFF, Duration::from_secs(2));
        assert_eq!(DEFAULT_LIVE_RECONNECT_JITTER, 0.2);
        assert_eq!(DEFAULT_LIVE_RECONNECT_MAX_ATTEMPTS, 5);
        assert_eq!(DEFAULT_LIVE_RECONNECT_MAX_TOTAL, 20);
        assert_eq!(
            DEFAULT_LIVE_RECONNECT_HEALTHY_UPTIME,
            Duration::from_secs(5)
        );

        let d = LiveReconnect::default();
        assert_eq!(d.initial_backoff(), DEFAULT_LIVE_RECONNECT_INITIAL_BACKOFF);
        assert_eq!(d.max_backoff(), DEFAULT_LIVE_RECONNECT_MAX_BACKOFF);
        assert_eq!(d.jitter(), DEFAULT_LIVE_RECONNECT_JITTER);
        assert_eq!(d.max_attempts(), DEFAULT_LIVE_RECONNECT_MAX_ATTEMPTS);
        assert_eq!(d.max_short_lived(), DEFAULT_LIVE_RECONNECT_MAX_TOTAL);
        assert_eq!(d.healthy_uptime(), DEFAULT_LIVE_RECONNECT_HEALTHY_UPTIME);
        assert!(d.is_enabled());
        assert_eq!(d.validate(), Ok(()));

        // Each setter changes only its own value.
        let ms = Duration::from_millis;
        let cases: Vec<(&str, LiveReconnect, LiveReconnect)> = vec![
            (
                "initial_backoff",
                d.clone().with_initial_backoff(ms(10)),
                LiveReconnect {
                    initial_backoff: ms(10),
                    ..d.clone()
                },
            ),
            (
                "max_backoff",
                d.clone().with_max_backoff(ms(9000)),
                LiveReconnect {
                    max_backoff: ms(9000),
                    ..d.clone()
                },
            ),
            (
                "jitter",
                d.clone().with_jitter(0.5),
                LiveReconnect {
                    jitter: 0.5,
                    ..d.clone()
                },
            ),
            (
                "max_attempts",
                d.clone().with_max_attempts(9),
                LiveReconnect {
                    max_attempts: 9,
                    ..d.clone()
                },
            ),
            (
                "max_short_lived",
                d.clone().with_max_short_lived(7),
                LiveReconnect {
                    max_short_lived: 7,
                    ..d.clone()
                },
            ),
            (
                "healthy_uptime",
                d.clone().with_healthy_uptime(ms(1500)),
                LiveReconnect {
                    healthy_uptime: ms(1500),
                    ..d.clone()
                },
            ),
        ];
        for (name, got, want) in cases {
            assert_eq!(got, want, "{name}");
        }

        let off = LiveReconnect::disabled();
        assert!(!off.is_enabled());
        assert_eq!(off.max_attempts(), DEFAULT_LIVE_RECONNECT_MAX_ATTEMPTS);
        assert!(!off.clone().with_max_attempts(1).is_enabled());
    }

    #[test]
    fn live_reconnect_validate_rejects_bad_jitter_and_backoff_order() {
        use std::time::Duration;

        use super::LiveReconnect;

        let d = LiveReconnect::default();
        assert_eq!(d.clone().with_jitter(0.0).validate(), Ok(()));
        assert_eq!(d.clone().with_jitter(1.0).validate(), Ok(()));
        for bad in [1.5, -0.1, f64::NAN, f64::INFINITY] {
            let err = d.clone().with_jitter(bad).validate().unwrap_err();
            assert!(err.starts_with("jitter must be"), "{bad}: {err}");
        }
        let err = d
            .clone()
            .with_initial_backoff(Duration::from_secs(3))
            .with_max_backoff(Duration::from_secs(1))
            .validate()
            .unwrap_err();
        assert_eq!(err, "initial backoff 3s exceeds max backoff 1s");
    }

    #[test]
    fn live_run_config_reconnect_defaults_to_none() {
        assert_eq!(LiveRunConfig::default().reconnect, None);
    }
}
