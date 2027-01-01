//! Who is on the server and in which voice state, as the media sessions need
//! it: raw values, unlike the display-ready copy in `UiState`.

use std::collections::{HashMap, HashSet};

use noxa_client_audio::ChannelAudio;
use noxa_client_media::keys::{MediaScope, RosterMember};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(super) struct VoiceClient {
    pub client_id: String,
    pub unique_id: String,
    pub nickname: String,
    pub channel_id: i64,
    pub media_device: String,
    pub status: String,
    #[serde(rename = "is_speaking")]
    pub speaking: bool,
    #[serde(skip)]
    pub whispering: bool,
    pub priority_speaker: bool,
    pub self_muted: bool,
    pub self_deafened: bool,
    pub server_muted: bool,
    pub server_deafened: bool,
}

impl VoiceClient {
    fn silent(&self) -> bool {
        self.self_muted || self.self_deafened || self.server_muted
    }
}

/// The server sends `null` for empty lists.
fn list<'de, D, T>(from: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::deserialize(from)?.unwrap_or_default())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Channel {
    #[serde(rename = "ChannelID")]
    id: i64,
    #[serde(rename = "OpusBitrate")]
    bitrate: i64,
    #[serde(rename = "OpusFEC")]
    fec: bool,
    #[serde(rename = "OpusDTX")]
    dtx: bool,
    #[serde(rename = "OpusStereo")]
    stereo: bool,
    #[serde(deserialize_with = "list")]
    clients: Vec<VoiceClient>,
    #[serde(deserialize_with = "list")]
    children: Vec<Channel>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Snapshot {
    #[serde(deserialize_with = "list")]
    root_channels: Vec<Channel>,
    #[serde(deserialize_with = "list")]
    unassigned_clients: Vec<VoiceClient>,
}

#[derive(Debug, Default)]
pub(super) struct VoiceRoster {
    clients: HashMap<String, VoiceClient>,
    audio: HashMap<i64, ChannelAudio>,
    /// Where people were who left; they come back there unless told otherwise.
    left: HashMap<String, i64>,
}

impl VoiceRoster {
    pub(super) fn snapshot(&mut self, json: &str) {
        let Ok(snapshot) = serde_json::from_str::<Snapshot>(json) else {
            return;
        };
        let whispering: HashSet<String> = self
            .clients
            .values()
            .filter(|c| c.whispering)
            .map(|c| c.client_id.clone())
            .collect();
        *self = Self::default();
        let mut open = snapshot.root_channels;
        while let Some(channel) = open.pop() {
            self.audio.insert(
                channel.id,
                ChannelAudio::new(channel.bitrate, channel.fec, channel.dtx, channel.stereo),
            );
            for mut client in channel.clients {
                client.channel_id = channel.id;
                self.insert(client, &whispering);
            }
            open.extend(channel.children);
        }
        for client in snapshot.unassigned_clients {
            self.insert(client, &whispering);
        }
    }

    fn insert(&mut self, mut client: VoiceClient, whispering: &HashSet<String>) {
        client.whispering = client.speaking && whispering.contains(&client.client_id);
        if !client.client_id.is_empty() {
            self.clients.insert(client.client_id.clone(), client);
        }
    }

