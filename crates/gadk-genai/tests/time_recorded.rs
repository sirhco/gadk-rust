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

//! JSON text of every type with a time or duration field, recorded from gadk 0.5.x. The data
//! file maps the text read to the text written; do not edit it to make a test pass.

#![allow(clippy::unwrap_used, clippy::panic)]

use gadk_genai::*;
use pretty_assertions::assert_eq;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

fn check<T: Serialize + DeserializeOwned>(recorded: &Map<String, Value>, name: &str) {
    for (text, want) in recorded[name].as_object().unwrap() {
        let value: T =
            serde_json::from_str(text).unwrap_or_else(|e| panic!("{name} {text}: {e}"));
        let got = serde_json::to_string(&value).unwrap();
        assert_eq!(Some(got.as_str()), want.as_str(), "{name} {text}");
    }
}

#[test]
fn types_match_the_recording() {
    let recorded: Map<String, Value> =
        serde_json::from_str(include_str!("../testdata/time/types.json")).unwrap();
    assert_eq!(recorded.len(), 10);
    check::<GenerateContentResponse>(&recorded, "GenerateContentResponse");
    check::<File>(&recorded, "File");
    check::<Interval>(&recorded, "Interval");
    check::<ModelStatus>(&recorded, "ModelStatus");
    check::<VideoMetadata>(&recorded, "VideoMetadata");
    check::<Transcription>(&recorded, "Transcription");
    check::<LiveServerGoAway>(&recorded, "LiveServerGoAway");
    check::<VoiceActivity>(&recorded, "VoiceActivity");
    check::<StreamableHTTPTransport>(&recorded, "StreamableHTTPTransport");
    check::<GroundingChunkMapsRoute>(&recorded, "GroundingChunkMapsRoute");
}
