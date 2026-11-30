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

//! The Vertex AI host rule, shared by the clients that call Vertex AI: `global` →
//! `aiplatform.googleapis.com`, the multi-regions [`MULTI_REGIONS`] (`us`, `eu`) →
//! `aiplatform.{location}.rep.googleapis.com`, and any other location →
//! `{location}-aiplatform.googleapis.com`.
//!
//! `location` is expected in lowercase. The match is exact and case-sensitive, and nothing here
//! validates the location (so `US` maps to the regional form `US-aiplatform.googleapis.com`,
//! which does not resolve): callers that take a location from users validate it themselves.

/// The Vertex AI multi-region locations, served on `aiplatform.{location}.rep.googleapis.com`.
pub const MULTI_REGIONS: &[&str] = &["us", "eu"];

/// The Vertex AI host of `location`, without a scheme: `global` → `aiplatform.googleapis.com`,
/// `us` / `eu` ([`MULTI_REGIONS`]) → `aiplatform.{location}.rep.googleapis.com`, and any other
/// location → `{location}-aiplatform.googleapis.com`.
///
/// `location` is expected in lowercase; the match is exact and case-sensitive, and `location` is
/// not validated (callers validate it; see the [module documentation](crate::vertex)).
pub fn host(location: &str) -> String {
    if location == "global" {
        "aiplatform.googleapis.com".to_owned()
    } else if MULTI_REGIONS.contains(&location) {
        format!("aiplatform.{location}.rep.googleapis.com")
    } else {
        format!("{location}-aiplatform.googleapis.com")
    }
}

/// `https://` plus [`host`]`(location)`, with no trailing slash, for example
/// `https://aiplatform.us.rep.googleapis.com` for `us`.
///
/// `location` is expected in lowercase and is not validated, as for [`host`].
pub fn base_url(location: &str) -> String {
    format!("https://{}", host(location))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_base_urls_follow_the_location() {
        for (location, want) in [
            ("global", "aiplatform.googleapis.com"),
            ("us", "aiplatform.us.rep.googleapis.com"),
            ("eu", "aiplatform.eu.rep.googleapis.com"),
            ("us-central1", "us-central1-aiplatform.googleapis.com"),
            ("europe-west4", "europe-west4-aiplatform.googleapis.com"),
        ] {
            assert_eq!(host(location), want, "{location}");
            assert_eq!(base_url(location), format!("https://{want}"), "{location}");
        }
    }

    #[test]
    fn the_match_is_case_sensitive() {
        assert_eq!(host("US"), "US-aiplatform.googleapis.com");
        assert_eq!(host("EU"), "EU-aiplatform.googleapis.com");
        assert_eq!(host("Global"), "Global-aiplatform.googleapis.com");
    }

    #[test]
    fn base_url_has_no_trailing_slash() {
        for location in ["global", "us", "eu", "us-central1"] {
            assert!(!base_url(location).ends_with('/'), "{location}");
        }
    }

    #[test]
    fn the_multi_regions_are_us_and_eu() {
        assert_eq!(MULTI_REGIONS, ["us", "eu"]);
    }
}
