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

//! Converts a Google Discovery REST description into an OpenAPI 3.0 document.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::error::Error;
use crate::operation::{METHODS, SkippedOperation};

/// The message of every "this is not a Discovery document" [`Error::Parse`].
const NOT_DISCOVERY: &str = "not a Google Discovery REST description";

/// A reserved expansion method's `flatPath` and its `{name}` segment names, in order.
type FlatPath = (String, Vec<String>);

/// A converted document: the OpenAPI JSON, its paths with their methods in conversion order,
/// and the Discovery methods that did not convert.
pub(crate) struct Converted {
    pub(crate) doc: Value,
    pub(crate) order: Vec<(String, Vec<String>)>,
    pub(crate) skipped: Vec<SkippedOperation>,
}

/// Converts the Discovery REST description `doc` into an OpenAPI `3.0.3` document.
pub(crate) fn convert(doc: &Value) -> Result<Converted, Error> {
    let not_discovery = || Error::Parse {
        message: NOT_DISCOVERY.to_string(),
    };
    let top = doc.as_object().ok_or_else(not_discovery)?;
    if top.get("kind").and_then(Value::as_str) != Some("discovery#restDescription") {
        return Err(not_discovery());
    }
    let root = top
        .get("rootUrl")
        .and_then(Value::as_str)
        .ok_or_else(not_discovery)?;
    let service = top.get("servicePath").and_then(Value::as_str).unwrap_or("");

    let mut info = Map::new();
    let title = top
        .get("title")
        .or_else(|| top.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    info.insert("title".into(), json!(title));
    info.insert(
        "version".into(),
        json!(top.get("version").and_then(Value::as_str).unwrap_or("")),
    );
    if let Some(description) = top.get("description").and_then(Value::as_str) {
        info.insert("description".into(), json!(description));
    }

    let mut methods = Vec::new();
    walk_methods(doc, &mut methods);
    // Each path with its HTTP methods in insertion order (`Map` sorts its keys) and its
    // operations, paths in first-seen order.
    let mut items: Vec<(String, Vec<String>, Map<String, Value>)> = Vec::new();
    let mut owners: HashMap<(String, String), String> = HashMap::new();
    let mut skipped = Vec::new();
    for method in methods {
        let raw_path = method.get("path").and_then(Value::as_str).unwrap_or("");
        let Some(http) = method.get("httpMethod").and_then(Value::as_str) else {
            skipped.push(SkippedOperation::new(
                "*",
                format!("/{raw_path}"),
                "no httpMethod",
            ));
            continue;
        };
        let key = http.to_lowercase();
        if !METHODS.contains(&key.as_str()) {
            let verb = http.to_uppercase();
            skipped.push(SkippedOperation::new(
                verb.clone(),
                format!("/{raw_path}"),
                format!("unsupported HTTP method \"{verb}\""),
            ));
            continue;
        }
        let id = operation_id(method);
        let (path, flat) = match operation_path(method) {
            Ok(mapped) => mapped,
            Err(reason) => {
                skipped.push(SkippedOperation::new(
                    http.to_uppercase(),
                    format!("/{raw_path}"),
                    reason,
                ));
                continue;
            }
        };
        if let Some(first) = owners.get(&(path.clone(), key.clone())) {
            skipped.push(SkippedOperation::new(
                http.to_uppercase(),
                format!("/{raw_path}"),
                format!("same path and method as {first}"),
            ));
            continue;
        }
        let owner = id
            .clone()
            .unwrap_or_else(|| format!("{} /{raw_path}", http.to_uppercase()));
        owners.insert((path.clone(), key.clone()), owner);
        let operation = operation(method, id.as_deref(), flat.as_ref());
        match items.iter_mut().find(|(p, _, _)| *p == path) {
            Some((_, keys, item)) => {
                keys.push(key.clone());
                item.insert(key, operation);
            }
            None => {
                let mut item = Map::new();
                item.insert(key.clone(), operation);
                items.push((path, vec![key], item));
            }
        }
    }

    let order = items
        .iter()
        .map(|(path, keys, _)| (path.clone(), keys.clone()))
        .collect();
    let paths: Map<String, Value> = items
        .into_iter()
        .map(|(path, _, item)| (path, Value::Object(item)))
        .collect();
    let schemas: Map<String, Value> = top
        .get("schemas")
        .and_then(Value::as_object)
        .map(|all| {
            all.iter()
                .map(|(name, s)| (name.clone(), schema(s)))
                .collect()
        })
        .unwrap_or_default();
    let doc = json!({
        "openapi": "3.0.3",
        "info": info,
        "servers": [{"url": format!("{root}{service}")}],
        "paths": paths,
        "components": {"schemas": schemas},
    });
    Ok(Converted {
        doc,
        order,
        skipped,
    })
}

/// Pushes every method of `node`: its own `methods`, then each of its `resources`, recursively,
/// each map in key order.
fn walk_methods<'a>(node: &'a Value, out: &mut Vec<&'a Map<String, Value>>) {
    if let Some(methods) = node.get("methods").and_then(Value::as_object) {
        out.extend(methods.values().filter_map(Value::as_object));
    }
    if let Some(resources) = node.get("resources").and_then(Value::as_object) {
        for resource in resources.values() {
            walk_methods(resource, out);
        }
    }
}

