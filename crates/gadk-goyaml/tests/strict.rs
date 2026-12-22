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
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! [`Options::strict`]: unknown keys are errors that name the key's path.

use std::collections::BTreeMap;

use gadk_goyaml::{GoValue, InlineMap, Options, unmarshal};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Item {
    name: String,
    args: BTreeMap<String, GoValue>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Root {
    name: String,
    items: Vec<Item>,
    by_name: BTreeMap<String, Item>,
    one: Option<Item>,
    #[serde(rename = "$gadk_goyaml::inline")]
    rest: InlineMap,
}

fn strict() -> Options {
    Options {
        strict: true,
        ..Default::default()
    }
}

#[test]
fn every_unknown_key_is_reported_with_its_line_and_path() {
    let yaml =
        b"nmae: x\nitems:\n  - name: a\n  - nmae: b\nbyname:\n  k: {bad: 1}\none:\n  worse: 2\n";
    let err = unmarshal::<Root>(yaml, &strict()).unwrap_err();
    assert_eq!(
        err.to_string(),
        "yaml: unmarshal errors:\n  line 1: unknown key nmae\n  line 4: unknown key items[1].nmae\n  \
         line 6: unknown key byname.k.bad\n  line 8: unknown key one.worse"
    );
}

#[test]
fn free_form_maps_accept_every_key() {
    let yaml = b"name: x\nitems:\n  - name: a\n    args: {any: {thing: [1, {goes: true}]}}\n";
    let root: Root = unmarshal(yaml, &strict()).unwrap();
    assert_eq!(root.name, "x");
    assert_eq!(root.items[0].args.len(), 1);
}

#[test]
fn keys_from_a_merge_are_checked_too() {
    let yaml = b"items:\n  - &a {name: a, extra: 1}\n  - <<: *a\n    name: b\n";
    let err = unmarshal::<Root>(yaml, &strict()).unwrap_err().to_string();
    assert!(err.contains("unknown key items[0].extra"), "{err}");
    assert!(err.contains("unknown key items[1].extra"), "{err}");
}

#[test]
fn unknown_keys_are_ignored_or_collected_without_strict() {
    let root: Root = unmarshal(b"other: 1\none: {bad: 2}\n", &Options::default()).unwrap();
    assert_eq!(root.rest.get("other"), Some(&GoValue::Int(1)));
    assert!(root.one.is_some_and(|o| o.name.is_empty()));
}