    /// Applies one server event; `false` when it changed nothing here.
    pub(super) fn event(&mut self, kind: &str, data: &Value) -> bool {
        let text = |key: &str| data.get(key).and_then(Value::as_str);
        let flag = |key: &str| data.get(key).and_then(Value::as_bool);
        let channel = data.get("channel_id").and_then(Value::as_i64);
        let Some(id) = text("client_id").filter(|id| !id.is_empty()) else {
            if matches!(kind, "channel_created" | "channel_updated") {
                return self.channel(channel, data);
            }
            return false;
        };
        if kind == "user_joined" {
            let before = self.left.remove(id);
            let client = self.clients.entry(id.to_owned()).or_default();
            id.clone_into(&mut client.client_id);
            client.channel_id = channel.or(before).unwrap_or(client.channel_id);
            for (field, key) in [
                (&mut client.unique_id, "unique_id"),
                (&mut client.nickname, "nickname"),
                (&mut client.status, "status"),
                (&mut client.media_device, "media_device"),
            ] {
                if let Some(value) = text(key) {
                    value.clone_into(field);
                }
            }
            return true;
        }
        if kind == "user_left" {
            let Some(client) = self.clients.remove(id) else {
                return false;
            };
            if self.left.len() >= 256 {
                self.left.clear();
            }
            self.left.insert(client.client_id, client.channel_id);
            return true;
        }
        let Some(client) = self.clients.get_mut(id) else {
            return false;
        };
        let before = client.clone();
        match kind {
            "user_moved" | "kicked" => {
                let to = channel.filter(|_| kind == "user_moved");
                client.channel_id = to.unwrap_or(0);
                client.priority_speaker &= client.channel_id > 0;
            }
            "status_changed" => client.status = text("status").unwrap_or_default().to_owned(),
            "media_device_changed" => {
                client.media_device = text("media_device").unwrap_or_default().to_owned();
            }
            "speaking_changed" if channel.is_none_or(|c| c == client.channel_id) => {
                client.speaking = flag("speaking") == Some(true) && !client.silent();
                client.whispering = client.speaking && flag("whisper") == Some(true);
            }
            "priority_speaker_changed" => client.priority_speaker = flag("active") == Some(true),
            "audio_state_changed" => {
                client.self_muted = flag("muted").unwrap_or(client.self_muted);
                client.self_deafened = flag("deafened").unwrap_or(client.self_deafened);
            }
            "member_voice_changed" => {
                client.server_muted = flag("muted").unwrap_or(client.server_muted);
                client.server_deafened = flag("deafened").unwrap_or(client.server_deafened);
            }
            _ => return false,
        }
        if client.silent() || client.channel_id != before.channel_id {
            client.speaking = false;
            client.whispering = false;
        }
        *client != before
    }

    fn channel(&mut self, id: Option<i64>, data: &Value) -> bool {
        let (Some(id), Some(bitrate)) = (id, data.get("opus_bitrate").and_then(Value::as_i64))
        else {
            return false;
        };
        let flag = |key: &str| data.get(key).and_then(Value::as_bool).unwrap_or(false);
        let audio = ChannelAudio::new(
            bitrate,
            flag("opus_fec"),
            flag("opus_dtx"),
            flag("opus_stereo"),
        );
        self.audio.insert(id, audio) != Some(audio)
    }

    pub(super) fn get(&self, client_id: &str) -> Option<&VoiceClient> {
        self.clients.get(client_id)
    }

    pub(super) fn nickname(&self, unique_id: &str) -> Option<String> {
        let client = self.clients.values().find(|c| c.unique_id == unique_id)?;
        Some(client.nickname.clone()).filter(|name| !name.is_empty())
    }

    pub(super) fn channel_audio(&self, channel: i64) -> ChannelAudio {
        self.audio.get(&channel).copied().unwrap_or_default()
    }

    /// Everybody in a voice channel, for the media keys.
    pub(super) fn members(&self) -> Vec<RosterMember> {
        self.clients
            .values()
            .filter(|c| c.channel_id > 0)
            .map(|c| RosterMember {
                client_id: c.client_id.clone(),
                unique_id: c.unique_id.clone(),
                media_device: c.media_device.clone(),
                scope: MediaScope::Channel(c.channel_id),
                invisible: c.status == "invisible",
                nickname: c.nickname.clone(),
            })
            .collect()
    }

    fn others<'a>(&'a self, me: &'a VoiceClient) -> impl Iterator<Item = &'a VoiceClient> {
        self.clients
            .values()
            .filter(|c| c.channel_id == me.channel_id && c.client_id != me.client_id)
    }

    /// Whose voice should arrive at `me` right now.
    pub(super) fn speakers(&self, me: &VoiceClient) -> HashSet<String> {
        if me.server_deafened {
            return HashSet::new();
        }
        self.others(me)
            .filter(|c| c.speaking && !c.whispering && !c.server_muted)
            .map(|c| c.client_id.clone())
            .collect()
    }

    pub(super) fn alone(&self, me: &VoiceClient) -> bool {
        self.others(me).next().is_none()
    }

