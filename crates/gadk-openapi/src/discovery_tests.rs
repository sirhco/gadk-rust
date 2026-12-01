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

//! Unit tests of the Discovery-to-OpenAPI conversion.

use serde_json::{Value, json};

use super::convert;
use crate::error::Error;
use crate::operation::SkippedOperation;
use crate::spec::OpenApiSpec;

/// A small Discovery document covering every mapping rule.
pub(crate) fn things() -> Value {
    json!({
        "kind": "discovery#restDescription",
        "name": "things",
        "version": "v1",
        "title": "Things API",
        "description": "Manages things.",
        "rootUrl": "https://things.googleapis.com/",
        "servicePath": "things/v1/",
        "parameters": {
            "alt": {"type": "string", "location": "query"},
            "fields": {"type": "string", "location": "query"},
            "key": {"type": "string", "location": "query"}
        },
        "methods": {
            "ping": {"id": "things.ping", "path": "ping", "httpMethod": "GET"}
        },
        "resources": {
            "projects": {
                "methods": {
                    "get": {
                        "id": "things.projects.get",
                        "path": "v1/{+name}",
                        "flatPath": "v1/projects/{projectsId}",
                        "httpMethod": "GET",
                        "description": "Gets a project.",
                        "parameters": {
                            "name": {"type": "string", "location": "path", "required": true,
                                     "pattern": "^projects/[^/]+$"},
                            "view": {"type": "string", "location": "query",
                                     "enum": ["BASIC", "FULL"], "default": "BASIC"}
                        },
                        "response": {"$ref": "Project"}
                    }
                },
                "resources": {
                    "things": {
                        "methods": {
                            "list": {
                                "id": "things.projects.things.list",
                                "path": "projects/{projectId}/things",
                                "httpMethod": "GET",
                                "parameters": {
                                    "projectId": {"type": "string", "location": "path",
                                                  "required": true,
                                                  "description": "The project."},
                                    "tag": {"type": "string", "location": "query",
                                            "repeated": true},
                                    "maxResults": {"type": "integer", "format": "uint32",
                                                   "location": "query", "default": "10",
                                                   "minimum": "0"},
                                    "all": {"type": "boolean", "location": "query",
                                            "default": "false"}
                                },
                                "response": {"$ref": "ThingList"}
                            },
                            "insert": {
                                "id": "things.projects.things.insert",
                                "path": "projects/{projectId}/things",
                                "httpMethod": "POST",
                                "parameters": {
                                    "projectId": {"type": "string", "location": "path",
                                                  "required": true}
                                },
                                "request": {"$ref": "Thing"},
                                "response": {"$ref": "Thing"},
                                "mediaUpload": {"accept": ["*/*"]}
                            },
                            "delete": {
                                "id": "things.projects.things.delete",
                                "path": "projects/{projectId}/things/{thingId}",
                                "httpMethod": "DELETE",
                                "parameters": {
                                    "projectId": {"type": "string", "location": "path",
                                                  "required": true},
                                    "thingId": {"type": "string", "location": "path",
                                                "required": true}
                                }
                            }
                        }
                    }
                }
            },
            "zones": {
                "methods": {
                    "fetch": {"id": "things.zones.fetch", "path": "zones/{zone}",
                              "httpMethod": "GET",
                              "parameters": {"zone": {"type": "string", "location": "path",
                                                      "required": true}}},
                    "get": {"id": "things.zones.get", "path": "zones/{zone}",
                            "httpMethod": "GET",
                            "parameters": {"zone": {"type": "string", "location": "path",
                                                    "required": true}}},
                    "move": {"id": "things.zones.move", "path": "v1/{+zone}:move",
                             "httpMethod": "POST"},
                    "upload": {"id": "things.zones.upload", "path": "zones/{zone}/upload",
                               "httpMethod": "POST",
                               "parameters": {
                                   "zone": {"type": "string", "location": "path",
                                            "required": true},
                                   "data": {"type": "string", "location": "form"}
                               }}
                }
            }
        },
        "schemas": {
            "Project": {
                "id": "Project", "type": "object",
                "properties": {
                    "projectId": {"type": "string"},
                    "labels": {"type": "object",
                               "additionalProperties": {"type": "string"}},
                    "meta": {"type": "any", "description": "Free-form."},
                    "raw": {"type": "any"}
                }
            },
            "Thing": {
                "id": "Thing", "type": "object", "description": "A thing.",
                "properties": {
                    "id": {"type": "string", "readOnly": true,
                           "annotations": {"required": ["things.insert"]}},
                    "size": {"type": "string", "format": "int64", "minimum": "1",
                             "maximum": "x"},
                    "active": {"type": "boolean", "default": "true"},
                    "weight": {"type": "number", "default": "abc"},
                    "parts": {"type": "array",
                              "items": {"$ref": "Thing", "description": "dropped"}},
                    "kind": {"type": "string", "enum": ["A", "B"],
                             "enumDescriptions": ["a", "b"], "deprecated": true}
                }
            },
            "ThingList": {
                "id": "ThingList", "type": "object",
                "properties": {
                    "items": {"type": "array", "items": {"$ref": "Thing"}},
                    "nextPageToken": {"type": "string"}
                }
            }
        }
    })
}

