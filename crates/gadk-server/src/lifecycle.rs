// Copyright 2026 Chris Olson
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

//! Starting and stopping a server under a process manager such as Kubernetes: a future that
//! completes when the process is asked to stop, and a readiness route.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::routing::get;
use http::StatusCode;

/// Completes when the process receives SIGTERM or SIGINT on Unix, or Ctrl-C on Windows. Other
/// targets have no such signals: there the future never completes, and the call logs that.
///
/// The handlers are installed by the call, not the first poll, so a signal that arrives in
/// between is not lost. From then on these signals no longer stop the process by themselves. A
/// handler that cannot be installed is logged, and its signal keeps its default effect.
///
/// # Panics
///
/// On Unix, panics unless called within a Tokio runtime that has IO enabled. Call it within one
/// on every target.
pub fn shutdown_signal() -> impl Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{Signal, SignalKind, signal};

        fn install(kind: SignalKind, name: &str) -> Option<Signal> {
            signal(kind)
                .inspect_err(|e| tracing::warn!("cannot handle {name}: {e}"))
                .ok()
        }
        async fn wait(s: Option<Signal>) {
            match s {
                Some(mut s) => {
                    s.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        let term = install(SignalKind::terminate(), "SIGTERM");
        let int = install(SignalKind::interrupt(), "SIGINT");
        async move {
            tokio::select! {
                () = wait(term) => {}
                () = wait(int) => {}
            }
        }
    }
    #[cfg(windows)]
    {
        let ctrl_c = tokio::signal::windows::ctrl_c()
            .inspect_err(|e| tracing::warn!("cannot handle Ctrl-C: {e}"))
            .ok();
        async move {
            match ctrl_c {
                Some(mut s) => {
                    s.recv().await;
                }
                None => std::future::pending().await,
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        tracing::warn!("this target has no shutdown signals to handle");
        std::future::pending()
    }
}

/// Whether the process should be sent traffic; clones share the state. Starts not ready.
#[derive(Clone, Debug, Default)]
pub struct Readiness(Arc<AtomicBool>);

impl Readiness {
    /// A handle that is not ready.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the state the route reports.
    pub fn set_ready(&self, ready: bool) {
        self.0.store(ready, Ordering::Release);
    }

    /// A router with one route, `GET path`: 200 `ready`, or 503 `not ready`. Merge it into the
    /// router you serve, outside authentication. `path` must start with `/`.
    pub fn router(&self, path: &str) -> Router {
        let state = self.0.clone();
        Router::new().route(
            path,
            get(move || async move {
                if state.load(Ordering::Acquire) {
                    (StatusCode::OK, "ready")
                } else {
                    (StatusCode::SERVICE_UNAVAILABLE, "not ready")
                }
            }),
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use axum::body::Body;
    use tower::ServiceExt as _;

    use super::*;

    async fn probe(r: &Readiness) -> (StatusCode, String) {
        let req = http::Request::get("/readyz").body(Body::empty()).unwrap();
        let res = r.router("/readyz").oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn the_route_follows_the_handle() {
        let ready = (StatusCode::OK, "ready".to_owned());
        let not_ready = (StatusCode::SERVICE_UNAVAILABLE, "not ready".to_owned());
        let r = Readiness::new();
        assert_eq!(probe(&r).await, not_ready);
        r.set_ready(true);
        assert_eq!(probe(&r).await, ready);
        r.clone().set_ready(false);
        assert_eq!(probe(&r).await, not_ready);
    }
}
