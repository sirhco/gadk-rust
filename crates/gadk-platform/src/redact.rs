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

//! Removes a request's credentials from what the server answered ([`Redactor`]).
//!
//! A server can repeat the credential it was sent: in an error, in a tool result, in a header.
//! gadk hands such text to callers, traces, sessions and models, so the code that adds a
//! credential to a request also takes it out of the answer.
//!
//! # What is found
//!
//! - The credential as it was sent, and without its scheme (`Bearer <token>` and `<token>`); for
//!   `Basic` also the decoded `user:password` and the password; for `Cookie` each cookie's value.
//! - The same text percent-encoded (once or more), with `+` for a space, with JSON escapes (also
//!   of JSON in a JSON string) or HTML entities, mixed in any way.
//! - Its standard and URL-safe base64 form, alone or inside a longer encoded text such as an
//!   encoded header list. It is overwritten with `A`s, so the text still decodes.
//! - In a text that was cut ([`Redactor::redact_cut_str`]), a beginning of the credential of at
//!   least 4 characters at the end of the text.
//!
//! Other transformations (reversed, hashed, hex, split by the server) are not found.
//!
//! # Short credentials
//!
//! A credential of fewer than [`MIN_SECRET_LEN`] (8) bytes is not looked for on its own, because
//! it could be an ordinary word (`test`). It is found only behind the scheme it was sent with, as
//! in `Bearer test`, where no letter or digit follows. Use credentials of at least 8 bytes.

use std::borrow::Cow;

use base64::Engine as _;
use base64::engine::general_purpose::{GeneralPurpose, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use serde_json::Value;

/// What stands in the place of a credential.
pub const REDACTED: &str = "<redacted>";

/// The shortest credential, in bytes, that is looked for on its own.
pub const MIN_SECRET_LEN: usize = 8;

/// The shortest beginning of a credential removed from the end of a cut text.
const MIN_CUT: usize = 4;

/// The same for a base64 form, of which 4 characters say less.
const MIN_CUT_BASE64: usize = 8;

/// The most bytes one byte of a credential takes in an encoded form that is looked for.
const MAX_ENCODED: usize = 16;

/// Headers a credential may set that identify a client or project and are no secret.
const PUBLIC_HEADERS: [&str; 6] = [
    "accept",
    "content-type",
    "user-agent",
    "x-goog-api-client",
    "x-goog-request-params",
    "x-goog-user-project",
];

/// Whether a header of this name carries a credential, going by the name alone: `Authorization`,
/// `Proxy-Authorization`, `Cookie`, and any name with `auth`, `token`, `secret`, `password`,
/// `credential` or `key` in it.
pub fn is_credential_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "auth",
        "cookie",
        "token",
        "secret",
        "password",
        "credential",
        "key",
    ]
    .iter()
    .any(|part| name.contains(part))
}

/// Finds the credentials of a request in text and replaces them. See the [module](self) for what
/// it finds and for the rule on short credentials.
///
/// Text without a credential comes back borrowed, byte for byte. `Debug` shows no credential.
///
/// ```
/// use gadk_platform::redact::Redactor;
///
/// let mut redactor = Redactor::new();
/// redactor.add_header("authorization", b"Bearer s3cret-token");
/// assert_eq!(
///     redactor.redact_str("cannot accept Bearer s3cret-token here"),
///     "cannot accept <redacted> here"
/// );
/// assert_eq!(redactor.redact_str("?t=s3cret%2Dtoken"), "?t=<redacted>");
/// ```
#[derive(Clone, Default)]
pub struct Redactor {
    needles: Vec<Needle>,
    /// The bytes a needle, encoded or not, can start with.
    starts: Option<Box<[bool; 256]>>,
    longest: usize,
}

/// One text that is looked for.
#[derive(Clone, PartialEq, Eq)]
struct Needle {
    bytes: Vec<u8>,
    /// How many of the first bytes are the scheme and its space (compared without case).
    scheme: usize,
    /// Only a match that no letter or digit follows counts.
    bounded: bool,
    base64: bool,
}

