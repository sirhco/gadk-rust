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

//! The code blocks of docs/migrating-to-0.6.md.
//!
//! `cargo run -p gadk --example migrating_to_0_6`

use gadk::jiff::{SignedDuration, Timestamp};
use gadk::platform::time_text::{self, Fraction};
use gadk::platform::time_unix;

fn main() {
    // guide: types
    let now: Timestamp = Timestamp::now();
    let yesterday = now - SignedDuration::from_hours(24);
    let elapsed: SignedDuration = now.duration_since(yesterday);
    println!("{} s", elapsed.as_secs());
    // end

    // guide: text
    let t = time_text::parse("2026-01-02T03:04:05.1Z").unwrap_or(Timestamp::UNIX_EPOCH);
    assert_eq!(time_text::format(t), "2026-01-02T03:04:05.100Z");
    assert_eq!(
        time_text::format_with(t, Fraction::Secs),
        "2026-01-02T03:04:05Z"
    );
    // end

    // guide: unix
    let (secs, nanos) = (time_unix::secs(t), time_unix::subsec_nanos(t));
    assert_eq!(time_unix::from_unix(secs, nanos), Some(t));
    // end
}
