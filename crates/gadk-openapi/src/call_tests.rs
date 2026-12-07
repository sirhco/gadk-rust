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

//! Unit tests of the shared call plumbing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use gadk_agent::tool::ConfirmationProvider;
use gadk_agent::{Context, ContextDelta, ToolError};
use gadk_session::ToolConfirmation;
use serde_json::json;

use super::{check_confirmation, confirmation_required, status_body};
use crate::config::RequireConfirmation;

fn ctx(confirmation: Option<ToolConfirmation>) -> Context {
    Context::builder()
        .invocation_id("inv-1")
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some("fc-1".into()),
            tool_confirmation: Some(confirmation),
            actions: Some(Default::default()),
            ..Default::default()
        })
}

fn answer(confirmed: bool) -> Option<ToolConfirmation> {
    Some(ToolConfirmation {
        confirmed,
        ..Default::default()
    })
}

#[test]
fn no_answer_and_not_required_runs() {
    assert!(check_confirmation(&ctx(None), "t", || false).is_ok());
}

#[test]
fn no_answer_and_required_asks_with_the_hint() {
    let ctx = ctx(None);
    let err = check_confirmation(&ctx, "delete_pet", || true).unwrap_err();
    assert!(matches!(err, ToolError::ConfirmationRequired), "{err:?}");
    let actions = ctx.actions();
    assert_eq!(
        actions
            .requested_tool_confirmations
            .get("fc-1")
            .map(|c| c.hint.as_str()),
        Some(
            "Please approve or reject the tool call delete_pet() by responding with a \
             FunctionResponse with an expected ToolConfirmation payload."
        )
    );
}

#[test]
fn a_confirmed_answer_runs_without_asking_the_predicate() {
    let asked = Cell::new(false);
    let result = check_confirmation(&ctx(answer(true)), "t", || {
        asked.set(true);
        true
    });
    assert!(result.is_ok());
    assert!(!asked.get());
}

#[test]
fn a_rejected_answer_is_rejected() {
    let err = check_confirmation(&ctx(answer(false)), "t", || true).unwrap_err();
    assert!(matches!(err, ToolError::ConfirmationRejected), "{err:?}");
}

#[test]
fn status_body_shapes_json_text_empty_and_truncated() {
    assert_eq!(
        serde_json::Value::Object(status_body(200, br#"{"a":1}"#, false, true)),
        json!({"status": 200, "body": {"a": 1}})
    );
    assert_eq!(
        serde_json::Value::Object(status_body(200, b"plain", false, false)),
        json!({"status": 200, "body": "plain"})
    );
    assert_eq!(
        serde_json::Value::Object(status_body(204, b"", false, true)),
        json!({"status": 204, "body": null})
    );
    assert_eq!(
        serde_json::Value::Object(status_body(200, b"{\"a\":", true, true)),
        json!({"status": 200, "body": "{\"a\":", "truncated": true})
    );
    assert_eq!(
        serde_json::Value::Object(status_body(200, b"not json", false, true)),
        json!({"status": 200, "body": "not json"})
    );
}

#[test]
fn a_provider_overrides_the_policy_and_sees_the_name_and_args() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let provider: ConfirmationProvider = Arc::new(move |name: &str, args: &serde_json::Value| {
        log.lock().unwrap().push((name.to_string(), args.clone()));
        true
    });
    let args = json!({"a": 1});
    assert!(confirmation_required(
        Some(&provider),
        RequireConfirmation::Never,
        "t",
        &args,
        false
    ));
    let no: ConfirmationProvider = Arc::new(|_: &str, _: &serde_json::Value| false);
    assert!(!confirmation_required(
        Some(&no),
        RequireConfirmation::Always,
        "t",
        &args,
        true
    ));
    assert_eq!(
        *seen.lock().unwrap(),
        vec![("t".to_string(), json!({"a": 1}))]
    );
}

#[test]
fn without_a_provider_the_policy_decides() {
    let args = json!({});
    let rule = |policy, mutating| confirmation_required(None, policy, "t", &args, mutating);
    assert!(rule(RequireConfirmation::Mutating, true));
    assert!(!rule(RequireConfirmation::Mutating, false));
    assert!(rule(RequireConfirmation::Always, false));
    assert!(!rule(RequireConfirmation::Never, true));
}
