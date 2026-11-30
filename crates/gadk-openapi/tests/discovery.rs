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
//! The trimmed real BigQuery v2 Discovery document converts and builds a toolset.

use gadk_agent::Context;
use gadk_agent::tool::Toolset;
use gadk_openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset};
use serde_json::json;

const BIGQUERY: &str = include_str!("fixtures/discovery-bigquery-v2.json");

#[tokio::test]
async fn the_bigquery_document_converts_without_skips() {
    let spec = OpenApiSpec::from_discovery(BIGQUERY).unwrap();
    assert!(spec.conversion_skipped().is_empty());
    let toolset = OpenApiToolset::new(&spec, OpenApiConfig::new()).unwrap();
    assert!(
        toolset.skipped_operations().is_empty(),
        "{:?}",
        toolset.skipped_operations()
    );
    let tools = toolset.tools(&Context::builder().build()).await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert!(names.contains(&"tables_get"), "{names:?}");
    let list = tools.iter().find(|t| t.name() == "datasets_list").unwrap();
    let schema = list.declaration().unwrap().parameters_json_schema.unwrap();
    let mut keys: Vec<&String> = schema["properties"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["all", "filter", "maxResults", "pageToken", "projectsId"]
    );
    assert_eq!(schema["required"], json!(["projectsId"]));
}