/// A place in a text to replace.
struct Match {
    start: usize,
    end: usize,
    /// `Some(n)`: a base64 form of `n` characters.
    filler: Option<usize>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor").finish_non_exhaustive()
    }
}

impl Redactor {
    /// A redactor that finds nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether there is nothing to look for.
    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    /// Looks for `secret`, unless it is shorter than [`MIN_SECRET_LEN`].
    pub fn add_secret(&mut self, secret: impl AsRef<[u8]>) {
        let secret = secret.as_ref();
        if secret.len() < MIN_SECRET_LEN {
            return;
        }
        self.push(secret.to_vec(), 0, false, false);
        for skip in 0..3 {
            for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
                self.push(base64_core(engine, secret, skip), 0, false, true);
            }
        }
    }

    /// Looks for the credential in a header sent as `name: value`. A header that is no secret,
    /// such as `User-Agent`, is ignored.
    pub fn add_header(&mut self, name: &str, value: &[u8]) {
        if PUBLIC_HEADERS.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return;
        }
        let value = value.trim_ascii();
        if name.eq_ignore_ascii_case("cookie") {
            for cookie in value.split(|b| *b == b';') {
                let at = cookie.iter().position(|b| *b == b'=').map_or(0, |i| i + 1);
                self.add_secret(cookie[at..].trim_ascii().trim_matches_quotes());
            }
            return;
        }
        let Some((scheme, secret)) = split_scheme(value) else {
            self.add_secret(value);
            return;
        };
        if secret.is_empty() {
            return;
        }
        self.push(
            value.to_vec(),
            value.len() - secret.len(),
            secret.len() < MIN_SECRET_LEN,
            false,
        );
        self.add_secret(secret);
        if scheme.eq_ignore_ascii_case(b"basic")
            && let Ok(pair) = STANDARD_NO_PAD.decode(secret.trim_end_matches_byte(b'='))
        {
            self.add_secret(&pair);
            if let Some(at) = pair.iter().position(|b| *b == b':') {
                // `key:` is how an API key is sent as the user name.
                let password = &pair[at + 1..];
                self.add_secret(if password.is_empty() {
                    &pair[..at]
                } else {
                    password
                });
            }
        }
    }

    fn push(&mut self, bytes: Vec<u8>, scheme: usize, bounded: bool, base64: bool) {
        let needle = Needle {
            bytes,
            scheme,
            bounded,
            base64,
        };
        if needle.bytes.is_empty() || self.needles.contains(&needle) {
            return;
        }
        let starts = self.starts.get_or_insert_with(|| {
            let mut starts = Box::new([false; 256]);
            // An encoded character can start with one of these.
            for b in *b"%\\&" {
                starts[usize::from(b)] = true;
            }
            starts
        });
        let first = needle.bytes[0];
        for b in [
            first,
            first.to_ascii_lowercase(),
            first.to_ascii_uppercase(),
        ] {
            starts[usize::from(b)] = true;
        }
        self.longest = self.longest.max(needle.bytes.len());
        self.needles.push(needle);
    }

    /// The first match at or after `from`: the earliest, and of those the longest. With `cut`, a
    /// needle may also run past the end of `text`.
    fn find(&self, text: &[u8], from: usize, cut: bool) -> Option<Match> {
        let starts = self.starts.as_deref()?;
        (from..text.len())
            .filter(|i| starts[usize::from(text[*i])])
            .find_map(|start| {
                self.needles
                    .iter()
                    .filter_map(|n| Some((n, n.match_at(text, start, cut)?)))
                    .max_by_key(|(_, end)| *end)
                    .map(|(n, end)| Match {
                        start,
                        end,
                        filler: n.base64.then_some(n.bytes.len()),
                    })
            })
    }

    /// Whether `text` holds a credential.
    pub fn is_in(&self, text: &[u8]) -> bool {
        self.find(text, 0, false).is_some()
    }

    /// `text` with every credential replaced.
    pub fn redact_bytes<'a>(&self, text: &'a [u8]) -> Cow<'a, [u8]> {
        self.replace(text, false)
    }

    /// [`redact_bytes`](Self::redact_bytes) for a text whose end was cut off, perhaps inside a
    /// credential: a beginning of a credential at the end of `text` is replaced too.
    pub fn redact_cut_bytes<'a>(&self, text: &'a [u8]) -> Cow<'a, [u8]> {
        self.replace(text, true)
    }

    /// `text` with every credential replaced.
    pub fn redact_str<'a>(&self, text: &'a str) -> Cow<'a, str> {
        into_text(self.replace(text.as_bytes(), false), text)
    }

    /// [`redact_cut_bytes`](Self::redact_cut_bytes) for a `str`.
    pub fn redact_cut_str<'a>(&self, text: &'a str) -> Cow<'a, str> {
        into_text(self.replace(text.as_bytes(), true), text)
    }

    fn replace<'a>(&self, text: &'a [u8], cut: bool) -> Cow<'a, [u8]> {
        let Some(first) = self.find(text, 0, cut) else {
            return Cow::Borrowed(text);
        };
        let mut out = Vec::with_capacity(text.len());
        let mut at = 0;
        let mut next = Some(first);
        while let Some(m) = next {
            out.extend_from_slice(&text[at..m.start]);
            at = m.end;
            match m.filler {
                None => out.extend_from_slice(REDACTED.as_bytes()),
                Some(len) => {
                    // The characters next to the match hold bits of the credential's ends.
                    if let Some(last) = out.last_mut()
                        && is_base64(*last)
                    {
                        *last = b'A';
                    }
                    out.resize(out.len() + len, b'A');
                    if text.get(at).copied().is_some_and(is_base64) {
                        out.push(b'A');
                        at += 1;
                    }
                }
            }
            next = self.find(text, at, cut);
        }
        out.extend_from_slice(&text[at..]);
        Cow::Owned(out)
    }

    /// Replaces every credential in the strings, object keys and numbers of `value`; returns
    /// whether there was one.
    pub fn redact_json(&self, value: &mut Value) -> bool {
        match value {
            Value::Null | Value::Bool(_) => false,
            Value::Number(n) => {
                let hit = self.is_in(n.to_string().as_bytes());
                if hit {
                    *value = Value::from(REDACTED);
                }
                hit
            }
            Value::String(s) => match self.redact_str(s) {
                Cow::Borrowed(_) => false,
                Cow::Owned(clean) => {
                    *s = clean;
                    true
                }
            },
            // No `any`: it would stop at the first hit.
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |hit, item| self.redact_json(item) | hit),
            Value::Object(map) => {
                let mut hit = false;
                if map.keys().any(|k| self.is_in(k.as_bytes())) {
                    hit = true;
                    *map = std::mem::take(map)
                        .into_iter()
                        .map(|(k, v)| (self.redact_str(&k).into_owned(), v))
                        .collect();
                }
                map.values_mut()
                    .fold(hit, |hit, item| self.redact_json(item) | hit)
            }
        }
    }

    /// `body` with every credential replaced, as JSON when it is JSON (so that it still is),
    /// else as text.
    pub fn redact_body<'a>(&self, body: &'a [u8]) -> Cow<'a, [u8]> {
        if !self.is_in(body) {
            return Cow::Borrowed(body);
        }
        if let Ok(mut value) = serde_json::from_slice::<Value>(body)
            && self.redact_json(&mut value)
        {
            return Cow::Owned(value.to_string().into_bytes());
        }
        self.redact_bytes(body)
    }

    /// Whether the JSON text of `value` holds a credential. The text is not kept, so this is
    /// cheap for a large `value`. A `value` that does not serialize counts as one that does.
    pub fn is_in_json_of(&self, value: &impl serde::Serialize) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut scan = Scan {
            redactor: self,
            window: Vec::new(),
            overlap: self.longest.saturating_mul(MAX_ENCODED),
            found: false,
        };
        serde_json::to_writer(&mut scan, value).is_err() || scan.found || self.is_in(&scan.window)
    }
}

