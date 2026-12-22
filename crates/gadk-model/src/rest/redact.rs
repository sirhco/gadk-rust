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

//! Takes the credentials of a request out of an error body.

use std::borrow::Cow;

use bytes::Bytes;
use gadk_platform::redact::{Redactor, is_credential_header};
use http::HeaderMap;

/// `body`, the error a server answered to a request with the headers `sent`, without the
/// credentials in those headers, which the server can repeat. A header counts as a credential
/// when it is marked sensitive or its name says so (`Authorization`, `x-api-key`; see
/// [`is_credential_header`]). A body without a credential is returned as it is. See
/// [`gadk_platform::redact`] for what is found and for the rule on credentials shorter than 8
/// bytes.
pub fn redact_error_body(sent: &HeaderMap, body: Bytes) -> Bytes {
    let mut redactor = Redactor::new();
    for (name, value) in sent {
        if value.is_sensitive() || is_credential_header(name.as_str()) {
            redactor.add_header(name.as_str(), value.as_bytes());
        }
    }
    match redactor.redact_body(&body) {
        Cow::Borrowed(_) => body,
        Cow::Owned(clean) => Bytes::from(clean),
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    #[test]
    fn only_a_repeated_credential_changes_the_body() {
        let mut sent = HeaderMap::new();
        sent.insert("x-api-key", HeaderValue::from_static("sk-secret-key"));
        sent.insert("x-client", HeaderValue::from_static("client-name"));
        let body = |s: &'static str| Bytes::from_static(s.as_bytes());
        assert_eq!(
            redact_error_body(&sent, body(r#"{"error":{"message":"bad sk-secret-key"}}"#)),
            body(r#"{"error":{"message":"bad <redacted>"}}"#)
        );
        let same = r#"{ "error" : "client-name" }"#;
        assert_eq!(redact_error_body(&sent, body(same)), body(same));
    }
}
