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

#![cfg(feature = "mcp")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! The run that opens an MCP session has its span closed, and so exported, when the run ends: the
//! session outlives the run and must not keep the span open.

use std::sync::{Arc, Mutex};

use gadk::agent::Context;
use gadk::agent::tool::Toolset;
use gadk::mcp::{Config, McpTransport, new};
use gadk_mcp::testutil::{HttpTestServer, ScriptedFactory, weather_server};
use pretty_assertions::assert_eq;
use tracing::Instrument as _;
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

/// Records the names of closed spans: a span is exported when it closes.
#[derive(Clone, Default)]
struct Closed(Arc<Mutex<Vec<&'static str>>>);

impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Closed {
    fn on_close(&self, id: tracing::span::Id, ctx: LayerContext<'_, S>) {
        self.0.lock().unwrap().push(ctx.span(&id).unwrap().name());
    }
}

impl Closed {
    /// How many spans named `name` have closed.
    fn count(&self, name: &str) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|n| **n == name)
            .count()
    }
}

/// Lists the toolset's tools in a span named `run`, as a run does.
async fn list_in_a_run(tools: &impl Toolset) {
    let ctx = Context::builder().invocation_id("inv-1").build();
    let listed = tools
        .tools(&ctx)
        .instrument(tracing::info_span!("run"))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
}

#[tokio::test]
async fn a_stream_session_does_not_hold_the_span_of_the_run_that_opened_it() {
    let closed = Closed::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(closed.clone()));
    let factory = ScriptedFactory::new(weather_server);
    let tools = new(Config::new(McpTransport::Custom(factory.clone()))).unwrap();

    list_in_a_run(&tools).await;
    assert_eq!(closed.count("run"), 1, "the run that connected");

    // The next run finds the connection lost and opens a new session.
    factory.kill_last().await;
    list_in_a_run(&tools).await;
    assert_eq!(factory.connects(), 2);
    assert_eq!(closed.count("run"), 2, "the run that reconnected");
    tools.close().await.unwrap();
}

#[tokio::test]
async fn an_http_session_does_not_hold_the_span_of_the_run_that_opened_it() {
    let closed = Closed::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(closed.clone()));
    let server = HttpTestServer::start(weather_server).await;
    let tools = new(Config::new(McpTransport::Endpoint(server.url()))).unwrap();

    list_in_a_run(&tools).await;
    assert_eq!(closed.count("run"), 1);
    tools.close().await.unwrap();
}
