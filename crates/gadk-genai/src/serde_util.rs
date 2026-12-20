// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

//! Serde helpers for the Gemini JSON wire format: zero-value omission (`is_zero`), base64
//! `bytes`, duration strings such as `"300ms"`, and 64-bit integers encoded as quoted strings.
use base64::engine::general_purpose::STANDARD;
use jiff::SignedDuration;

/// True when `v` equals its type's default value; used with `skip_serializing_if` to omit
/// zero-valued fields.
pub fn is_zero<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// `bytes::Bytes` ⇄ standard base64 string. Use as `with = "crate::serde_util::base64_bytes"`
/// together with `default` and `skip_serializing_if = "bytes::Bytes::is_empty"`.
pub mod base64_bytes {
    use super::STANDARD;
    use base64::Engine as _;
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serializer};

    /// Encodes the bytes as a standard base64 string.
    pub fn serialize<S: Serializer>(b: &Bytes, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(b))
    }
    /// Decodes a standard base64 string; `null` decodes to empty bytes.
    ///
    /// # Errors
    /// Fails when the string is not valid base64.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Bytes, D::Error> {
        let s = Option::<String>::deserialize(d)?.unwrap_or_default();
        STANDARD
            .decode(s.as_bytes())
            .map(Bytes::from)
            .map_err(serde::de::Error::custom)
    }
}

/// `Option<Bytes>` variant; `None` is skipped by `skip_serializing_if = "Option::is_none"`.
pub mod base64_bytes_opt {
    use super::STANDARD;
    use base64::Engine as _;
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serializer};

    /// Encodes `Some` as a standard base64 string and `None` as `null`.
    pub fn serialize<S: Serializer>(b: &Option<Bytes>, s: S) -> Result<S::Ok, S::Error> {
        match b {
            Some(b) => s.serialize_str(&STANDARD.encode(b)),
            None => s.serialize_none(),
        }
    }
    /// Decodes a standard base64 string, or `null` as `None`.
    ///
    /// # Errors
    /// Fails when the string is not valid base64.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Bytes>, D::Error> {
        match Option::<String>::deserialize(d)? {
            Some(s) => STANDARD
                .decode(s.as_bytes())
                .map(|v| Some(Bytes::from(v)))
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}

/// Parses a duration string (`gadk_platform::go_parse_duration`) into a [`SignedDuration`]: a
/// signed sequence of decimal numbers with optional fraction and a unit suffix (`ns`,
/// `us`/`µs`/`μs`, `ms`, `s`, `m`, `h`), e.g. `"300ms"`, `"-1.5h"`, `"2h45m"`. `Err` holds the
/// parser's message.
pub fn parse_go_duration(orig: &str) -> Result<SignedDuration, String> {
    gadk_platform::go_parse_duration(orig).map(|d| SignedDuration::from_nanos(d.0))
}

/// Formats a duration as whole seconds, e.g. `"3s"`: the value is rounded to a whole number of
/// seconds, ties to even.
pub fn format_go_seconds(d: SignedDuration) -> String {
    let secs = d.as_secs() as f64 + f64::from(d.subsec_nanos()) / 1e9;
    format!("{secs:.0}s")
}

/// Decodes an optional duration string; `None` and `""` are the zero duration.
pub(crate) fn decode_duration<E: serde::de::Error>(s: Option<String>) -> Result<SignedDuration, E> {
    match s.as_deref() {
        None | Some("") => Ok(SignedDuration::ZERO),
        Some(s) => parse_go_duration(s).map_err(E::custom),
    }
}

/// A [`SignedDuration`] field carried on the wire as a duration string (e.g. the time-left field of
/// a live go-away message): decoded with [`parse_go_duration`] (`""` and `null` are zero),
/// encoded as whole seconds with [`format_go_seconds`]. Use with
/// `#[serde(default, skip_serializing_if = "SignedDuration::is_zero", with = "crate::serde_util::go_duration")]`
/// so the zero duration is omitted.
pub mod go_duration {
    use jiff::SignedDuration;
    use serde::{Deserialize, Deserializer, Serializer};

    /// Encodes the duration as whole seconds with [`format_go_seconds`](super::format_go_seconds).
    pub fn serialize<S: Serializer>(d: &SignedDuration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::format_go_seconds(*d))
    }
    /// Decodes a duration string; `null` and `""` are zero.
    ///
    /// # Errors
    /// Fails when the string is not a valid duration.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SignedDuration, D::Error> {
        super::decode_duration(Option::<String>::deserialize(d)?)
    }
}

/// A JSON string or number holding an `i64` (decode side of the quoted-integer encoding).
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum I64OrString {
    Int(i64),
    Str(String),
}

impl I64OrString {
    fn into_i64<E: serde::de::Error>(self) -> Result<i64, E> {
        match self {
            Self::Int(v) => Ok(v),
            Self::Str(s) => s.parse().map_err(E::custom),
        }
    }
}

/// An `i64` encoded as a quoted decimal string.
/// Decoding also accepts a bare JSON number. Use with
/// `#[serde(default, skip_serializing_if = "is_zero", with = "crate::serde_util::i64_string")]`.
pub mod i64_string {
    use serde::{Deserialize, Deserializer, Serializer};

    /// Encodes the integer as a quoted decimal string.
    pub fn serialize<S: Serializer>(v: &i64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }
    /// Decodes a quoted decimal string or a bare number; `null` is `0`.
    ///
    /// # Errors
    /// Fails when the string is not a valid `i64`.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
        match Option::<super::I64OrString>::deserialize(d)? {
            Some(v) => v.into_i64(),
            None => Ok(0),
        }
    }
}

/// An `Option<i64>` encoded as a quoted decimal string; `None` is skipped by
/// `skip_serializing_if = "Option::is_none"`.
pub mod i64_string_opt {
    use serde::{Deserialize, Deserializer, Serializer};

    /// Encodes `Some` as a quoted decimal string and `None` as `null`.
    pub fn serialize<S: Serializer>(v: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(v) => s.serialize_str(&v.to_string()),
            None => s.serialize_none(),
        }
    }
    /// Decodes a quoted decimal string or a bare number; `null` is `None`.
    ///
    /// # Errors
    /// Fails when the string is not a valid `i64`.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        Option::<super::I64OrString>::deserialize(d)?
            .map(super::I64OrString::into_i64)
            .transpose()
    }
}
