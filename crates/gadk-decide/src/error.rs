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

//! The error type.

use std::time::Duration;

use gadk_model::ModelError;

/// Why a decision failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DecideError {
    /// The request or the backend settings break a rule; no model call was made.
    #[error("invalid decision request: {0}")]
    Invalid(String),
    /// A question got no usable samples and at least one of its calls failed; holds the
    /// first such failure.
    #[error("model call failed: {0}")]
    Model(#[from] ModelError),
    /// Too few usable samples to answer `question`.
    #[error("question {question:?}: only {valid} usable samples, {required} required")]
    #[non_exhaustive]
    Incomplete {
        /// The question ID.
        question: String,
        /// Usable samples received.
        valid: usize,
        /// Usable samples required.
        required: usize,
    },
    /// The decision's timeout passed before every question had enough usable samples. Once the
    /// deadline has passed, any question short of usable samples fails with this error, even if
    /// its own calls failed with errors.
    #[error("decision timed out after {after:?}")]
    #[non_exhaustive]
    Timeout {
        /// The configured timeout.
        after: Duration,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_display() {
        let e = DecideError::Timeout {
            after: Duration::from_secs(2),
        };
        assert_eq!(e.to_string(), "decision timed out after 2s");
    }
}
