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

//! Unit tests of connector tool names, descriptions and parameter schemas.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::json;

use super::*;

const LIST_TEXT: &str = "Returns the list of Issues data. If the page token was available in \
    the response, let users know there are more records available. Ask if the user wants to \
    fetch the next page of results. When passing filter use the following format: \
    `field_name1='value1' AND field_name2='value2'`.";

#[test]
fn entity_ops_parse_exact_upper_case_names_in_a_fixed_order() {
    assert_eq!(
        EntityOp::ALL.map(EntityOp::as_str),
        ["LIST", "GET", "CREATE", "UPDATE", "DELETE"]
    );
    for op in EntityOp::ALL {
        assert_eq!(EntityOp::parse(op.as_str()), Some(op));
    }
    assert_eq!(EntityOp::parse("list"), None);
    assert_eq!(EntityOp::parse("PATCH"), None);
    assert_eq!(
        EntityOp::ALL.map(EntityOp::operation),
        [
            "LIST_ENTITIES",
            "GET_ENTITY",
            "CREATE_ENTITY",
            "UPDATE_ENTITY",
            "DELETE_ENTITY"
        ]
    );
    assert_eq!(
        EntityOp::ALL.map(EntityOp::mutating),
        [false, false, true, true, true]
    );
}

#[test]
fn tool_names_are_snake_case() {
    assert_eq!(entity_tool_name(EntityOp::List, "Issues"), "list_issues");
    assert_eq!(
        entity_tool_name(EntityOp::Get, "IssueTypes"),
        "get_issue_types"
    );
    assert_eq!(
        entity_tool_name(EntityOp::Delete, "Issues"),
        "delete_issues"
    );
    assert_eq!(
        action_tool_name("Execute Custom Query"),
        "execute_custom_query"
    );
    assert_eq!(action_tool_name("!!"), "");
}

#[test]
fn entity_descriptions_use_the_fixed_texts() {
    assert_eq!(
        entity_description(EntityOp::List, "Issues", None),
        LIST_TEXT
    );
    assert_eq!(
        entity_description(EntityOp::Get, "Issues", None),
        "Returns the details of the Issues."
    );
    assert_eq!(
        entity_description(EntityOp::Create, "Issues", None),
        "Creates a new Issues."
    );
    assert_eq!(
        entity_description(EntityOp::Update, "Issues", None),
        "Updates the Issues."
    );
    assert_eq!(
        entity_description(EntityOp::Delete, "Issues", None),
        "Deletes the Issues."
    );
    assert_eq!(
        entity_description(EntityOp::Get, "Issues", Some("Only project ABC.")),
        "Returns the details of the Issues.\n\nOnly project ABC."
    );
}

#[test]
fn action_descriptions_add_the_schema_text_query_guidance_and_instructions() {
    assert_eq!(
        action_description("SendMessage", "", None),
        "Use this tool to execute SendMessage"
    );
    assert_eq!(
        action_description("SendMessage", "Sends a message.", Some("Be brief.")),
        "Use this tool to execute SendMessage Sends a message.\n\nBe brief."
    );
    assert_eq!(
        action_description("ExecuteCustomQuery", "", None),
        "Use this tool to execute ExecuteCustomQuery Use pageSize = 50 and timeout = 120 until \
         user specifies a different value otherwise. If user provides a query in natural \
         language, convert it to SQL query and then execute it using the tool."
    );
}

#[test]
fn entity_parameters_declare_only_the_model_fields() {
    let schema = json!({"type": "object", "properties": {"title": {"type": "string"}}});
    assert_eq!(
        entity_parameters(EntityOp::List, &schema),
        json!({"type": "object", "properties": {
            "filterClause": {"type": "string"},
            "pageSize": {"type": "integer"},
            "pageToken": {"type": "string"},
            "sortByColumns": {"type": "array", "items": {"type": "string"}},
        }})
    );
    assert_eq!(
        entity_parameters(EntityOp::Get, &schema),
        json!({"type": "object", "properties": {"entityId": {"type": "string"}},
               "required": ["entityId"]})
    );
    assert_eq!(
        entity_parameters(EntityOp::Create, &schema),
        json!({"type": "object", "properties": {"connectorInputPayload": schema},
               "required": ["connectorInputPayload"]})
    );
    assert_eq!(
        entity_parameters(EntityOp::Update, &schema),
        json!({"type": "object", "properties": {
            "connectorInputPayload": schema,
            "entityId": {"type": "string"},
            "filterClause": {"type": "string"},
        }, "required": ["connectorInputPayload"]})
    );
    assert_eq!(
        entity_parameters(EntityOp::Delete, &schema),
        json!({"type": "object", "properties": {
            "entityId": {"type": "string"},
            "filterClause": {"type": "string"},
        }})
    );
}

#[test]
fn action_and_query_parameters() {
    let input = json!({"type": "object", "properties": {"to": {"type": "string"}}});
    assert_eq!(
        action_parameters(&input),
        json!({"type": "object", "properties": {"connectorInputPayload": input},
               "required": ["connectorInputPayload"]})
    );
    assert_eq!(
        query_parameters(),
        json!({"type": "object", "properties": {
            "query": {"type": "string"},
            "pageSize": {"type": "integer"},
            "timeout": {"type": "integer"},
        }, "required": ["query"]})
    );
}

#[test]
fn sanitize_keeps_a_small_keyword_set_at_every_level() {
    let raw = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": "An issue",
        "properties": {
            "id": {"type": ["null", "string", "integer"], "format": "int64", "readOnly": true},
            "kind": {"type": "string", "enum": ["bug", "task"]},
            "tags": {"type": "array", "items": {"$ref": "#/defs/tag", "type": "string"}},
            "count": {"type": ["integer"]},
        },
        "required": ["kind", 7],
        "additionalProperties": false,
    });
    assert_eq!(
        sanitize(&raw),
        json!({
            "type": "object",
            "description": "An issue",
            "properties": {
                "id": {"type": ["string", "null"]},
                "kind": {"type": "string", "enum": ["bug", "task"]},
                "tags": {"type": "array", "items": {"type": "string"}},
                "count": {"type": "integer"},
            },
            "required": ["kind"],
        })
    );
    assert_eq!(sanitize(&json!("not an object")), json!({}));
    assert_eq!(
        sanitize(&json!({"type": ["null"]})),
        json!({"type": "null"})
    );
}
