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

//! Files a code-executing model response carries, saved as session artifacts.

use std::sync::Arc;

use gadk_agent::{AgentError, Artifacts};
use gadk_genai::Part;
use gadk_model::{LlmRequest, LlmResponse};

/// Whether the request asks the model to run code (a tool with `code_execution` set).
pub(crate) fn uses_code_execution(req: &LlmRequest) -> bool {
    req.config
        .as_ref()
        .is_some_and(|c| c.tools.iter().any(|t| t.code_execution.is_some()))
}

/// Saves the files a code-executing model response carries. For a final (not partial) response to
/// a request with code execution, and only when `artifacts` is available, every part with
/// `inline_data` is saved as `code_execution_<event_id>_<n>.<ext>` and replaced by the text
/// `Saved as artifact: <name>.` (keeping the part's thought signature). Other parts are kept.
/// The handle records each save in the step's artifact delta.
pub(crate) async fn save_code_execution_files(
    artifacts: Option<Arc<dyn Artifacts>>,
    req: &LlmRequest,
    resp: &mut LlmResponse,
    event_id: &str,
) -> Result<(), AgentError> {
    if resp.partial || !uses_code_execution(req) {
        return Ok(());
    }
    let (Some(artifacts), Some(content)) = (artifacts, resp.content.as_mut()) else {
        return Ok(());
    };
    let mut n = 0;
    for part in &mut content.parts {
        let Some(blob) = part.inline_data.clone() else {
            continue;
        };
        let name = format!(
            "code_execution_{event_id}_{n}.{}",
            gadk_artifact::file_extension(&blob.mime_type)
        );
        n += 1;
        artifacts
            .save(
                &name,
                Part {
                    inline_data: Some(blob),
                    ..Default::default()
                },
            )
            .await
            .map_err(|err| {
                AgentError::other(format!(
                    "failed to save code execution artifact {name}: {err}"
                ))
            })?;
        let thought_signature = part.thought_signature.clone();
        *part = Part {
            text: format!("Saved as artifact: {name}."),
            thought_signature,
            ..Default::default()
        };
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use gadk_genai::{GenerateContentConfig, Tool, ToolCodeExecution};
    use gadk_model::LlmRequest;

    use super::uses_code_execution;

    #[test]
    fn code_execution_is_read_from_the_request_tools() {
        assert!(!uses_code_execution(&LlmRequest::default()));
        let req = LlmRequest {
            config: Some(GenerateContentConfig {
                tools: vec![Tool {
                    code_execution: Some(ToolCodeExecution {}),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(uses_code_execution(&req));
    }
}
