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
//! Live check: a spec registered in Google API Hub, read with Application Default Credentials.

use gadk_agent::tool::Toolset;
use gadk_agent::{Context, ContextDelta};
use gadk_openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset};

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
#[ignore = "needs GADK_OPENAPI_APIHUB_RESOURCE and ADC"]
async fn live_api_hub_spec_builds_tools() {
    let Ok(resource) = std::env::var("GADK_OPENAPI_APIHUB_RESOURCE") else {
        eprintln!("GADK_OPENAPI_APIHUB_RESOURCE is not set; skipping");
        return;
    };
    let spec = OpenApiSpec::fetch_api_hub(&resource, gadk_auth::adc(&[]))
        .await
        .unwrap();
    let toolset = OpenApiToolset::new(&spec, OpenApiConfig::new()).unwrap();
    let tools = toolset.tools(&ctx()).await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
    eprintln!("API Hub {resource}: {} tools {names:?}", tools.len());
    assert!(!tools.is_empty());
}
