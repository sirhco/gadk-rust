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
use serde::de::IgnoredAny;

#[derive(Debug, Default, Deserialize, PartialEq)]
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

#[derive(Debug, Deserialize, PartialEq)]
struct Empty;

#[derive(Debug, Deserialize, PartialEq)]
enum Choice {
    New(Item),
    Pair(Item, Item),
    St { x: i64 },
    Unit,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Shapes {
    choice: Option<Choice>,
    choices: Vec<Choice>,
    empty: Option<Empty>,
    unit: Option<()>,
    skipped: Option<IgnoredAny>,
}

fn shapes_error(yaml: &str) -> String {
    unmarshal::<Shapes>(yaml.as_bytes(), &strict())
        .unwrap_err()
        .to_string()
}

#[test]
fn paths_name_the_enum_variant() {
    for (yaml, path) in [
        ("choice: {New: {bad: 1}}", "choice.New.bad"),
        ("choice: {St: {x: 1, bad: 1}}", "choice.St.bad"),
        (
            "choice: {Pair: [{name: a}, {bad: 1}]}",
            "choice.Pair[1].bad",
        ),
        ("choices: [Unit, {New: {bad: 1}}]", "choices[1].New.bad"),
    ] {
        assert_eq!(
            shapes_error(yaml),
            format!("yaml: unmarshal errors:\n  line 1: unknown key {path}"),
        );
    }
}

#[test]
fn unit_types_accept_no_key() {
    for (yaml, path) in [
        ("empty: {bad: 1}", "empty.bad"),
        ("choice: {Unit: {bad: 1}}", "choice.Unit.bad"),
        ("choice: {Unit: {<<: {bad: 1}}}", "choice.Unit.bad"),
    ] {
        assert_eq!(
            shapes_error(yaml),
            format!("yaml: unmarshal errors:\n  line 1: unknown key {path}"),
        );
        assert!(unmarshal::<Shapes>(yaml.as_bytes(), &Options::default()).is_ok());
    }
    let aliased = shapes_error("skipped: &a {bad: 1}\nchoice: {Unit: *a}\n");
    assert!(aliased.contains("unknown key choice.Unit.bad"), "{aliased}");
}

#[test]
fn values_without_keys_and_untyped_targets_still_decode() {
    let yaml = b"choice: {Unit: {}}\nchoices: [Unit, {Unit: null}, {St: {x: 1}}]\nempty: {}\n\
        unit: {any: 1}\nskipped: {any: 1}\n";
    let shapes: Shapes = unmarshal(yaml, &strict()).unwrap();
    assert!(matches!(shapes.choice, Some(Choice::Unit)));
    assert!(matches!(
        shapes.choices[..],
        [Choice::Unit, Choice::Unit, Choice::St { x: 1 }]
    ));
    assert_eq!(shapes.empty, Some(Empty));
    assert_eq!(shapes.unit, Some(()));
    assert!(shapes.skipped.is_some());
}

#[test]
fn ignored_keys_are_accepted_in_the_named_struct_only() {
    let opts = Options {
        ignored_keys: [("Item", "kind")].into_iter().collect(),
        ..strict()
    };
    let err = unmarshal::<Root>(b"kind: r\none: {name: a, kind: i, other: 1}\n", &opts)
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "yaml: unmarshal errors:\n  line 1: unknown key kind\n  line 2: unknown key one.other"
    );
}

#[test]
fn a_null_key_is_unknown_in_a_struct() {
    for (yaml, path) in [
        ("~: 1", "null"),
        ("name: x\n? \n: 1", "null"),
        ("one: {null: 1}", "one.null"),
        ("one: {<<: {~: 1}, name: a}", "one.null"),
        ("one: {<<: {~: 1}, ~: 2}", "one.null"),
    ] {
        let err = unmarshal::<Root>(yaml.as_bytes(), &strict()).unwrap_err();
        let line = if yaml.contains('?') { 2 } else { 1 };
        assert_eq!(
            err.to_string(),
            format!("yaml: unmarshal errors:\n  line {line}: unknown key {path}"),
            "{yaml}"
        );
        unmarshal::<Root>(yaml.as_bytes(), &Options::default()).unwrap();
    }
    assert_eq!(
        shapes_error("empty: {~: 1}"),
        "yaml: unmarshal errors:\n  line 1: unknown key empty.null"
    );
    let free: BTreeMap<Option<String>, i64> = unmarshal(b"~: 1\n", &strict()).unwrap();
    assert_eq!(free[&None], 1);
}

#[test]
fn a_second_document_is_an_error() {
    for (yaml, line) in [
        ("name: a\n---\nnmae: b\n", 2),
        ("name: a\n---\n---\nname: b\n", 3),
        ("name: a\n...\n---\n[]\n", 3),
        ("---\n---\nname: a\n", 2),
        ("name: a\n--- ~\n", 2),
        ("name: a\n--- ''\n", 2),
    ] {
        let err = unmarshal::<Root>(yaml.as_bytes(), &strict()).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("yaml: unmarshal errors:\n  line {line}: only one document is allowed"),
            "{yaml}"
        );
        unmarshal::<Root>(yaml.as_bytes(), &Options::default()).unwrap();
    }
    let broken = b"name: a\n---\nname: [\n";
    let err = unmarshal::<Root>(broken, &strict()).unwrap_err();
    assert!(err.to_string().starts_with("yaml: line "), "{err}");
    unmarshal::<Root>(broken, &Options::default()).unwrap();
}

#[test]
fn a_trailing_document_marker_is_accepted() {
    for yaml in [
        "name: a\n---\n",
        "name: a\n---",
        "name: a\n...\n",
        "---\nname: a\n...\n---\n# end\n",
        "name: a\n---\n---\n",
    ] {
        let root: Root = unmarshal(yaml.as_bytes(), &strict()).unwrap();
        assert_eq!(root.name, "a", "{yaml}");
    }
}

#[test]
fn a_decoder_reads_every_document_in_strict_mode() {
    let mut decoder = gadk_goyaml::Decoder::new(&b"name: a\n---\nname: b\n"[..]);
    let mut names = Vec::new();
    while let Some(root) = decoder.decode::<Root>(&strict()).unwrap() {
        names.push(root.name);
    }
    assert_eq!(names, ["a", "b"]);
}
