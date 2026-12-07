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

//! Unit tests of the connector configuration and its input checks.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use super::*;
use crate::config::OpenApiConfig;

fn base() -> ConnectorConfig {
    ConnectorConfig::new("p", "us-central1", "c").entity_operations("Issues", &[])
}

fn message(result: Result<(), Error>) -> String {
    match result {
        Err(Error::Connector { message }) => message,
        other => panic!("expected Error::Connector, got {other:?}"),
    }
}

#[test]
fn defaults() {
    let c = ConnectorConfig::new("p", "us-central1", "c");
    assert_eq!(c.integration, "ExecuteConnection");
    assert_eq!(c.poll_interval, Duration::from_secs(1));
    assert_eq!(c.poll_timeout, Duration::from_secs(300));
    assert_eq!(DEFAULT_POLL_TIMEOUT, Duration::from_secs(300));
    assert_eq!(c.connectors_endpoint, "https://connectors.googleapis.com");
    assert_eq!(
        c.integrations_url(),
        "https://us-central1-integrations.googleapis.com"
    );
    assert!(c.entities.is_empty() && c.actions.is_empty());
    assert_eq!(c.tool_instructions, None);
    // The default credentials are `gadk_auth::adc(&[])`. A provider has no identity to compare,
    // so this is checked by reading `ConnectorConfig::new`; ADC resolves lazily, so building it
    // here makes no request.
}

#[test]
fn builders_set_their_fields_and_a_repeated_entity_replaces_its_list() {
    let c = ConnectorConfig::new("p", "us-central1", "c")
        .entity_operations("Issues", &["LIST"])
        .entity_operations("Projects", &[])
        .entity_operations("Issues", &["GET", "DELETE"])
        .actions(&["SendMessage"])
        .actions(&["ExecuteCustomQuery"])
        .tool_instructions("Be brief.")
        .integration("MyExec")
        .poll_interval(Duration::from_millis(5))
        .poll_timeout(Duration::from_millis(50))
        .connectors_endpoint("http://127.0.0.1:1")
        .integrations_endpoint("http://127.0.0.1:2/");
    assert_eq!(
        c.entities,
        vec![
            (
                "Issues".to_string(),
                vec!["GET".to_string(), "DELETE".to_string()]
            ),
            ("Projects".to_string(), vec![]),
        ]
    );
    assert_eq!(c.actions, ["SendMessage", "ExecuteCustomQuery"]);
    assert_eq!(c.tool_instructions.as_deref(), Some("Be brief."));
    assert_eq!(c.integration, "MyExec");
    assert_eq!(c.poll_interval, Duration::from_millis(5));
    assert_eq!(c.poll_timeout, Duration::from_millis(50));
    assert_eq!(c.connectors_endpoint, "http://127.0.0.1:1");
    assert_eq!(c.integrations_url(), "http://127.0.0.1:2");
}

#[test]
fn a_valid_config_passes() {
    assert!(base().validate(&OpenApiConfig::new()).is_ok());
    let actions_only = ConnectorConfig::new("p", "us", "c").actions(&["SendMessage"]);
    assert!(actions_only.validate(&OpenApiConfig::new()).is_ok());
}

#[test]
fn bad_inputs_are_connector_errors() {
    let open = OpenApiConfig::new();
    for bad in [
        ConnectorConfig::new("", "us-central1", "c").entity_operations("Issues", &[]),
        ConnectorConfig::new("p/x", "us-central1", "c").entity_operations("Issues", &[]),
        ConnectorConfig::new("p", "", "c").entity_operations("Issues", &[]),
        ConnectorConfig::new("p", "US", "c").entity_operations("Issues", &[]),
        ConnectorConfig::new("p", "evil.com/x", "c").entity_operations("Issues", &[]),
        ConnectorConfig::new("p", "us-central1", "").entity_operations("Issues", &[]),
        ConnectorConfig::new("p", "us-central1", "c/d").entity_operations("Issues", &[]),
        ConnectorConfig::new("p", "us-central1", "c"),
        ConnectorConfig::new("p", "us-central1", "c").entity_operations("", &[]),
        ConnectorConfig::new("p", "us-central1", "c").actions(&[""]),
        ConnectorConfig::new("p", "us-central1", "c").entity_operations("Issues", &["list"]),
        ConnectorConfig::new("p", "us-central1", "c").entity_operations("Issues", &["PATCH"]),
        base().integration(""),
        base().integration("a/b"),
    ] {
        message(bad.validate(&open));
    }
}

#[test]
fn openapi_fields_the_toolset_does_not_use_are_rejected_by_name() {
    let base_url = message(base().validate(&OpenApiConfig::new().base_url("http://x")));
    assert!(base_url.contains("OpenApiConfig::base_url"), "{base_url}");
    assert!(
        base_url.contains("ConnectorConfig::integrations_endpoint"),
        "{base_url}"
    );
    let auth = message(base().validate(&OpenApiConfig::new().auth(gadk_auth::static_token("t"))));
    assert!(auth.contains("OpenApiConfig::auth"), "{auth}");
    assert!(auth.contains("ConnectorConfig::credentials"), "{auth}");
    let key = message(base().validate(&OpenApiConfig::new().query_api_key("k", "v")));
    assert!(key.contains("OpenApiConfig::query_api_key"), "{key}");
    assert!(key.contains("ConnectorConfig::credentials"), "{key}");
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn an_empty_request_picks_every_supported_operation_in_order() {
    let ops =
        select_operations("Issues", &[], &strings(&["DELETE", "GET", "LIST", "OTHER"])).unwrap();
    assert_eq!(ops, [EntityOp::List, EntityOp::Get, EntityOp::Delete]);
}

#[test]
fn requested_operations_keep_their_order_and_must_be_supported() {
    let supported = strings(&["LIST", "GET", "CREATE"]);
    assert_eq!(
        select_operations("Issues", &strings(&["GET", "LIST"]), &supported).unwrap(),
        [EntityOp::Get, EntityOp::List]
    );
    match select_operations("Issues", &strings(&["DELETE"]), &supported) {
        Err(Error::Connector { message }) => {
            assert_eq!(
                message,
                "entity Issues does not support DELETE (supported: LIST, GET, CREATE)"
            );
        }
        other => panic!("{other:?}"),
    }
    match select_operations("Issues", &strings(&["GET"]), &[]) {
        Err(Error::Connector { message }) => {
            assert_eq!(
                message,
                "entity Issues does not support GET (supported: none)"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_entity_with_no_supported_operations_is_an_error() {
    match select_operations("Issues", &[], &[]) {
        Err(Error::Connector { message }) => assert!(message.contains("Issues"), "{message}"),
        other => panic!("{other:?}"),
    }
}