/// The method `id` without its first dot-separated segment (`bigquery.datasets.list` →
/// `datasets.list`); an `id` with no dot is kept whole.
fn operation_id(method: &Map<String, Value>) -> Option<String> {
    let id = method.get("id").and_then(Value::as_str)?;
    Some(id.split_once('.').map_or(id, |(_, rest)| rest).to_string())
}

/// The OpenAPI path of a method and, for a reserved expansion (`{+name}`) path, its
/// `flatPath` with the segment names, or why the method cannot be mapped.
fn operation_path(method: &Map<String, Value>) -> Result<(String, Option<FlatPath>), String> {
    let path = method.get("path").and_then(Value::as_str).unwrap_or("");
    if !path.contains("{+") {
        return Ok((format!("/{path}"), None));
    }
    let Some(flat) = method.get("flatPath").and_then(Value::as_str) else {
        return Err("reserved expansion path without flatPath".to_string());
    };
    Ok((
        format!("/{flat}"),
        Some((flat.to_string(), placeholders(flat))),
    ))
}

/// The `{name}` placeholders of `template`, in order.
fn placeholders(template: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else { break };
        names.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    names
}

/// One OpenAPI operation. `flat` is the `flatPath` and its segment names when the method's
/// own path parameters are replaced by them.
fn operation(method: &Map<String, Value>, id: Option<&str>, flat: Option<&FlatPath>) -> Value {
    let mut op = Map::new();
    if let Some(id) = id {
        op.insert("operationId".into(), json!(id));
    }
    if let Some(description) = method.get("description").and_then(Value::as_str) {
        op.insert("description".into(), json!(description));
    }
    let mut parameters = Vec::new();
    if let Some((flat_path, names)) = flat {
        for name in names {
            parameters.push(json!({
                "name": name,
                "in": "path",
                "required": true,
                "description": format!("The `{{{name}}}` segment of `{flat_path}`."),
                "schema": {"type": "string"},
            }));
        }
    }
    if let Some(own) = method.get("parameters").and_then(Value::as_object) {
        for (name, param) in own {
            let location = param
                .get("location")
                .and_then(Value::as_str)
                .unwrap_or("query");
            if location == "path" && flat.is_some() {
                continue;
            }
            parameters.push(parameter(name, location, param));
        }
    }
    if !parameters.is_empty() {
        op.insert("parameters".into(), Value::Array(parameters));
    }
    if let Some(reference) = schema_ref(method.get("request")) {
        op.insert(
            "requestBody".into(),
            json!({"required": true, "content": {"application/json": {
                "schema": {"$ref": reference}}}}),
        );
    }
    let mut ok = Map::new();
    ok.insert("description".into(), json!("OK"));
    if let Some(reference) = schema_ref(method.get("response")) {
        ok.insert(
            "content".into(),
            json!({"application/json": {"schema": {"$ref": reference}}}),
        );
    }
    op.insert("responses".into(), json!({"200": ok}));
    Value::Object(op)
}

