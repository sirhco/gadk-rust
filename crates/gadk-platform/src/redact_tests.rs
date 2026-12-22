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

use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use serde_json::json;

use super::*;

const TOKEN: &str = "s3cret/to+ken=%&\"x\\y'z";

fn bearer(token: &str) -> Redactor {
    let mut r = Redactor::new();
    r.add_header("Authorization", format!("Bearer {token}").as_bytes());
    r
}

fn percent(s: &str) -> String {
    s.bytes().map(|b| format!("%{b:02x}")).collect()
}

fn json_string(s: &str) -> String {
    let quoted = serde_json::to_string(s).unwrap();
    quoted[1..quoted.len() - 1].to_owned()
}

#[test]
fn every_form_of_the_credential_is_replaced() {
    let html = TOKEN
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('/', "&#x2F;");
    let once = json_string(TOKEN);
    let forms = [
        TOKEN.to_owned(),
        percent(TOKEN),
        percent(TOKEN).to_uppercase(),
        percent(TOKEN).replace('%', "%25"),
        once.clone(),
        once.replace('/', "\\/"),
        once.replace('+', "\\u002B"),
        json_string(&once),
        json_string(&json_string(&once.replace('/', "\\/"))),
        html,
    ];
    let r = bearer(TOKEN);
    for form in forms {
        assert_eq!(
            r.redact_str(&format!("a {form} b")),
            "a <redacted> b",
            "{form}"
        );
        assert_eq!(r.redact_str(&form), "<redacted>", "{form}");
    }
    assert_eq!(r.redact_str(&format!("[bearer {TOKEN}]")), "[<redacted>]");
    assert_eq!(
        r.redact_str(&format!("{TOKEN}{TOKEN},{TOKEN}")),
        "<redacted><redacted>,<redacted>"
    );
}

#[test]
fn a_space_may_be_a_plus() {
    let mut r = Redactor::new();
    r.add_secret("two words+more");
    assert_eq!(r.redact_str("k=two+words%2Bmore&x=1"), "k=<redacted>&x=1");
}

#[test]
fn base64_text_still_decodes() {
    let r = bearer("s3cret-token-1234");
    for engine in [&STANDARD, &URL_SAFE] {
        for skip in 0..6 {
            let before = "x".repeat(skip);
            let plain = format!("{before}s3cret-token-1234 tail??>>");
            let clean = r.redact_str(&engine.encode(&plain)).into_owned();
            let decoded = engine.decode(&clean).unwrap();
            assert_eq!(decoded.len(), plain.len());
            assert!(
                !decoded
                    .windows(4)
                    .any(|w| b"s3cret-token-1234".windows(4).any(|t| t == w))
            );
            // One character on each side goes too.
            assert!(decoded.starts_with(&before.as_bytes()[..skip.saturating_sub(1)]));
            assert!(decoded.ends_with(b"tail??>>"));
        }
    }
}

#[test]
fn basic_and_cookie_values_are_known_in_parts() {
    let mut r = Redactor::new();
    let pair = STANDARD.encode("alice:pa55word-long");
    r.add_header("authorization", format!("Basic {pair}").as_bytes());
    assert_eq!(r.redact_str(&format!("Basic {pair}")), "<redacted>");
    assert_eq!(r.redact_str(&pair), "<redacted>");
    assert_eq!(r.redact_str("alice:pa55word-long"), "<redacted>");
    assert_eq!(r.redact_str("alice, pa55word-long"), "alice, <redacted>");

    let mut r = Redactor::new();
    r.add_header(
        "authorization",
        format!("Basic {}", STANDARD.encode("sk_live_key:")).as_bytes(),
    );
    assert_eq!(r.redact_str("key sk_live_key"), "key <redacted>");

    let mut r = Redactor::new();
    r.add_header("Cookie", b"sid=abcdefgh1; theme=dark; q=\"quoted-one\"");
    assert_eq!(
        r.redact_str("sid=abcdefgh1, theme=dark, quoted-one"),
        "sid=<redacted>, theme=dark, <redacted>"
    );
}

#[test]
fn a_short_credential_needs_its_scheme() {
    let r = bearer("test");
    for text in ["a test", "Bearer tests", "Bearer of a test", "Bearer"] {
        assert_eq!(r.redact_str(text), text);
    }
    assert_eq!(r.redact_str("sent Bearer test."), "sent <redacted>.");
    assert_eq!(r.redact_str("Bearer%20test"), "<redacted>");

    let mut r = Redactor::new();
    r.add_header("x-api-key", b"test");
    r.add_secret("1234567");
    assert!(r.is_empty());
    r.add_secret("12345678");
    assert_eq!(r.redact_str("n 12345678"), "n <redacted>");
}