/// Looks through what is written to it, piece by piece, and stops the writer at a match.
struct Scan<'a> {
    redactor: &'a Redactor,
    window: Vec<u8>,
    /// How much of a window the next one repeats: the longest match.
    overlap: usize,
    found: bool,
}

/// The bytes a [`Scan`] looks through at a time.
const SCAN_BYTES: usize = 64 << 10;

impl std::io::Write for Scan<'_> {
    fn write(&mut self, piece: &[u8]) -> std::io::Result<usize> {
        let piece = &piece[..piece.len().min(SCAN_BYTES)];
        self.window.extend_from_slice(piece);
        if self.window.len() >= SCAN_BYTES + self.overlap {
            if self.redactor.is_in(&self.window) {
                self.found = true;
                return Err(std::io::Error::other("found"));
            }
            let done = self.window.len() - self.overlap;
            self.window.drain(..done);
        }
        Ok(piece.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Needle {
    /// The end of the match at `start`.
    fn match_at(&self, text: &[u8], start: usize, cut: bool) -> Option<usize> {
        if text[start..].starts_with(&self.bytes) {
            return self.accept(text, start + self.bytes.len());
        }
        // Bounds the work on a text made to be ambiguous.
        let mut steps = self.bytes.len() * 8 + 64;
        let end = self.walk(text, start, 0, cut, &mut steps)?;
        self.accept(text, end)
    }

    fn accept(&self, text: &[u8], end: usize) -> Option<usize> {
        let followed = text.get(end).is_some_and(u8::is_ascii_alphanumeric);
        (!(self.bounded && followed)).then_some(end)
    }

    /// Matches `self.bytes[j..]` at `i`, each byte plain or encoded.
    fn walk(
        &self,
        text: &[u8],
        mut i: usize,
        mut j: usize,
        cut: bool,
        steps: &mut usize,
    ) -> Option<usize> {
        while let Some(&want) = self.bytes.get(j) {
            *steps = steps.checked_sub(1)?;
            let rest = text.get(i..)?;
            if cut && self.is_cut(j) && ends_inside_a_char(rest) {
                return Some(text.len());
            }
            let plain = rest
                .first()
                .is_some_and(|b| *b == want || (j < self.scheme && b.eq_ignore_ascii_case(&want)));
            let mut encoded = Encoded::default();
            encoded.find(rest, want);
            let mut ends = encoded.ends().chain(plain.then_some(1));
            let first = ends.next()?;
            for other in ends {
                if let Some(end) = self.walk(text, i + other, j + 1, cut, steps) {
                    return Some(end);
                }
            }
            i += first;
            j += 1;
        }
        Some(i)
    }

    /// Whether `matched` bytes are enough to take the end of a cut text for this credential.
    fn is_cut(&self, matched: usize) -> bool {
        if self.scheme > 0 {
            matched > self.scheme
        } else if self.base64 {
            matched >= MIN_CUT_BASE64
        } else {
            matched >= MIN_CUT
        }
    }
}

/// The lengths of the encoded forms of one byte at the start of a text.
#[derive(Default)]
struct Encoded {
    lens: [usize; 4],
    count: usize,
}

impl Encoded {
    fn ends(&self) -> impl Iterator<Item = usize> + '_ {
        self.lens[..self.count].iter().copied()
    }

    fn add(&mut self, len: usize) {
        if self.count < self.lens.len() {
            self.lens[self.count] = len;
            self.count += 1;
        }
    }

    fn find(&mut self, rest: &[u8], want: u8) {
        match rest.first() {
            Some(b'+') if want == b' ' => self.add(1),
            // `%2F`, and `%252F` where it was encoded again.
            Some(b'%') => {
                let mut at = 1;
                for _ in 0..3 {
                    if hex(rest, at, 2) == Some(u32::from(want)) {
                        self.add(at + 2);
                    }
                    if !rest[at..].starts_with(b"25") {
                        break;
                    }
                    at += 2;
                }
            }
            // `\/`, `\"`, `\\` and `\u002f`; more backslashes where JSON is inside JSON.
            Some(b'\\') => {
                let head = &rest[..rest.len().min(MAX_ENCODED)];
                let run = head.iter().take_while(|b| **b == b'\\').count();
                if want == b'\\' {
                    for len in [2, 4, 8] {
                        if run >= len {
                            self.add(len);
                        }
                    }
                }
                if run > MAX_ENCODED - 5 {
                    return;
                }
                match rest.get(run) {
                    Some(b'u') if hex(rest, run + 1, 4) == Some(u32::from(want)) => {
                        self.add(run + 5);
                    }
                    Some(b) if *b == want && matches!(want, b'/' | b'"' | b'\'') => {
                        self.add(run + 1);
                    }
                    _ => {}
                }
            }
            Some(b'&') => {
                let head = &rest[1..rest.len().min(MAX_ENCODED)];
                if let Some(end) = head.iter().position(|b| *b == b';')
                    && entity(&head[..end]) == Some(u32::from(want))
                {
                    self.add(end + 2);
                }
            }
            _ => {}
        }
    }
}

/// The number `len` hexadecimal digits at `at` give.
fn hex(text: &[u8], at: usize, len: usize) -> Option<u32> {
    text.get(at..at + len)?
        .iter()
        .try_fold(0, |n, b| Some(n * 16 + char::from(*b).to_digit(16)?))
}

/// The character the HTML entity `&name;` stands for.
fn entity(name: &[u8]) -> Option<u32> {
    let name = std::str::from_utf8(name).ok()?;
    if let Some(number) = name.strip_prefix('#') {
        return match number.strip_prefix(['x', 'X']) {
            Some(number) => u32::from_str_radix(number, 16).ok(),
            None => number.parse().ok(),
        };
    }
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => return None,
    };
    Some(u32::from(c))
}