/// `#/components/schemas/<name>` for a `{"$ref": "<name>"}` request or response.
fn schema_ref(body: Option<&Value>) -> Option<String> {
    let name = body?.get("$ref")?.as_str()?;
    Some(format!("#/components/schemas/{name}"))
}

/// One OpenAPI parameter from a Discovery method parameter.
fn parameter(name: &str, location: &str, param: &Value) -> Value {
    let ty = param
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("string");
    let mut schema = Map::new();
    schema.insert("type".into(), json!(ty));
    for key in ["format", "enum"] {
        if let Some(value) = param.get(key) {
            schema.insert(key.into(), value.clone());
        }
    }
    if let Some(default) = param.get("default").and_then(|d| typed_default(ty, d)) {
        schema.insert("default".into(), default);
    }
    let schema = if param.get("repeated") == Some(&Value::Bool(true)) {
        json!({"type": "array", "items": schema})
    } else {
        Value::Object(schema)
    };
    let required = location == "path" || param.get("required") == Some(&Value::Bool(true));
    let mut out = Map::new();
    out.insert("name".into(), json!(name));
    out.insert("in".into(), json!(location));
    out.insert("required".into(), json!(required));
    if let Some(description) = param.get("description").and_then(Value::as_str) {
        out.insert("description".into(), json!(description));
    }
    out.insert("schema".into(), schema);
    Value::Object(out)
}

/// One OpenAPI schema from a Discovery schema, recursively.
fn schema(discovery: &Value) -> Value {
    let Some(fields) = discovery.as_object() else {
        return json!({});
    };
    if let Some(name) = fields.get("$ref").and_then(Value::as_str) {
        return json!({"$ref": format!("#/components/schemas/{name}")});
    }
    let ty = fields.get("type").and_then(Value::as_str);
    let mut out = Map::new();
    if ty == Some("any") {
        if let Some(description) = fields.get("description") {
            out.insert("description".into(), description.clone());
        }
        return Value::Object(out);
    }
    for (key, value) in fields {
        match key.as_str() {
            "type" | "format" | "description" | "enum" | "pattern" => {
                out.insert(key.clone(), value.clone());
            }
            "minimum" | "maximum" => {
                if let Some(number) = number(value) {
                    out.insert(key.clone(), number);
                }
            }
            "default" => {
                if let Some(default) = typed_default(ty.unwrap_or("string"), value) {
                    out.insert(key.clone(), default);
                }
            }
            "properties" => {
                if let Some(properties) = value.as_object() {
                    let converted = properties
                        .iter()
                        .map(|(name, s)| (name.clone(), schema(s)))
                        .collect();
                    out.insert(key.clone(), Value::Object(converted));
                }
            }
            "items" => {
                out.insert(key.clone(), schema(value));
            }
            "additionalProperties" => {
                let converted = if value.is_boolean() {
                    value.clone()
                } else {
                    schema(value)
                };
                out.insert(key.clone(), converted);
            }
            _ => {}
        }
    }
    Value::Object(out)
}

/// A JSON number from a number or a numeric string (Discovery writes bounds as strings).
fn number(value: &Value) -> Option<Value> {
    match value {
        Value::Number(_) => Some(value.clone()),
        Value::String(text) => text.parse::<i64>().map(Value::from).ok().or_else(|| {
            text.parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
        }),
        _ => None,
    }
}

/// A `default` (written as a string by Discovery) converted to the declared type, or `None`
/// when it does not convert.
fn typed_default(ty: &str, value: &Value) -> Option<Value> {
    match (ty, value) {
        ("boolean", Value::Bool(_)) | ("string", Value::String(_)) => Some(value.clone()),
        ("boolean", Value::String(text)) => match text.as_str() {
            "true" => Some(Value::Bool(true)),
            "false" => Some(Value::Bool(false)),
            _ => None,
        },
        ("integer" | "number", _) => number(value),
        _ => None,
    }
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
pub(crate) mod tests;