    /// Whether another priority speaker talks, and who stays loud then.
    pub(super) fn ducking(&self, me: &VoiceClient) -> (bool, Vec<String>) {
        let priority = || self.others(me).filter(|c| c.priority_speaker);
        (
            priority().any(|c| c.speaking),
            priority().map(|c| c.unique_id.clone()).collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn roster() -> VoiceRoster {
        let mut roster = VoiceRoster::default();
        let client = |id: &str| {
            json!({ "client_id": id, "unique_id": format!("u-{id}"), "channel_id": 5,
                "is_speaking": id == "b", "media_device": "d" })
        };
        let snapshot = json!({
            "root_channels": [{
                "ChannelID": 1, "clients": null,
                "children": [{
                    "ChannelID": 5, "OpusBitrate": 128_000, "OpusStereo": true,
                    "clients": [client("me"), client("b"), client("c")], "children": null,
                }],
            }],
            "unassigned_clients": [{ "client_id": "lobby", "channel_id": 0 }],
        });
        roster.snapshot(&snapshot.to_string());
        roster
    }

    #[test]
    fn a_snapshot_names_members_speakers_and_channel_sound() {
        let roster = roster();
        let me = roster.get("me").unwrap();
        assert_eq!(roster.speakers(me), HashSet::from(["b".to_owned()]));
        assert_eq!(roster.members().len(), 3);
        assert!(roster.channel_audio(5).music);
        assert!(!roster.channel_audio(1).music);
    }

    #[test]
    fn only_who_is_in_a_channel_is_priority_speaker() {
        let mut roster = roster();
        let priority = |roster: &VoiceRoster| roster.get("b").unwrap().priority_speaker;
        let on = json!({ "client_id": "b", "active": true });
        roster.event("priority_speaker_changed", &on);
        roster.event("user_moved", &json!({ "client_id": "b", "channel_id": 1 }));
        assert!(priority(&roster));
        roster.event("user_moved", &json!({ "client_id": "b", "channel_id": 0 }));
        assert!(!priority(&roster));
    }

    #[test]
    fn nobody_is_heard_who_whispers_is_muted_or_moved_away() {
        for (kind, data) in [
            (
                "speaking_changed",
                json!({ "client_id": "b", "channel_id": 5, "speaking": true, "whisper": true }),
            ),
            (
                "member_voice_changed",
                json!({ "client_id": "b", "muted": true }),
            ),
            (
                "audio_state_changed",
                json!({ "client_id": "b", "muted": true }),
            ),
            ("user_moved", json!({ "client_id": "b", "channel_id": 6 })),
            ("user_left", json!({ "client_id": "b" })),
            (
                "member_voice_changed",
                json!({ "client_id": "me", "deafened": true }),
            ),
        ] {
            let mut roster = roster();
            assert!(roster.event(kind, &data), "{kind}");
            let me = roster.get("me").unwrap();
            assert!(roster.speakers(me).is_empty(), "{kind} {data}");
        }
    }

    #[test]
    fn late_speaking_news_of_another_channel_is_ignored() {
        let mut roster = roster();
        let late = json!({ "client_id": "c", "channel_id": 9, "speaking": true });
        assert!(!roster.event("speaking_changed", &late));
        let now = json!({ "client_id": "c", "channel_id": 5, "speaking": true });
        assert!(roster.event("speaking_changed", &now));
    }

    #[test]
    fn somebody_who_comes_back_is_where_they_were() {
        let mut roster = roster();
        roster.event("user_left", &json!({ "client_id": "b" }));
        roster.event(
            "user_joined",
            &json!({ "client_id": "b", "unique_id": "u-b" }),
        );
        assert_eq!(roster.get("b").unwrap().channel_id, 5);
    }

    #[test]
    fn a_priority_speaker_ducks_everybody_else() {
        let mut roster = roster();
        roster.event(
            "priority_speaker_changed",
            &json!({ "client_id": "b", "active": true }),
        );
        let me = roster.get("me").unwrap();
        assert_eq!(roster.ducking(me), (true, vec!["u-b".to_owned()]));
        roster.event(
            "speaking_changed",
            &json!({ "client_id": "b", "speaking": false }),
        );
        assert!(!roster.ducking(roster.get("me").unwrap()).0);
    }
}
