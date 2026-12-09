// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

//! The Gemini retry policy and the `google.rpc.RetryInfo` body rule.

use std::time::Duration;

use gadk_model::rest::{
    DEFAULT_MAX_BACKOFF, DEFAULT_MAX_RETRIES, RetryAfter, RetryAfterRule, RetryPolicy,
    retry_info_delay,
};
use gadk_model::{ModelError, api_error_from_body};
use http::StatusCode;

/// The longest server-directed wait honoured (`Retry-After` or `RetryInfo`): 60 seconds.
pub(crate) const MAX_SERVER_WAIT: Duration = Duration::from_secs(60);

/// The default retry policy of a [`GeminiModel`](crate::GeminiModel): 2 retries, an 8 s
/// backoff cap, and a server-directed wait (`Retry-After`, or a 429's
/// `google.rpc.RetryInfo.retryDelay`) honoured up to 60 s; a longer one returns the response
/// at once. Retried: HTTP 408, 409, 429, every status ≥ 500, connection errors and auth
/// header failures.
pub const GEMINI_RETRY_POLICY: RetryPolicy = RetryPolicy {
    max_retries: DEFAULT_MAX_RETRIES,
    max_backoff: DEFAULT_MAX_BACKOFF,
    retry_after: RetryAfterRule::StopAbove(MAX_SERVER_WAIT),
    retry_dropped_body: false,
};

/// A 429 whose body carries a `RetryInfo` delay: wait that long when it is at most
/// [`MAX_SERVER_WAIT`], else stop. Anything else: `None` (the policy's backoff).
pub(crate) fn gemini_body_rule(status: StatusCode, body: &[u8]) -> Option<RetryAfter> {
    if status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let ModelError::Api { details, .. } = api_error_from_body(status.as_u16(), body) else {
        return None;
    };
    let delay = retry_info_delay(&details)?;
    Some(if delay <= MAX_SERVER_WAIT {
        RetryAfter::Wait(delay)
    } else {
        RetryAfter::Stop
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quota(delay: &str) -> String {
        format!(
            r#"{{"error":{{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"{delay}"}}]}}}}"#
        )
    }

    #[test]
    fn body_rule() {
        let too_many = StatusCode::TOO_MANY_REQUESTS;
        assert_eq!(
            gemini_body_rule(too_many, quota("17s").as_bytes()),
            Some(RetryAfter::Wait(Duration::from_secs(17)))
        );
        assert_eq!(
            gemini_body_rule(too_many, quota("60s").as_bytes()),
            Some(RetryAfter::Wait(MAX_SERVER_WAIT))
        );
        assert_eq!(
            gemini_body_rule(too_many, quota("60.5s").as_bytes()),
            Some(RetryAfter::Stop)
        );
        assert_eq!(
            gemini_body_rule(too_many, quota("99999999999999999999s").as_bytes()),
            Some(RetryAfter::Stop)
        );
        assert_eq!(
            gemini_body_rule(too_many, br#"{"error":{"code":429}}"#),
            None
        );
        assert_eq!(gemini_body_rule(too_many, b"not json"), None);
        assert_eq!(
            gemini_body_rule(StatusCode::SERVICE_UNAVAILABLE, quota("1s").as_bytes()),
            None
        );
    }
}
