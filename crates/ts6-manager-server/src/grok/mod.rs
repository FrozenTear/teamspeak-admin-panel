//! Phase 1 Grok Bot wiring for the manager API.
//!
//! VoiceChatTransport stays unimplemented here: TS6 Voice owns `crates/voice`.
//! Pairing, encrypted bindings, signed webhooks, and the admin-control
//! adapter live on this module.

pub mod admin;
pub mod routes;

use std::sync::Arc;

#[cfg(test)]
use ts6_grok_core::MockWebhookPoster;
use ts6_grok_core::{BindingCipher, BindingStore, SsrfWebhookPoster, WebhookClient, WebhookPoster};
use ts6_ssrf::Resolver;

use crate::db::Database;
use crate::repos::grok_bindings::SurrealBindingStore;

/// Process-wide Grok runtime hung off [`crate::app_state::AppState`].
#[derive(Clone)]
pub struct GrokRuntime {
    pub store: Arc<dyn BindingStore>,
    pub cipher: Arc<BindingCipher>,
    pub webhook: Arc<WebhookClient>,
    pub public_base_url: String,
}

impl GrokRuntime {
    pub fn new(
        db: Arc<Database>,
        master_key_material: &str,
        public_base_url: String,
        resolver: Arc<dyn Resolver>,
    ) -> Self {
        let poster: Arc<dyn WebhookPoster> = Arc::new(SsrfWebhookPoster::new(resolver));
        Self::with_poster(db, master_key_material, public_base_url, poster)
    }

    pub fn with_poster(
        db: Arc<Database>,
        master_key_material: &str,
        public_base_url: String,
        poster: Arc<dyn WebhookPoster>,
    ) -> Self {
        let cipher = BindingCipher::from_config_material(master_key_material)
            .expect("Grok binding master key material must be non-empty");
        Self {
            store: Arc::new(SurrealBindingStore::new(db)),
            cipher: Arc::new(cipher),
            webhook: Arc::new(WebhookClient::new(poster)),
            public_base_url,
        }
    }

    /// Test helper: deterministic key, Surreal store, mock webhook poster
    /// that returns 200 so pairing ping tests do not leave the process.
    #[cfg(test)]
    pub fn for_tests(db: Arc<Database>) -> Self {
        Self::with_poster(
            db,
            "grok-test-master-key-material",
            "https://panel.example".into(),
            Arc::new(MockWebhookPoster::ok()),
        )
    }

    pub fn callback_url(&self) -> String {
        format!(
            "{}/api/grok/callback",
            self.public_base_url.trim_end_matches('/')
        )
    }
}
