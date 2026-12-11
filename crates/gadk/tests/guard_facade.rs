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
//! Checks the `gadk` facade exposes the guard crate under the `guard` feature.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(feature = "guard")]

#[test]
fn facade_exposes_guard() {
    let spec = gadk::guard::GuardSpec::from_yaml(
        "name: g\nstore: file:///unused\nprompt: support\nlabel: production\nwindow: 1h\n\
         checks: [error_rate: { max_increase: 0.01 }]\n",
    )
    .unwrap();
    assert_eq!(spec.source, gadk::guard::SourceSpec::external());
    let _guard: gadk::guard::Guard = gadk::guard::Guard::new();
}
