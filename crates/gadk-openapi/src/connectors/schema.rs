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

//! Connector tool names, descriptions and parameter schemas.

use serde_json::{Map, Value, json};

use crate::operation::snake_case;

/// The action that gets the query tool.
pub(crate) const QUERY_ACTION: &str = "ExecuteCustomQuery";

/// One entity operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntityOp {
    List,
    Get,
    Create,
    Update,
    Delete,
}

impl EntityOp {
    /// Every operation, in the order tools are built.
    pub(crate) const ALL: [EntityOp; 5] = [
        EntityOp::List,
        EntityOp::Get,
        EntityOp::Create,
        EntityOp::Update,
        EntityOp::Delete,
    ];

    /// The operation named exactly `LIST`, `GET`, `CREATE`, `UPDATE` or `DELETE`.
    pub(crate) fn parse(name: &str) -> Option<EntityOp> {
        EntityOp::ALL.into_iter().find(|op| op.as_str() == name)
    }

    /// The name callers and the Connectors API use.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            EntityOp::List => "LIST",
            EntityOp::Get => "GET",
            EntityOp::Create => "CREATE",
            EntityOp::Update => "UPDATE",
            EntityOp::Delete => "DELETE",
        }
    }

    /// The `operation` value of the execute request.
    pub(crate) fn operation(self) -> &'static str {
        match self {
            EntityOp::List => "LIST_ENTITIES",
            EntityOp::Get => "GET_ENTITY",
            EntityOp::Create => "CREATE_ENTITY",
            EntityOp::Update => "UPDATE_ENTITY",
            EntityOp::Delete => "DELETE_ENTITY",
        }
    }

    /// The tool name's leading word.
    pub(crate) fn verb(self) -> &'static str {
        match self {
            EntityOp::List => "list",
            EntityOp::Get => "get",
            EntityOp::Create => "create",
            EntityOp::Update => "update",
            EntityOp::Delete => "delete",
        }
    }

    /// Whether the operation changes data (everything but LIST and GET).
    pub(crate) fn mutating(self) -> bool {
        !matches!(self, EntityOp::List | EntityOp::Get)
    }
}

/// `{verb}_{snake_case(entity)}`.
pub(crate) fn entity_tool_name(op: EntityOp, entity: &str) -> String {
    format!("{}_{}", op.verb(), snake_case(entity))
}

/// `snake_case(display_name)`; empty when the name has no ASCII letters or digits.
pub(crate) fn action_tool_name(display_name: &str) -> String {
    snake_case(display_name)
}

/// `text`, followed by a blank line and `instructions` when they are set.
fn with_instructions(text: String, instructions: Option<&str>) -> String {
    match instructions {
        Some(instructions) => format!("{text}\n\n{instructions}"),
        None => text,
    }
}

/// The description of an entity tool.
pub(crate) fn entity_description(op: EntityOp, entity: &str, instructions: Option<&str>) -> String {
    let text = match op {
        EntityOp::List => format!(
            "Returns the list of {entity} data. If the page token was available in the \
             response, let users know there are more records available. Ask if the user wants \
             to fetch the next page of results. When passing filter use the following format: \
             `field_name1='value1' AND field_name2='value2'`."
        ),
        EntityOp::Get => format!("Returns the details of the {entity}."),
        EntityOp::Create => format!("Creates a new {entity}."),
        EntityOp::Update => format!("Updates the {entity}."),
        EntityOp::Delete => format!("Deletes the {entity}."),
    };
    with_instructions(text, instructions)
}

/// The description of an action tool (the query tool for [`QUERY_ACTION`]).
pub(crate) fn action_description(
    action: &str,
    description: &str,
    instructions: Option<&str>,
) -> String {
    let mut text = format!("Use this tool to execute {action}");
    if !description.is_empty() {
        text.push(' ');
        text.push_str(description);
    }
    if action == QUERY_ACTION {
        text.push_str(
            " Use pageSize = 50 and timeout = 120 until user specifies a different value \
             otherwise. If user provides a query in natural language, convert it to SQL query \
             and then execute it using the tool.",
        );
    }
    with_instructions(text, instructions)
}

