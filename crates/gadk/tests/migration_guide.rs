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

//! Every compiled Rust block of the migration guide is a block of the example.

#[test]
fn guide_blocks_are_in_the_example() {
    let guide = include_str!("../../../docs/migrating-to-0.6.md");
    let example: String = include_str!("../examples/migrating_to_0_6.rs")
        .lines()
        .map(|l| format!("{}\n", l.trim()))
        .collect();
    let blocks: Vec<String> = guide
        .split("```rust\n")
        .skip(1)
        .filter_map(|rest| rest.split("```").next())
        .map(|b| b.lines().map(|l| format!("{}\n", l.trim())).collect())
        .collect();
    assert_eq!(blocks.len(), 3);
    for b in blocks {
        assert!(example.contains(&b), "not in the example:\n{b}");
    }
}
