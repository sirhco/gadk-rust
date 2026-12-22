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

//! Describes a YAML error of a prompt file without quoting the file, which may hold a secret pasted
//! by mistake. serde-saphyr's own messages repeat values and source lines, so each message here is
//! built only from text that cannot come from the file.

use serde_saphyr::{Error, Location};

/// Every key of a prompt file that is not a label or part of a `config`.
const FIELDS: [&str; 13] = [
    "name",
    "labels",
    "versions",
    "rollouts",
    "version",
    "template",
    "config",
    "meta",
    "created_at",
    "author",
    "message",
    "hash",
    "percent",
];

/// The place, the field when it is known, and what is wrong.
pub(crate) fn describe(error: &Error, text: &str) -> String {
    let what = problem(error);
    let Some(at) = error.location().filter(|at| at.line() > 0) else {
        return what;
    };
    let field = field_before(text, at).map_or_else(String::new, |f| format!("`{f}`: "));
    format!("line {} column {}: {field}{what}", at.line(), at.column())
}

fn problem(error: &Error) -> String {
    match error {
        Error::WithSnippet { error, .. } | Error::AliasError { error, .. } => problem(error),
        // The `expected` texts come from the Rust types, never from the file.
        Error::SerdeInvalidType { expected, .. }
        | Error::SerdeInvalidValue { expected, .. }
        | Error::SerdeInvalidLength { expected, .. } => format!("expected {expected}"),
        // Also said where a number is wanted.
        Error::Unexpected { expected, .. } if *expected == "string scalar" => {
            "expected a single value".to_owned()
        }
        // serde-saphyr says "mapping start" and "sequence start".
        Error::Unexpected { expected, .. } => {
            format!("expected {}", expected.trim_end_matches(" start"))
        }
        Error::InvalidScalar { ty, .. } => format!("expected {ty}"),
        Error::SerdeMissingField { field, .. } => format!("missing key `{field}`"),
        Error::DuplicateMappingKey { key, .. } => match key.as_deref().and_then(known_field) {
            Some(key) => format!("duplicate key `{key}`"),
            None => "duplicate key".to_owned(),
        },
        // The checks of `Label` and `Rollout`, whose own texts hold the value.
        Error::Message { msg, .. } if msg.starts_with("invalid: label ") => {
            "expected a label matching [a-z0-9][a-z0-9-]{0,62}, not `latest`".to_owned()
        }
        Error::Message { msg, .. } if msg.starts_with("invalid: rollout version ") => {
            "rollout version must be at least 1".to_owned()
        }
        Error::Message { msg, .. } if msg.starts_with("invalid: rollout percent ") => {
            "rollout percent must be between 1 and 99".to_owned()
        }
        Error::Eof { .. } => "the file ends too early".to_owned(),
        Error::UnknownAnchor { .. } => "unknown YAML anchor".to_owned(),
        _ => "not valid here".to_owned(),
    }
}

/// `key` as this crate spells it, if it is one of [`FIELDS`].
fn known_field(key: &str) -> Option<&'static str> {
    FIELDS.into_iter().find(|f| *f == key)
}

/// The field whose value starts at `at`; serde-saphyr reports only the place.
fn field_before(text: &str, at: Location) -> Option<&'static str> {
    let (line, column) = (at.line() as usize, at.column() as usize);
    let lines: usize = text
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let in_line: usize = text[lines..]
        .chars()
        .take(column.checked_sub(1)?)
        .map(char::len_utf8)
        .sum();
    let before = text[..lines + in_line].trim_end().strip_suffix(':')?;
    known_field(before.rsplit(['\n', '{', ',', ' ']).next()?)
}
