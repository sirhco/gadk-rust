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

//! The connection's details and the entity and action schemas, read from the Integration
//! Connectors API.

/// What every execute request names: the connection's resource name, its service directory and
/// its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionDetails {
    /// `projects/{p}/locations/{l}/connections/{c}`.
    pub(crate) name: String,
    /// `tlsServiceDirectory` when the connection has a host, else `serviceDirectory`.
    pub(crate) service_name: String,
    /// The host; empty when the connection has none.
    pub(crate) host: String,
}
