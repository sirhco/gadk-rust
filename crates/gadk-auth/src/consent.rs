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

//! Interactive consent inside a tool call: the end user's answer ([`ConsentResponse`]).

use std::fmt;

use crate::credential::redacted;

/// The end user's answer to a consent request, as a client returns it. Any field may be empty.
///
/// A client either returns the full address the authorization server sent the browser to
/// (`auth_response_uri`), or the code and state it read from that address.
#[derive(Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConsentResponse {
    /// The full address the authorization server redirected the browser to, query included
    /// (`…/callback?code=…&state=…`).
    pub auth_response_uri: String,
    /// The authorization code, when the client read it from the redirect itself.
    pub auth_code: String,
    /// The `state` of the consent request the response answers.
    pub state: String,
}

impl ConsentResponse {
    /// A response with the given fields.
    pub fn new(
        auth_response_uri: impl Into<String>,
        auth_code: impl Into<String>,
        state: impl Into<String>,
    ) -> Self {
        Self {
            auth_response_uri: auth_response_uri.into(),
            auth_code: auth_code.into(),
            state: state.into(),
        }
    }
}

impl fmt::Debug for ConsentResponse {
    /// The state only: the redirect address and the code carry the authorization code.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsentResponse")
            .field("auth_response_uri", &redacted(&self.auth_response_uri))
            .field("auth_code", &redacted(&self.auth_code))
            .field("state", &self.state)
            .finish()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn a_response_keeps_its_fields_and_debug_hides_the_code() {
        let r = ConsentResponse::new(
            "http://localhost:8085/callback?code=code-marker&state=st-1",
            "code-marker",
            "st-1",
        );
        assert_eq!(
            r.auth_response_uri,
            "http://localhost:8085/callback?code=code-marker&state=st-1"
        );
        assert_eq!(r.auth_code, "code-marker");
        assert_eq!(r.state, "st-1");
        let debug = format!("{r:?} {r:#?}");
        assert!(!debug.contains("code-marker"), "{debug}");
        assert_eq!(
            format!("{r:?}"),
            r#"ConsentResponse { auth_response_uri: "<redacted>", auth_code: "<redacted>", state: "st-1" }"#
        );
        assert_eq!(
            format!("{:?}", ConsentResponse::default()),
            r#"ConsentResponse { auth_response_uri: "", auth_code: "", state: "" }"#
        );
    }
}
