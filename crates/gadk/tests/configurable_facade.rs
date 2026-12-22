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
//! Checks the `gadk` facade exposes the YAML loader under the `configurable` feature.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(feature = "configurable")]

#[test]
fn facade_exposes_the_yaml_loader() {
    let registry = gadk::configurable::Registry::builder().strict(true).build();
    let err = registry
        .check_file(std::path::Path::new("/does/not/exist.yaml"))
        .unwrap_err();
    assert!(err.is_not_exist());
}
