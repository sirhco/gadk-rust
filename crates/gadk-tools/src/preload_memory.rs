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

//! The `preload_memory` tool.
//!
//! The model never calls this tool, unlike `load_memory`. On every model request it searches
//! memory with the user's current query and puts the matching past conversations into the system
//! instruction. It has no declaration, so the flow never packs it.

use std::any::Any;
use std::sync::Arc;

use async_trait::async_trait;
use gadk_agent::tool_util::append_instructions;
use gadk_agent::{Context, Tool, ToolError};
use gadk_memory::MemoryEntry;
use gadk_model::LlmRequest;
use gadk_platform::{time_text, time_unix};
use jiff::Timestamp;

use crate::go_fmt::wrap_err;

/// The timestamp `0001-01-01T00:00:00Z` as Unix seconds: the "unset" time.
const GO_ZERO_UNIX_SECONDS: i64 = -62_135_596_800;

/// A `preload_memory` tool.
pub fn new() -> Arc<dyn Tool> {
    Arc::new(PreloadMemoryTool)
}

/// The `preload_memory` tool.
struct PreloadMemoryTool;

#[async_trait]
impl Tool for PreloadMemoryTool {
    fn name(&self) -> &str {
        "preload_memory"
    }

    fn description(&self) -> &str {
        "Preloads relevant memory for the current user."
    }

    /// Searches memory and adds the matching past conversations to the system instruction. The
    /// query is every non-empty text part of the user content joined with spaces (thought parts
    /// included). A missing user content or an empty query is a no-op.
    async fn process_request(&self, ctx: &Context, req: &mut LlmRequest) -> Result<(), ToolError> {
        let Some(content) = ctx.user_content() else {
            return Ok(());
        };
        let query = content
            .parts
            .iter()
            .filter(|p| !p.text.is_empty())
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if query.is_empty() {
            return Ok(());
        }
        let resp = ctx
            .search_memory(&query)
            .await
            .map_err(|e| wrap_err("preload memory search failed", e))?;
        if resp.memories.is_empty() {
            return Ok(());
        }
        let memory_text = format_memories(&resp.memories);
        if memory_text.is_empty() {
            return Ok(());
        }
        // No trailing newline after the closing tag.
        let instructions = format!(
            "The following content is from your previous conversations with the user.\nThey may be useful for answering the user's current query.\n<PAST_CONVERSATIONS>\n{memory_text}\n</PAST_CONVERSATIONS>"
        );
        append_instructions(req, &[&instructions]);
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Formats the memories for the instruction. Entries with no text are skipped. A `Time:` line
/// (RFC 3339, no fraction) precedes the text when the timestamp is set, and the text is
/// `<author>: <text>` when there is an author.
fn format_memories(memories: &[MemoryEntry]) -> String {
    let mut lines = Vec::new();
    for mem in memories {
        let text = extract_text(mem);
        if text.is_empty() {
            continue;
        }
        if let Some(ts) = mem.timestamp.filter(|t| !is_go_zero(*t)) {
            lines.push(format!(
                "Time: {}",
                time_text::format_pattern(ts, "%Y-%m-%dT%H:%M:%SZ")
            ));
        }
        if mem.author.is_empty() {
            lines.push(text);
        } else {
            lines.push(format!("{}: {text}", mem.author));
        }
    }
    lines.join("\n")
}

/// Whether the time is the "unset" time (`0001-01-01T00:00:00Z`).
fn is_go_zero(t: Timestamp) -> bool {
    time_unix::secs(t) == GO_ZERO_UNIX_SECONDS && time_unix::subsec_nanos(t) == 0
}

/// The non-empty, non-thought part texts joined with one space.
fn extract_text(mem: &MemoryEntry) -> String {
    let Some(content) = &mem.content else {
        return String::new();
    };
    content
        .parts
        .iter()
        .filter(|p| !p.text.is_empty() && !p.thought)
        .map(|p| p.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use gadk_genai::Content;
    use serde_json::{Value, json};

    use super::*;

    /// The instruction lines of memories with a time, recorded from gadk 0.5.x. Do not edit the
    /// data file.
    #[test]
    fn times_match_the_recording() {
        let entry = |secs, nanos| MemoryEntry {
            content: Some(Content::from_text("t", "user")),
            timestamp: Some(time_unix::from_unix(secs, nanos).unwrap()),
            ..Default::default()
        };
        let got = json!(
            [
                entry(1_767_323_045, 123_456_789),
                entry(1_767_323_045, 0),
                entry(-2, 999_999_500),
                entry(GO_ZERO_UNIX_SECONDS, 0),
                entry(GO_ZERO_UNIX_SECONDS, 1),
            ]
            .map(|e| format_memories(&[e]))
        );
        let recorded: Value =
            serde_json::from_str(include_str!("../testdata/time/preload_memory.json")).unwrap();
        assert_eq!(got, recorded);
    }
}
