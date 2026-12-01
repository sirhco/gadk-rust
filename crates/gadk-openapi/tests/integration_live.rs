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
//! Live check: an Application Integration API trigger, generated into a spec and called, with
//! Application Default Credentials.

use gadk_agent::tool::Toolset;
use gadk_agent::{Context, ContextDelta};
use gadk_openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset, RequireConfirmation};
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
#[ignore = "needs GADK_OPENAPI_INTEGRATION and ADC"]
async fn live_integration_trigger_is_generated_and_called() {
    let Ok(value) = std::env::var("GADK_OPENAPI_INTEGRATION") else {
        eprintln!("GADK_OPENAPI_INTEGRATION is not set; skipping");
        return;
    };
    // project/location/integration/trigger; the trigger keeps its own `/`.
    let parts: Vec<&str> = value.splitn(4, '/').collect();
    let [project, location, integration, trigger] = parts[..] else {
        panic!("GADK_OPENAPI_INTEGRATION must be project/location/integration/trigger: {value}");
    };
    let spec = OpenApiSpec::fetch_integration(
        project,
        location,
        integration,
        &[trigger],
        gadk_auth::adc(&[]),
    )
    .await
    .unwrap();
    let toolset = OpenApiToolset::new(
        &spec,
        OpenApiConfig::new()
            .auth(gadk_auth::adc(&[]))
            .require_confirmation(RequireConfirmation::Never),
    )
    .unwrap();
    let mut tools = toolset.tools(&ctx()).await.unwrap();
    tools.sort_by(|a, b| a.name().cmp(b.name()));
    let tool = tools.first().expect("the generated spec has an operation");
    let has_body = tool
        .declaration()
        .and_then(|declaration| declaration.parameters_json_schema)
        .is_some_and(|schema| schema["properties"].get("body").is_some());
    let args = if has_body {
        json!({"body": {}})
    } else {
        json!({})
    };
    eprintln!("calling {} with {args}", tool.name());
    let result = tool.as_runnable().unwrap().run(ctx(), args).await.unwrap();
    eprintln!("result: {result:?}");
    let status = result["status"].as_u64().unwrap();
    assert!((200..300).contains(&status), "{result:?}");
}
