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

//! Unit tests of the Google spec sources.

use super::{API_HUB_ENDPOINT, ApiHubName, api_hub_name, integrations_endpoint};

#[test]
fn the_api_hub_endpoint_is_the_global_host() {
    assert_eq!(API_HUB_ENDPOINT, "https://apihub.googleapis.com");
}

#[test]
fn api_hub_names_are_an_api_a_version_or_a_spec() {
    let api = "projects/p/locations/us-central1/apis/petstore";
    let version = format!("{api}/versions/v1");
    let spec = format!("{version}/specs/openapi");
    assert_eq!(api_hub_name(api), Some(ApiHubName::Api(api.to_string())));
    assert_eq!(
        api_hub_name(&version),
        Some(ApiHubName::Version(version.clone()))
    );
    assert_eq!(api_hub_name(&spec), Some(ApiHubName::Spec(spec.clone())));
}

#[test]
fn other_api_hub_names_are_rejected() {
    for bad in [
        "",
        "projects/p/locations/l",
        "projects/p/locations/l/apis",
        "projects/p/locations/l/apis/",
        "projects//locations/l/apis/a",
        "projects/p/locations/l/apis/a/",
        "projects/p/locations/l/apis/a/specs/s",
        "projects/p/locations/l/apis/a/versions/v/specs/s/extra",
        "project/p/locations/l/apis/a",
        "projects/p/regions/l/apis/a",
        "/projects/p/locations/l/apis/a",
        "https://console.cloud.google.com/apigee/api-hub/apis/a?project=p",
    ] {
        assert_eq!(api_hub_name(bad), None, "{bad:?}");
    }
}

#[test]
fn the_integrations_endpoint_is_regional() {
    assert_eq!(
        integrations_endpoint("us-central1"),
        "https://us-central1-integrations.googleapis.com"
    );
}
