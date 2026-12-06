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

//! Agent Engine code-execution sandboxes.
//!
//! A sandbox (a `SandboxEnvironment` under a reasoning engine) runs Python or JavaScript code
//! sent to it with [`SandboxClient::execute`]. A sandbox keeps its state between executes:
//! variables, imports and files written by one execute are there for the next. Every execute
//! resets the sandbox's time to live, so a sandbox in use does not expire; an idle one expires
//! when its TTL runs out and is then no longer usable. Each execute request and each response is
//! limited to 100 MB of files.
//!
//! Requests follow the Vertex AI `v1beta1` REST API: `$alt=json;enum-encoding=int`, the
//! `x-goog-request-params` routing header and protojson (camelCase) bodies. `create` and
//! `delete` wait for their long-running operation, polled at `/v1beta1/{operation name}`, for at
//! most [`SandboxOptions::operation_timeout`]. Requests are authenticated with Application
//! Default Credentials unless credentials are given.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! use gadk_vertexai::sandbox::{ExecuteRequest, SandboxClient, SandboxOptions, SandboxSpec};
//! let client = SandboxClient::new("us-central1", SandboxOptions::default())?;
//! let sandbox = client
//!     .create(
//!         "projects/my-project/locations/us-central1/reasoningEngines/123",
//!         &SandboxSpec::new(),
//!     )
//!     .await?;
//! let result = client
//!     .execute(&sandbox.name, &ExecuteRequest::new("print(1 + 1)"))
//!     .await?;
//! println!("{}", result.stdout);
//! client.delete(&sandbox.name).await?;
//! # Ok(()) }
//! ```

mod client;
mod tool;

pub use client::{
    ExecuteRequest, ExecuteResult, Sandbox, SandboxClient, SandboxFile, SandboxLanguage,
    SandboxMachine, SandboxOptions, SandboxSpec, SandboxState, location_of,
};
pub use tool::{SANDBOX_STATE_KEY, SandboxCodeExecution, SandboxTarget};
