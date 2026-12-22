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

/// Completes when the process receives SIGTERM or SIGINT (Ctrl-C only, off Unix).
///
/// The handlers are installed by the call, not the first poll, so a signal that arrives in
/// between is not lost. From then on these signals no longer stop the process by themselves. A
/// handler that cannot be installed is logged, and its signal keeps its default effect. Must be
/// called inside a Tokio runtime.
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
    #[cfg(not(unix))]
    async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!("cannot handle Ctrl-C: {e}");
            std::future::pending::<()>().await;
        }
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

    async fn status(r: &Readiness) -> StatusCode {
        let req = http::Request::get("/readyz").body(Body::empty()).unwrap();
        r.router("/readyz").oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn the_route_follows_the_handle() {
        let r = Readiness::new();
        assert_eq!(status(&r).await, StatusCode::SERVICE_UNAVAILABLE);
        r.set_ready(true);
        assert_eq!(status(&r).await, StatusCode::OK);
        r.clone().set_ready(false);
        assert_eq!(status(&r).await, StatusCode::SERVICE_UNAVAILABLE);
    }
}