/// Whether a text that was cut ends at the start of `rest` or inside the encoded character there.
fn ends_inside_a_char(rest: &[u8]) -> bool {
    if rest.len() > MAX_ENCODED {
        return false;
    }
    match rest.first() {
        None => true,
        Some(b'%') => {
            let mut digits = &rest[1..];
            while let Some(more) = digits.strip_prefix(b"25") {
                digits = more;
            }
            digits.len() < 2 && digits.iter().all(u8::is_ascii_hexdigit)
        }
        Some(b'\\') => {
            let run = rest.iter().take_while(|b| **b == b'\\').count();
            match rest[run..].split_first() {
                None => true,
                Some((b'u', digits)) => {
                    digits.len() < 4 && digits.iter().all(u8::is_ascii_hexdigit)
                }
                Some(_) => false,
            }
        }
        Some(b'&') => {
            rest.len() < 7
                && rest[1..]
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'#')
        }
        Some(_) => false,
    }
}

/// The characters of `secret`'s base64 form behind `skip` other bytes that depend on `secret`
/// alone.
fn base64_core(engine: &GeneralPurpose, secret: &[u8], skip: usize) -> Vec<u8> {
    let mut bytes = vec![0; skip];
    bytes.extend_from_slice(secret);
    let whole = bytes.len() * 8 / 6;
    let first = (skip * 8).div_ceil(6);
    engine.encode(&bytes).as_bytes()[first..whole].to_vec()
}

fn is_base64(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_')
}

/// `scheme` and the rest of `scheme rest`.
fn split_scheme(value: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = value.iter().position(|b| *b == b' ')?;
    let scheme = &value[..at];
    let is_word = scheme
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    is_word.then(|| (scheme, value[at..].trim_ascii_start()))
}

fn into_text<'a>(bytes: Cow<'_, [u8]>, text: &'a str) -> Cow<'a, str> {
    match bytes {
        Cow::Borrowed(_) => Cow::Borrowed(text),
        Cow::Owned(bytes) => Cow::Owned(match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        }),
    }
}

/// Trimming that `[u8]` does not have.
trait Trim {
    fn trim_matches_quotes(&self) -> &[u8];
    fn trim_end_matches_byte(&self, byte: u8) -> &[u8];
}

impl Trim for [u8] {
    fn trim_matches_quotes(&self) -> &[u8] {
        match self {
            [b'"', inner @ .., b'"'] => inner,
            _ => self,
        }
    }

    fn trim_end_matches_byte(&self, byte: u8) -> &[u8] {
        let end = self.iter().rposition(|b| *b != byte).map_or(0, |i| i + 1);
        &self[..end]
    }
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;
