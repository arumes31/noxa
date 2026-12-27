//! Persisted channel row scanning (port of `internal/channels/persisted.go`).

use std::time::SystemTime;

use noxa_state::Channel;
use time::OffsetDateTime;
use tokio_postgres::Row;

use crate::error::Error;
use crate::manager::ChannelManager;
use crate::types::parse_channel_type;

/// SQL projection matching `internal/channels/persisted.go`.
pub const CHANNEL_STATE_SELECT: &str = "SELECT id, COALESCE(parent_id, 0), name, COALESCE(topic, ''), \
    order_index, channel_type, COALESCE(max_clients, 0), created_at, \
    COALESCE(password_hash, ''), \
    opus_bitrate, opus_fec, opus_dtx, opus_stereo, slow_mode_seconds, \
    COALESCE(description, ''), text_only, system_kind FROM channels";

pub(crate) fn scan_channel_state(row: &Row) -> Result<Channel, Error> {
    let channel_id: i64 = row.get(0);
    let parent_id: i64 = row.get(1);
    let name: String = row.get(2);
    let topic: String = row.get(3);
    let order_index: i32 = row.get(4);
    let channel_type_raw: i16 = row.get(5);
    let max_clients: i32 = row.get(6);
    let created_at: OffsetDateTime = row.get(7);
    let password_hash: String = row.get(8);
    let opus_bitrate: i32 = row.get(9);
    let opus_fec: bool = row.get(10);
    let opus_dtx: bool = row.get(11);
    let opus_stereo: bool = row.get(12);
    let slow_mode_seconds: i32 = row.get(13);
    let description: String = row.get(14);
    let text_only: bool = row.get(15);
    let system_kind: String = row.get(16);

    let parsed = parse_channel_type(i64::from(channel_type_raw)).map_err(|e| {
        Error::store(format!(
            "channel {channel_id} has invalid stored type {channel_type_raw}: {e}"
        ))
    })?;
    let has_password = !password_hash.is_empty();
    Ok(Channel {
        channel_id,
        parent_id,
        name,
        topic,
        order_index: i64::from(order_index),
        channel_type: parsed.as_i64(),
        max_clients: i64::from(max_clients),
        client_count: 0,
        created_at: Some(SystemTime::from(created_at)),
        password_hash,
        has_icon: false,
        has_password,
        recording: false,
        opus_bitrate: i64::from(opus_bitrate),
        opus_fec,
        opus_dtx,
        opus_stereo,
        slow_mode_seconds: i64::from(slow_mode_seconds),
        description,
        text_only,
        system_kind,
    })
}

impl ChannelManager {
    pub(crate) async fn load_channel_states(&self) -> Result<Vec<Channel>, Error> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| Error::store("store is not configured"))?;
        let client = store
            .pool()
            .get()
            .await
            .map_err(|e| Error::store(e.to_string()))?;
        let query = format!("{CHANNEL_STATE_SELECT} ORDER BY id");
        let rows = client
            .query(&query, &[])
            .await
            .map_err(|e| Error::store(e.to_string()))?;
        let mut channels = Vec::with_capacity(rows.len());
        for row in &rows {
            channels.push(scan_channel_state(row)?);
        }
        Ok(channels)
    }
}
