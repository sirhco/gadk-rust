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

//! The hooks a caller gives [`Registry::builder`](crate::Registry::builder) to choose an
//! `LlmAgent`'s model and instruction.

use std::sync::Arc;

use futures::future::BoxFuture;
use gadk_engine::llm::InstructionProvider;
use gadk_model::Llm;

use crate::ConfigError;

/// Turns the `model` text of an `LlmAgent` file into a model. With one set, the loader never
/// checks for a Gemini model name and never reads `GOOGLE_API_KEY`.
pub trait ModelResolver: Send + Sync {
    /// The model for `model`, as written in the file of the agent named `agent_name`.
    fn resolve<'a>(
        &'a self,
        model: &'a str,
        agent_name: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn Llm>, ConfigError>>;
}

/// Turns the `instruction_prompt` text of an `LlmAgent` file into its instruction.
pub trait InstructionResolver: Send + Sync {
    /// The instruction provider for the prompt named `prompt`.
    fn resolve(&self, prompt: &str) -> Result<InstructionProvider, ConfigError>;
}
