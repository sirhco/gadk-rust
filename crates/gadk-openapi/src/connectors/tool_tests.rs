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

//! Unit tests of the connector tool's body building, result shaping and the mutating flag.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{Value, json};

use super::*;
use crate::connectors::metadata::ConnectionDetails;
use crate::connectors::schema::EntityOp;

fn details() -> ConnectionDetails {
    ConnectionDetails {
        name: "projects/p/locations/l/connections/c".to_string(),
        service_name: "sd".to_string(),
        host: "h".to_string(),
    }
}

fn entity(op: EntityOp) -> ToolKind {
    ToolKind::Entity {
        entity: "Issues".to_string(),
        op,
    }
}

const FIXED: [(&str, &str); 3] = [
    ("connectionName", "projects/p/locations/l/connections/c"),
    ("serviceName", "sd"),
    ("host", "h"),
];

fn with_fixed(mut body: Value) -> Value {
    for (k, v) in FIXED {
        body[k] = json!(v);
    }
    body
}

#[test]
fn list_body_keeps_its_fields_defaults_page_size_and_fixes_the_rest() {
    let args = json!({
        "filterClause": "a='1'", "pageToken": "t", "sortByColumns": ["a"],
        "connectionName": "evil", "operation": "DELETE_ENTITY", "entity": "Other", "x": 1,
    });
    assert_eq!(
        build_body(&entity(EntityOp::List), &args, &details()),
        with_fixed(json!({
            "filterClause": "a='1'", "pageToken": "t", "sortByColumns": ["a"], "pageSize": 50,
            "operation": "LIST_ENTITIES", "entity": "Issues",
        }))
    );
    assert_eq!(
        build_body(&entity(EntityOp::List), &json!({"pageSize": 5}), &details())["pageSize"],
        json!(5)
    );
}

#[test]
fn entity_bodies_for_get_create_update_and_delete() {
    let d = details();
    assert_eq!(
        build_body(
            &entity(EntityOp::Get),
            &json!({"entityId": "7", "filterClause": "x"}),
            &d
        ),
        with_fixed(json!({"entityId": "7", "operation": "GET_ENTITY", "entity": "Issues"}))
    );
    assert_eq!(
        build_body(
            &entity(EntityOp::Create),
            &json!({"connectorInputPayload": {"a": 1}}),
            &d
        ),
        with_fixed(
            json!({"connectorInputPayload": {"a": 1}, "operation": "CREATE_ENTITY",
                          "entity": "Issues"})
        )
    );
    assert_eq!(
        build_body(
            &entity(EntityOp::Update),
            &json!({"connectorInputPayload": {"a": 1}, "entityId": "7", "filterClause": "f"}),
            &d
        ),
        with_fixed(json!({"connectorInputPayload": {"a": 1}, "entityId": "7",
                          "filterClause": "f", "operation": "UPDATE_ENTITY",
                          "entity": "Issues"}))
    );
    assert_eq!(
        build_body(&entity(EntityOp::Delete), &json!({"entityId": "7"}), &d),
        with_fixed(json!({"entityId": "7", "operation": "DELETE_ENTITY", "entity": "Issues"}))
    );
}

#[test]
fn action_and_query_bodies() {
    let d = details();
    let action = ToolKind::Action {
        action: "SendMessage".to_string(),
    };
    assert_eq!(
        build_body(
            &action,
            &json!({"connectorInputPayload": {"to": "a"}, "action": "x"}),
            &d
        ),
        with_fixed(
            json!({"connectorInputPayload": {"to": "a"}, "operation": "EXECUTE_ACTION",
                          "action": "SendMessage"})
        )
    );
    assert_eq!(
        build_body(&ToolKind::Query, &json!({"query": "select 1"}), &d),
        with_fixed(json!({"query": "select 1", "pageSize": 50, "timeout": 120,
                          "operation": "EXECUTE_QUERY", "action": "ExecuteCustomQuery"}))
    );
    assert_eq!(
        build_body(&ToolKind::Query, &json!("not an object"), &d),
        with_fixed(
            json!({"pageSize": 50, "timeout": 120, "operation": "EXECUTE_QUERY",
                          "action": "ExecuteCustomQuery"})
        )
    );
}

#[test]
fn only_list_and_get_are_not_mutating() {
    assert!(!entity(EntityOp::List).mutating());
    assert!(!entity(EntityOp::Get).mutating());
    assert!(entity(EntityOp::Create).mutating());
    assert!(entity(EntityOp::Update).mutating());
    assert!(entity(EntityOp::Delete).mutating());
    assert!(
        ToolKind::Action {
            action: "A".to_string()
        }
        .mutating()
    );
    assert!(ToolKind::Query.mutating());
}

fn shaped(status: u16, body: &[u8], truncated: bool, json: bool) -> Value {
    Value::Object(shape_result(status, body, truncated, json, "HINT"))
}

#[test]
fn success_reads_output_parameters_then_the_top_level() {
    assert_eq!(
        shaped(
            200,
            concat!(
                r#"{"executionId":"e","outputParameters":"#,
                r#"{"connectorOutputPayload":[1],"nextPageToken":"n"}}"#
            )
            .as_bytes(),
            false,
            true
        ),
        json!({"result": [1], "nextPageToken": "n"})
    );
    assert_eq!(
        shaped(
            200,
            br#"{"connectorOutputPayload":{"a":1},"nextPageToken":""}"#,
            false,
            false
        ),
        json!({"result": {"a": 1}})
    );
    assert_eq!(
        shaped(200, br#"{"outputParameters":{}}"#, false, true),
        json!({"result": null})
    );
}

#[test]
fn other_successes_use_the_status_body_shape() {
    assert_eq!(
        shaped(200, b"[1,2]", false, true),
        json!({"status": 200, "body": [1, 2]})
    );
    assert_eq!(
        shaped(200, br#"{"connectorOutputPayload":"#, true, true),
        json!({"status": 200, "body": "{\"connectorOutputPayload\":", "truncated": true})
    );
}

#[test]
fn failures_carry_status_error_and_a_404_hint() {
    assert_eq!(
        shaped(500, br#"{"error":{"message":"boom"}}"#, false, true),
        json!({"status": 500, "error": {"error": {"message": "boom"}}})
    );
    assert_eq!(
        shaped(403, b"denied", false, false),
        json!({"status": 403, "error": "denied"})
    );
    assert_eq!(
        shaped(404, b"", false, false),
        json!({"status": 404, "error": "", "hint": "HINT"})
    );
}

#[test]
fn the_allowlist_matches_the_parameter_schema_of_every_kind() {
    use crate::connectors::schema;

    let mut cases: Vec<(ToolKind, Value)> = EntityOp::ALL
        .iter()
        .map(|op| (entity(*op), schema::entity_parameters(*op, &json!({}))))
        .collect();
    cases.push((
        ToolKind::Action {
            action: "A".to_string(),
        },
        schema::action_parameters(&json!({})),
    ));
    cases.push((ToolKind::Query, schema::query_parameters()));
    for (kind, params) in cases {
        let mut allowed: Vec<String> = kind.allowed().iter().map(|s| s.to_string()).collect();
        allowed.sort();
        let mut keys: Vec<String> = params["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        keys.sort();
        assert_eq!(allowed, keys, "{kind:?}");
    }
}
