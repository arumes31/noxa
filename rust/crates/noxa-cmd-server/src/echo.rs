//! Startup Echo Test channel provisioning (port of `cmd/server/echo.go`).

use async_trait::async_trait;
use noxa_config::Config;
use noxa_store::Store;

/// Store surface required by [`ensure_echo_channel`].
#[async_trait]
pub trait EchoChannelStore: Send + Sync {
    async fn ensure_echo_channel(&self, name: &str) -> Result<i64, String>;
}

#[async_trait]
impl EchoChannelStore for Store {
    async fn ensure_echo_channel(&self, name: &str) -> Result<i64, String> {
        Store::ensure_echo_channel(self, name)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Provisions the startup Echo Test channel when enabled.
///
/// Preserves the historical empty-name YAML opt-out as well as the explicit
/// boolean switch, which works reliably with Docker environment variables.
pub async fn ensure_echo_channel<S: EchoChannelStore + ?Sized>(
    db: &S,
    cfg: &Config,
) -> Result<i64, String> {
    if !cfg.echo_channel_enabled || cfg.echo_channel_name.is_empty() {
        return Ok(0);
    }
    db.ensure_echo_channel(&cfg.echo_channel_name).await
}