/// `{"type": "object", "properties": …}`, plus `"required"` when it is not empty.
fn object(properties: Value, required: &[&str]) -> Value {
    let mut schema = json!({"type": "object", "properties": properties});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

/// The parameters of an entity tool; `json_schema` is the entity's schema.
pub(crate) fn entity_parameters(op: EntityOp, json_schema: &Value) -> Value {
    let string = json!({"type": "string"});
    match op {
        EntityOp::List => object(
            json!({
                "filterClause": string,
                "pageSize": {"type": "integer"},
                "pageToken": string,
                "sortByColumns": {"type": "array", "items": string},
            }),
            &[],
        ),
        EntityOp::Get => object(json!({"entityId": string}), &["entityId"]),
        EntityOp::Create => object(
            json!({"connectorInputPayload": sanitize(json_schema)}),
            &["connectorInputPayload"],
        ),
        EntityOp::Update => object(
            json!({
                "connectorInputPayload": sanitize(json_schema),
                "entityId": string,
                "filterClause": string,
            }),
            &["connectorInputPayload"],
        ),
        EntityOp::Delete => object(json!({"entityId": string, "filterClause": string}), &[]),
    }
}

/// The parameters of an action tool other than the query tool.
pub(crate) fn action_parameters(input_schema: &Value) -> Value {
    object(
        json!({"connectorInputPayload": sanitize(input_schema)}),
        &["connectorInputPayload"],
    )
}

/// The parameters of the query tool.
pub(crate) fn query_parameters() -> Value {
    object(
        json!({
            "query": {"type": "string"},
            "pageSize": {"type": "integer"},
            "timeout": {"type": "integer"},
        }),
        &["query"],
    )
}

/// `schema` with only `type`, `description`, `properties`, `items`, `required` (strings) and
/// `enum`, at every level. A `type` list keeps its first non-`null` entry, followed by `"null"`
/// when the list had it. A schema with `properties` and no `type` gets `"type": "object"`. A
/// value that is not an object is `{}`.
pub(crate) fn sanitize(schema: &Value) -> Value {
    let Some(source) = schema.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    if let Some(kind) = source.get("type").and_then(sanitize_type) {
        out.insert("type".to_string(), kind);
    }
    if let Some(Value::String(text)) = source.get("description") {
        out.insert("description".to_string(), Value::String(text.clone()));
    }
    if let Some(Value::Object(properties)) = source.get("properties") {
        let properties = properties
            .iter()
            .map(|(name, value)| (name.clone(), sanitize(value)))
            .collect();
        out.insert("properties".to_string(), Value::Object(properties));
    }
    if let Some(items) = source.get("items").filter(|items| items.is_object()) {
        out.insert("items".to_string(), sanitize(items));
    }
    if let Some(Value::Array(required)) = source.get("required") {
        let required = required.iter().filter(|v| v.is_string()).cloned().collect();
        out.insert("required".to_string(), Value::Array(required));
    }
    if let Some(Value::Array(values)) = source.get("enum") {
        out.insert("enum".to_string(), Value::Array(values.clone()));
    }
    if !out.contains_key("type") && out.contains_key("properties") {
        out.insert("type".to_string(), json!("object"));
    }
    Value::Object(out)
}

fn sanitize_type(kind: &Value) -> Option<Value> {
    match kind {
        Value::String(_) => Some(kind.clone()),
        Value::Array(list) => {
            let nullable = list.iter().any(|v| v == "null");
            let first = list.iter().filter_map(Value::as_str).find(|t| *t != "null");
            match (first, nullable) {
                (Some(first), true) => Some(json!([first, "null"])),
                (Some(first), false) => Some(json!(first)),
                (None, true) => Some(json!("null")),
                (None, false) => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "schema_tests.rs"]
mod tests;
