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

//! Call plumbing shared by the OpenAPI and connector tools: the confirmation check, the
//! cancellation and timeout race, and the capped body read.

use std::borrow::Cow;
use std::future::Future;
use std::time::Duration;

use gadk_agent::tool::ConfirmationProvider;
use gadk_agent::{Context, ToolError};
use gadk_auth::sent::{Redactor, SentCredentials, redact_request_error};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};

use crate::config::RequireConfirmation;
use crate::error::Error;

/// Whether a call needs confirmation, before any is given. A provider decides alone, called
/// with the exposed tool `name` and `args`; without one, `policy` decides, where
/// [`RequireConfirmation::Mutating`] follows `mutating`.
pub(crate) fn confirmation_required(
    provider: Option<&ConfirmationProvider>,
    policy: RequireConfirmation,
    name: &str,
    args: &Value,
    mutating: bool,
) -> bool {
    match provider {
        Some(provider) => provider(name, args),
        None => match policy {
            RequireConfirmation::Mutating => mutating,
            RequireConfirmation::Always => true,
            RequireConfirmation::Never => false,
        },
    }
}

/// Checks the call's confirmation. With an answer, a confirmed call runs and a rejected one is
/// [`ToolError::ConfirmationRejected`]. Without one, `required` decides: when it is true the call
/// asks for confirmation (which also sets `skip_summarization`) and returns
/// [`ToolError::ConfirmationRequired`].
pub(crate) fn check_confirmation(
    ctx: &Context,
    name: &str,
    required: impl FnOnce() -> bool,
) -> Result<(), ToolError> {
    match ctx.tool_confirmation() {
        Some(confirmation) => {
            if !confirmation.confirmed {
                return Err(ToolError::ConfirmationRejected);
            }
        }
        None => {
            if required() {
                ctx.request_confirmation(
                    &format!(
                        "Please approve or reject the tool call {name}() by responding with a \
                         FunctionResponse with an expected ToolConfirmation payload."
                    ),
                    None,
                )?;
                return Err(ToolError::ConfirmationRequired);
            }
        }
    }
    Ok(())
}

/// Runs `fut`, racing the invocation's cancellation ([`Error::Cancelled`]) and `timeout`
/// ([`Error::Timeout`]); both name the tool `name`.
pub(crate) async fn with_deadline<F>(
    ctx: &Context,
    name: &str,
    timeout: Duration,
    fut: F,
) -> Result<Map<String, Value>, ToolError>
where
    F: Future<Output = Result<Map<String, Value>, ToolError>>,
{
    let token = ctx.cancellation_token().clone();
    tokio::select! {
        biased;
        () = token.cancelled() => Err(ToolError::Execution(Box::new(Error::Cancelled {
            tool: name.to_string(),
        }))),
        result = tokio::time::timeout(timeout, fut) => {
            result.unwrap_or_else(|_| {
                Err(ToolError::Execution(Box::new(Error::Timeout {
                    tool: name.to_string(),
                })))
            })
        }
    }
}

/// Reads `response`'s body up to `max` bytes; the bool is true when the body was cut.
pub(crate) async fn read_capped(
    response: &mut reqwest::Response,
    max: usize,
) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let room = max - bytes.len();
        if chunk.len() > room {
            bytes.extend_from_slice(&chunk[..room]);
            return Ok((bytes, true));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((bytes, false))
}

/// Records the configured `headers` that carry a credential in `sent`.
pub(crate) fn record_headers(sent: &SentCredentials, headers: &[(String, String)]) {
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            sent.record_headers(&HeaderMap::from_iter([(name, value)]));
        }
    }
}

/// `body` without the credentials `redactor` knows; JSON stays JSON. A `truncated` one may end
/// inside a credential, and then the part goes too.
pub(crate) fn redact_body<'a>(
    redactor: &Redactor,
    body: &'a [u8],
    truncated: bool,
) -> Cow<'a, [u8]> {
    if truncated {
        redactor.redact_cut_bytes(body)
    } else {
        redactor.redact_body(body)
    }
}

/// `err` without the credentials in `sent`. A middleware error comes from the credential
/// provider and stays as it is, so that a consent error is still found in it.
pub(crate) fn redact_error(
    sent: &SentCredentials,
    err: reqwest_middleware::Error,
) -> reqwest_middleware::Error {
    match err {
        reqwest_middleware::Error::Reqwest(err) => {
            reqwest_middleware::Error::Reqwest(redact_request_error(&sent.redactor(), err))
        }
        err => err,
    }
}

/// `{"status": status, "body": body}`, plus `"truncated": true` when the body was cut. The body
/// is text when it was cut or `json` is false, `null` when empty, and parsed JSON (else text)
/// otherwise.
pub(crate) fn status_body(
    status: u16,
    bytes: &[u8],
    truncated: bool,
    json: bool,
) -> Map<String, Value> {
    let text = || Value::String(String::from_utf8_lossy(bytes).into_owned());
    let body = if truncated {
        text()
    } else if bytes.is_empty() {
        Value::Null
    } else if json {
        serde_json::from_slice(bytes).unwrap_or_else(|_| text())
    } else {
        text()
    };
    let mut result = Map::new();
    result.insert("status".to_string(), Value::from(status));
    result.insert("body".to_string(), body);
    if truncated {
        result.insert("truncated".to_string(), Value::Bool(true));
    }
    result
}

#[cfg(test)]
#[path = "call_tests.rs"]
mod tests;
