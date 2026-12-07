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

//! Live check: one entity of a real Integration Connectors connection, listed through the
//! project's `ExecuteConnection` integration with Application Default Credentials.
//!
//! `GADK_CONNECTOR=project/location/connection/entity \
//! cargo test -p gadk-openapi --test connectors_live -- --ignored --nocapture`

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gadk_agent::tool::Toolset;
use gadk_agent::{Context, ContextDelta};
use gadk_openapi::{ConnectorConfig, ConnectorToolset, OpenApiConfig};
use serde_json::json;

fn ctx() -> Context {
    Context::builder()
        .invocation_id("inv-live")
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some("fc-live".into()),
            actions: Some(Default::default()),
            ..Default::default()
        })
}

#[tokio::test]
#[ignore = "needs GADK_CONNECTOR and ADC"]
async fn live_connector_entity_is_listed() {
    let Ok(value) = std::env::var("GADK_CONNECTOR") else {
        eprintln!("GADK_CONNECTOR is not set; skipping");
        return;
    };
    let parts: Vec<&str> = value.split('/').collect();
    let [project, location, connection, entity] = parts[..] else {
        panic!("GADK_CONNECTOR must be project/location/connection/entity: {value}");
    };
    let set = ConnectorToolset::fetch(
        ConnectorConfig::new(project, location, connection)
            .entity_operations(entity, &["LIST", "GET"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap();
    let tools = set.tools(&ctx()).await.unwrap();
    let list = tools
        .iter()
        .find(|t| t.name().starts_with("list_"))
        .expect("a list tool");
    eprintln!("calling {}", list.name());
    let result = list
        .as_runnable()
        .unwrap()
        .run(ctx(), json!({"pageSize": 2}))
        .await
        .unwrap();
    eprintln!("result: {result:?}");
    assert!(
        result.get("result").is_some_and(|r| !r.is_null()),
        "no connectorOutputPayload in {result:?}"
    );
}
