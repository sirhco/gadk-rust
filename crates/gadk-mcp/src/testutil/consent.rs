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

//! A per-user credential provider for consent tests.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gadk_auth::{
    AuthContext, Bearer, ConsentRequiredError, ConsentResponse, Credential, CredentialProvider,
};

use super::lock;

/// Mints `Bearer token-of-<user>` (what [`HttpTestServer::user_bound`](super::HttpTestServer::user_bound)
/// accepts) for users who granted access, and asks every other user for consent under
/// [`ConsentProvider::KEY`]. Completing the consent grants the acting user.
#[derive(Default)]
#[non_exhaustive]
pub struct ConsentProvider {
    granted: Mutex<HashSet<String>>,
    completions: AtomicUsize,
}

impl ConsentProvider {
    /// The credential key of every consent request.
    pub const KEY: &'static str = "mcp-test";

    /// A provider where nobody has granted access yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `user` as having granted access.
    pub fn grant(&self, user: &str) {
        lock(&self.granted).insert(user.to_owned());
    }

    /// Withdraws `user`'s access: the next credential asks for consent again.
    pub fn revoke(&self, user: &str) {
        lock(&self.granted).remove(user);
    }

    /// How many consents were completed.
    pub fn completions(&self) -> usize {
        self.completions.load(Ordering::SeqCst)
    }
}

fn user_of(cx: &AuthContext) -> String {
    cx.identity
        .as_ref()
        .map(|id| id.user_id.clone())
        .unwrap_or_default()
}

#[async_trait::async_trait]
impl CredentialProvider for ConsentProvider {
    async fn credential(&self, cx: &AuthContext) -> Result<Arc<dyn Credential>, gadk_auth::Error> {
        let user = user_of(cx);
        if lock(&self.granted).contains(&user) {
            return Ok(Arc::new(Bearer {
                token: format!("token-of-{user}"),
            }));
        }
        Err(ConsentRequiredError {
            auth_uri: "https://auth.example/authorize".into(),
            nonce: format!("st-{user}"),
            key: Self::KEY.into(),
        }
        .into())
    }

    async fn complete_consent(
        &self,
        cx: &AuthContext,
        _response: &ConsentResponse,
    ) -> Result<(), gadk_auth::Error> {
        self.completions.fetch_add(1, Ordering::SeqCst);
        self.grant(&user_of(cx));
        Ok(())
    }
}
