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
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Live check: real Discovery documents against real Google APIs, read-only.

use std::sync::Arc;

use gadk_agent::tool::{Tool, Toolset};
use gadk_agent::{Context, ContextDelta, allowed_tools_predicate};
use gadk_openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset, RequireConfirmation};
use serde_json::{Map, Value, json};

fn project() -> String {
    std::env::var("GADK_OPENAPI_LIVE_PROJECT").expect("set GADK_OPENAPI_LIVE_PROJECT")
}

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

async fn call(api: &str, version: &str, tool: &str, args: Value) -> Map<String, Value> {
    let spec = OpenApiSpec::fetch_discovery(api, version).await.unwrap();
    let toolset = OpenApiToolset::new(
        &spec,
        OpenApiConfig::new()
            .auth(gadk_auth::adc(&[
                "https://www.googleapis.com/auth/cloud-platform",
            ]))
            .require_confirmation(RequireConfirmation::Never)
            .tool_filter(allowed_tools_predicate(&[tool])),
    )
    .unwrap();
    let tools = toolset.tools(&ctx()).await.unwrap();
    let found: &Arc<dyn Tool> = tools.first().expect("the tool exists");
    found.as_runnable().unwrap().run(ctx(), args).await.unwrap()
}

#[tokio::test]
#[ignore = "needs GADK_OPENAPI_LIVE_PROJECT and ADC"]
async fn live_discovery_bigquery_and_resource_manager() {
    let project = project();
    let datasets = call(
        "bigquery",
        "v2",
        "datasets_list",
        json!({"projectsId": project}),
    )
    .await;
    assert_eq!(datasets["status"], 200, "{datasets:?}");
    assert!(
        datasets["body"].to_string().contains("agent_analytics"),
        "{datasets:?}"
    );
    let got = call(
        "cloudresourcemanager",
        "v3",
        "projects_get",
        json!({"projectsId": project}),
    )
    .await;
    assert_eq!(got["status"], 200, "{got:?}");
    assert_eq!(got["body"]["projectId"], project.as_str());
}
