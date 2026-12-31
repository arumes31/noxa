//! The server sends keys and new messages only for channels the client joined
//! or follows, so the channel on screen has to be followed.
#![forbid(unsafe_code)]

mod support;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use noxa_client::App;
use noxa_server::{BackendError, ScopeKeyStore};
use noxa_store::ScopeKey;
use support::{CHANNEL, TestClient};

/// Keeps the keys of the only channel in memory.
#[derive(Default)]
struct Keys(Mutex<Vec<ScopeKey>>);

#[async_trait]
impl ScopeKeyStore for Keys {
    async fn count_scope_keys(&self) -> Result<i64, BackendError> {
        Ok(self.0.lock().unwrap().len() as i64)
    }

    async fn alloc_scope_key_id(&self, _: i64) -> Result<u32, BackendError> {
        Ok(self.0.lock().unwrap().len() as u32 + 1)
    }

    async fn current_scope_key(&self, _: i64) -> Result<Option<ScopeKey>, BackendError> {
        Ok(self.0.lock().unwrap().last().cloned())
    }

    async fn get_scope_key(&self, _: i64, id: u32) -> Result<Option<ScopeKey>, BackendError> {
        let keys = self.0.lock().unwrap();
        Ok(keys.iter().find(|k| k.key_id == id).cloned())
    }

    async fn insert_scope_key(
        &self,
        _: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.0.lock().unwrap().push(ScopeKey {
            key_id,
            wrapped: wrapped.to_vec(),
            kek_id,
            created_at: std::time::SystemTime::now().into(),
            retired_at: None,
        });
        Ok(())
    }

    async fn rotate_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.insert_scope_key(scope, key_id, wrapped, kek_id).await
    }
}

fn follows(app: &App, tab: &str) -> bool {
    app.subscriptions_for_tab(tab)
        .is_ok_and(|held| held.contains(&CHANNEL))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_channel_on_screen_is_followed() {
    let mut client = TestClient::new("following");
    let (server, tab) = client
        .connect(|deps| {
            let key = "1:QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=\n";
            let ring = noxa_chatcrypto::load_kek_ring(Path::new(""), key, false).unwrap();
            deps.chat_kek = Some(Arc::new(ring));
            deps.scope_keys = Some(Arc::new(Keys::default()));
        })
        .await;
    let id = tab.clone();
    client
        .until("following the channel", 10, move |b| follows(b.app(), &id))
        .await;

    // The server ends it, as after leaving the voice channel, and so often that
    // it refuses to go on for a while.
    let app = Arc::clone(client.bridge.app());
    for _ in 0..8 {
        let ended = app.subscribe_channels_for_tab(&tab, vec![CHANNEL], false);
        ended.await.unwrap();
    }
    let end = tokio::time::Instant::now() + Duration::from_secs(7);
    client
        .until("the pause", 20, move |_| tokio::time::Instant::now() > end)
        .await;
    assert!(follows(&app, &tab), "it must be followed again");
    let toasts = &client.bridge.ui_state().toasts;
    assert!(toasts.is_empty(), "nobody asked for this: {toasts:?}");
    client.close().await;
    server.stop().await;
}
