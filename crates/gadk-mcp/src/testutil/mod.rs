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

//! In-process MCP servers and connectors for tests (feature `testutil`; always built for this
//! crate's own unit tests): in-memory transports, fake transports and local HTTP servers.
//! - [`ToolServer`] and [`weather_server`]: an rmcp server with fixed tools;
//! - [`in_memory`] and [`ScriptedFactory`]: [`TransportFactory`](crate::TransportFactory)s that
//!   serve a fresh server over a `tokio::io::duplex` per connect, the latter observable and
//!   steerable (connect counts, a gate, failures, killing the last connection);
//! - [`HttpTestServer`]: a streamable-HTTP MCP server on `127.0.0.1` that records requests and can
//!   bind sessions to bearer-token users.

mod consent;
mod factory;
mod http;
mod server;

pub use consent::ConsentProvider;
pub use factory::{ScriptedFactory, in_memory};
pub use http::{FrontHook, HttpTestServer, InitializeHold, RecordedRequest};
pub use server::{ToolFuture, ToolHandler, ToolServer, weather_server};

/// Locks `m`, recovering the data of a mutex poisoned by a panicking test thread.
fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A tool context (function call ID `fc-1`, empty actions) over an in-memory session of `user`
/// in app `app`.
#[cfg(test)]
pub(crate) async fn user_tool_ctx(user: &str) -> gadk_agent::Context {
    use gadk_session::{CreateRequest, InMemorySessionService, SessionService};
    let session = InMemorySessionService::new()
        .create(CreateRequest {
            app_name: "app".into(),
            user_id: user.into(),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|e| panic!("create session for {user}: {e}"));
    gadk_agent::Context::builder()
        .session(session)
        .build()
        .with_delta(gadk_agent::ContextDelta {
            function_call_id: Some("fc-1".into()),
            actions: Some(Default::default()),
            ..Default::default()
        })
}