fn converted() -> super::Converted {
    convert(&things()).unwrap()
}

fn op<'a>(doc: &'a Value, path: &str, method: &str) -> &'a Value {
    &doc["paths"][path][method]
}

fn parse_message(err: Error) -> String {
    match err {
        Error::Parse { message } => message,
        other => panic!("want Parse, got {other:?}"),
    }
}

#[test]
fn not_a_discovery_document_is_a_parse_error() {
    for doc in [
        json!([1]),
        json!({"kind": "discovery#other", "rootUrl": "https://x/"}),
        json!({"kind": "discovery#restDescription"}),
        json!({"kind": "discovery#restDescription", "rootUrl": 7}),
    ] {
        let err = convert(&doc).err().unwrap();
        assert_eq!(
            parse_message(err),
            "not a Google Discovery REST description"
        );
    }
}

#[test]
fn from_discovery_rejects_non_json_and_reports_version_3_0_3() {
    let message = parse_message(OpenApiSpec::from_discovery("kind: x").unwrap_err());
    assert!(message.starts_with("invalid JSON: "), "{message}");
    let spec = OpenApiSpec::from_discovery(&things().to_string()).unwrap();
    assert_eq!(spec.version(), "3.0.3");
    assert_eq!(spec.document(), &converted().doc);
}

#[test]
fn info_and_servers() {
    let doc = converted().doc;
    assert_eq!(
        doc["info"],
        json!({"title": "Things API", "version": "v1", "description": "Manages things."})
    );
    assert_eq!(
        doc["servers"],
        json!([{"url": "https://things.googleapis.com/things/v1/"}])
    );
    let mut bare = things();
    bare.as_object_mut().unwrap().remove("servicePath");
    bare.as_object_mut().unwrap().remove("title");
    let doc = convert(&bare).unwrap().doc;
    assert_eq!(
        doc["servers"],
        json!([{"url": "https://things.googleapis.com/"}])
    );
    assert_eq!(doc["info"]["title"], "things");
}

#[test]
fn operations_follow_the_method_walk_and_drop_the_api_name() {
    let c = converted();
    assert_eq!(
        c.order,
        vec![
            ("/ping".to_string(), vec!["get".to_string()]),
            (
                "/v1/projects/{projectsId}".to_string(),
                vec!["get".to_string()]
            ),
            (
                "/projects/{projectId}/things/{thingId}".to_string(),
                vec!["delete".to_string()]
            ),
            (
                "/projects/{projectId}/things".to_string(),
                vec!["post".to_string(), "get".to_string()]
            ),
            ("/zones/{zone}".to_string(), vec!["get".to_string()]),
            ("/zones/{zone}/upload".to_string(), vec!["post".to_string()]),
        ]
    );
    assert_eq!(op(&c.doc, "/ping", "get")["operationId"], "ping");
    assert_eq!(
        op(&c.doc, "/projects/{projectId}/things", "get")["operationId"],
        "projects.things.list"
    );
    let mut no_dot = things();
    no_dot["methods"]["ping"]["id"] = json!("ping");
    assert_eq!(
        op(&convert(&no_dot).unwrap().doc, "/ping", "get")["operationId"],
        "ping"
    );
    assert_eq!(
        op(&c.doc, "/v1/projects/{projectsId}", "get")["description"],
        "Gets a project."
    );
    assert!(op(&c.doc, "/ping", "get").get("summary").is_none());
}

#[test]
fn reserved_paths_use_flat_path_segments_and_unmappable_methods_are_skipped() {
    let c = converted();
    assert_eq!(
        op(&c.doc, "/v1/projects/{projectsId}", "get")["parameters"],
        json!([
            {"name": "projectsId", "in": "path", "required": true,
             "description": "The `{projectsId}` segment of `v1/projects/{projectsId}`.",
             "schema": {"type": "string"}},
            {"name": "view", "in": "query", "required": false,
             "schema": {"type": "string", "enum": ["BASIC", "FULL"], "default": "BASIC"}}
        ])
    );
    assert_eq!(
        c.skipped,
        vec![
            SkippedOperation::new(
                "GET",
                "/zones/{zone}",
                "same path and method as zones.fetch"
            ),
            SkippedOperation::new(
                "POST",
                "/v1/{+zone}:move",
                "reserved expansion path without flatPath"
            ),
        ]
    );
}

