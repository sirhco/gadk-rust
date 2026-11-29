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

//! Document IDs and URL path segments.

use std::fmt::Write as _;

/// The Firestore document ID of `name`: `%` → `%25`, `/` → `%2F` (a document ID cannot hold a
/// `/`).
pub fn encode_doc_id(name: &str) -> String {
    name.replace('%', "%25").replace('/', "%2F")
}

/// `id` as a URL path segment for the prompt store's requests: `%` escaped once more.
pub fn url_seg(id: &str) -> String {
    id.replace('%', "%25")
}

/// `segment` as a URL path segment: every byte outside `A-Za-z0-9-._~` becomes `%XX`
/// (upper-case hex).
pub fn url_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_doc_ids_and_url_segments() {
        assert_eq!(encode_doc_id("a/b"), "a%2Fb");
        assert_eq!(encode_doc_id("50%/x"), "50%25%2Fx");
        assert_eq!(url_seg("a%2Fb"), "a%252Fb");
        assert_eq!(
            url_segment("a%2Fb c#?é~-._Z9"),
            "a%252Fb%20c%23%3F%C3%A9~-._Z9"
        );
        assert_eq!(url_segment("(default)"), "%28default%29");
        assert_eq!(url_segment(""), "");
    }
}