#[test]
fn a_public_header_is_not_a_secret() {
    let mut r = Redactor::new();
    r.add_header("User-Agent", b"some-long-agent/1.0");
    r.add_header("x-goog-user-project", b"my-long-project");
    assert!(r.is_empty());
    assert!(is_credential_header("X-Api-Key"));
    assert!(!is_credential_header("X-Client"));
}

#[test]
fn a_part_at_the_end_of_a_cut_text_is_replaced() {
    let r = bearer(TOKEN);
    for (form, min) in [
        (TOKEN.to_owned(), 4),
        (percent(TOKEN), 12),
        (json_string(&json_string(TOKEN)), 4),
        (TOKEN.replace('&', "&amp;"), 4),
    ] {
        for keep in min..form.len() {
            let text = format!("abc {}", &form[..keep]);
            assert_eq!(r.redact_cut_str(&text), "abc <redacted>", "{text}");
        }
    }
    // Behind the scheme one character is enough; without a cut nothing is.
    assert_eq!(r.redact_cut_str("x Bearer s"), "x <redacted>");
    assert_eq!(r.redact_str("x Bearer s3cret"), "x Bearer s3cret");
    assert_eq!(r.redact_cut_str("the Bearer "), "the Bearer ");
    assert_eq!(r.redact_cut_str("a s3c"), "a s3c");
    let encoded = STANDARD.encode(TOKEN);
    let clean = r.redact_cut_str(&encoded[..14]);
    assert!(clean.bytes().all(|b| b == b'A'), "{clean}");
}

#[test]
fn other_text_is_borrowed() {
    let r = bearer(TOKEN);
    let text = "Bearer s3cret/to %73 \\u0073 &amp; \u{e9}\u{20ac} s3cret/to+ken";
    assert!(matches!(r.redact_str(text), Cow::Borrowed(t) if t == text));
    let binary: Vec<u8> = (0..=255).cycle().take(10_000).collect();
    assert!(matches!(r.redact_bytes(&binary), Cow::Borrowed(_)));
    assert!(matches!(r.redact_body(b"{\"a\" : 1.50}"), Cow::Borrowed(_)));
    assert!(matches!(Redactor::new().redact_str(text), Cow::Borrowed(_)));
}

#[test]
fn json_keeps_its_shape() {
    let mut r = Redactor::new();
    r.add_secret("12345678");
    let mut value = json!({
        "a": ["x 12345678", 12345678, 1, null, true],
        "k12345678": {"b": "ok"},
        "in": json!({"t": "12345678"}).to_string(),
    });
    let body = value.to_string();
    let want = json!({
        "a": ["x <redacted>", "<redacted>", 1, null, true],
        "k<redacted>": {"b": "ok"},
        "in": json!({"t": "<redacted>"}).to_string(),
    });
    assert!(r.redact_json(&mut value));
    assert_eq!(value, want);
    assert!(!r.redact_json(&mut value));
    assert_eq!(
        serde_json::from_slice::<Value>(&r.redact_body(body.as_bytes())).unwrap(),
        want
    );
    assert_eq!(&*r.redact_body(b"no json 12345678"), b"no json <redacted>");
}

#[test]
fn a_large_value_is_scanned_in_pieces() {
    let r = bearer(TOKEN);
    let overlap = r.longest * MAX_ENCODED;
    for near in [SCAN_BYTES, SCAN_BYTES + overlap, 2 * SCAN_BYTES + overlap] {
        for off in (0..60).step_by(7) {
            let pad = "x".repeat(near - 30 + off);
            assert!(r.is_in_json_of(&json!([pad, TOKEN, pad])), "{near} {off}");
            assert!(r.is_in_json_of(&json!([format!("{pad}{TOKEN}{pad}")])));
        }
    }
    assert!(!r.is_in_json_of(&json!(["x".repeat(300_000)])));
}

#[test]
fn ambiguous_text_takes_bounded_time() {
    let r = bearer(&"%25".repeat(2000));
    let text = "%25".repeat(6000);
    let start = std::time::Instant::now();
    let _ = r.redact_str(&text);
    let r = bearer(&"\\".repeat(4000));
    let _ = r.redact_str(&"\\".repeat(20_000));
    assert!(start.elapsed() < std::time::Duration::from_secs(20));
}

#[test]
fn debug_shows_no_credential() {
    assert_eq!(format!("{:?}", bearer(TOKEN)), "Redactor { .. }");
}