#[test]
fn parameters_map_and_api_wide_parameters_are_dropped() {
    let c = converted();
    assert_eq!(
        op(&c.doc, "/projects/{projectId}/things", "get")["parameters"],
        json!([
            {"name": "all", "in": "query", "required": false,
             "schema": {"type": "boolean", "default": false}},
            {"name": "maxResults", "in": "query", "required": false,
             "schema": {"type": "integer", "format": "uint32", "default": 10}},
            {"name": "projectId", "in": "path", "required": true,
             "description": "The project.", "schema": {"type": "string"}},
            {"name": "tag", "in": "query", "required": false,
             "schema": {"type": "array", "items": {"type": "string"}}}
        ])
    );
    assert_eq!(
        op(&c.doc, "/zones/{zone}/upload", "post")["parameters"][0],
        json!({"name": "data", "in": "form", "required": false, "schema": {"type": "string"}})
    );
    let text = c.doc.to_string();
    for name in ["\"alt\"", "\"fields\"", "\"key\""] {
        assert!(!text.contains(name), "{name} leaked into {text}");
    }
}

#[test]
fn schemas_and_bodies_convert() {
    let c = converted();
    let schemas = &c.doc["components"]["schemas"];
    assert_eq!(
        schemas["Project"],
        json!({"type": "object", "properties": {
            "projectId": {"type": "string"},
            "labels": {"type": "object", "additionalProperties": {"type": "string"}},
            "meta": {"description": "Free-form."},
            "raw": {}
        }})
    );
    assert_eq!(
        schemas["Thing"],
        json!({"type": "object", "description": "A thing.", "properties": {
            "id": {"type": "string"},
            "size": {"type": "string", "format": "int64", "minimum": 1},
            "active": {"type": "boolean", "default": true},
            "weight": {"type": "number"},
            "parts": {"type": "array", "items": {"$ref": "#/components/schemas/Thing"}},
            "kind": {"type": "string", "enum": ["A", "B"]}
        }})
    );
    let insert = op(&c.doc, "/projects/{projectId}/things", "post");
    assert_eq!(
        insert["requestBody"],
        json!({"required": true, "content": {"application/json": {
            "schema": {"$ref": "#/components/schemas/Thing"}}}})
    );
    assert_eq!(
        insert["responses"],
        json!({"200": {"description": "OK", "content": {"application/json": {
            "schema": {"$ref": "#/components/schemas/Thing"}}}}})
    );
    assert_eq!(
        op(&c.doc, "/projects/{projectId}/things/{thingId}", "delete")["responses"],
        json!({"200": {"description": "OK"}})
    );
}

#[test]
fn methods_with_no_or_an_unsupported_http_method_are_skipped() {
    let mut doc = things();
    doc["methods"]["ping"]
        .as_object_mut()
        .unwrap()
        .remove("httpMethod");
    doc["resources"]["zones"]["methods"]["move"]["httpMethod"] = json!("Connect");
    doc["resources"]["zones"]["methods"]["upload"]["httpMethod"] = json!("trace");
    doc["resources"]["projects"]["methods"]["get"]["httpMethod"] = json!("get");
    let c = convert(&doc).unwrap();
    assert_eq!(
        c.skipped,
        vec![
            SkippedOperation::new("*", "/ping", "no httpMethod"),
            SkippedOperation::new(
                "GET",
                "/zones/{zone}",
                "same path and method as zones.fetch"
            ),
            SkippedOperation::new(
                "CONNECT",
                "/v1/{+zone}:move",
                "unsupported HTTP method \"CONNECT\""
            ),
            SkippedOperation::new(
                "TRACE",
                "/zones/{zone}/upload",
                "unsupported HTTP method \"TRACE\""
            ),
        ]
    );
    assert!(c.doc["paths"].get("/ping").is_none());
    assert!(c.doc["paths"].get("/zones/{zone}/upload").is_none());
    assert_eq!(
        op(&c.doc, "/v1/projects/{projectsId}", "get")["operationId"],
        "projects.get"
    );
}

#[test]
fn a_duplicate_of_a_method_without_an_id_names_its_method_and_path() {
    let mut doc = things();
    doc["resources"]["zones"]["methods"]["fetch"]
        .as_object_mut()
        .unwrap()
        .remove("id");
    let c = convert(&doc).unwrap();
    assert_eq!(
        c.skipped[0],
        SkippedOperation::new(
            "GET",
            "/zones/{zone}",
            "same path and method as GET /zones/{zone}"
        )
    );
}
