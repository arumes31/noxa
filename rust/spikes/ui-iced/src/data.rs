//! Loads `../reference/chat-data.json` and builds the message list (30 or N by the scaling rule).
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Data {
    #[serde(rename = "self")]
    pub me: Me,
    pub server: serde_json::Value,
    pub connection: serde_json::Value,
    pub voice_state: serde_json::Value,
    pub ui_text: serde_json::Value,
    pub open_channel_id: u64,
    pub channels: Vec<Channel>,
    pub members: Vec<Member>,
    pub member_notes: serde_json::Value,
    pub messages: Vec<BaseMsg>,
}

#[derive(Deserialize)]
pub struct Me {
    pub unique_id: String,
}

#[derive(Deserialize)]
pub struct Channel {
    pub id: u64,
    pub name: String,
    pub kind: String,
}

#[derive(Deserialize)]
pub struct Member {
    pub unique_id: String,
    pub name: String,
    pub voice_channel_id: u64,
    pub status: String,
    pub voice: String,
    pub avatar: Avatar,
}

#[derive(Deserialize)]
pub struct Avatar {
    pub text: String,
    pub colour: String,
}

#[derive(Deserialize)]
pub struct BaseMsg {
    pub author: String,
    pub sent_at: String,
    pub text: String,
    #[serde(default)]
    pub reactions: serde_json::Map<String, serde_json::Value>, // preserve_order keeps the chip order
    pub reply_to_id: Option<u64>,
    pub link_preview: Option<Card>,
}

#[derive(Deserialize)]
pub struct Card {
    pub site: String,
    pub provider_label: String,
    pub title: String,
    pub description: String,
    pub image: String,
}

/// One row of the chat log. Scaled copies share the base message, so 10,000 rows stay small.
pub struct Msg {
    pub author: usize, // index into Data::members
    pub ts: u64,       // unix seconds
    pub grouped: bool, // same author as the row above, less than 5 minutes later: no avatar, no header
    pub text: std::borrow::Cow<'static, str>,
    pub base: Option<&'static BaseMsg>, // reactions and link card
    pub reply_to: Option<usize>,        // index into the message list
    pub height: f32,
}

pub const TEXT_COLUMN: f32 = 606.0; // 656 row - 2+2 padding - 34 avatar column - 12 gap

/// Row height from tokens.md: 69.1 for one line (30 for a grouped row, see `grouped`), +23.1 per extra line,
/// +135.8 link card, +40 reactions.
pub fn row_height(text: &str, grouped: bool, card: bool, reactions: bool) -> f32 {
    // shortcut: wrapped lines are estimated at 7px per character, measure the paragraph when typed text must wrap exactly
    let lines: f32 = text.split('\n').map(|l| (l.chars().count() as f32 * 7.0 / TEXT_COLUMN).ceil().max(1.0)).sum();
    (if grouped { 30.0 } else { 69.1 }) + (lines - 1.0) * 23.1 + if card { 135.8 } else { 0.0 } + if reactions { 40.0 } else { 0.0 }
}

/// The app's rule (chat-ui.js groupMessages): same author, not older, less than 5 minutes apart, same day.
pub fn grouped<T: PartialEq>(prev_author: T, prev_ts: u64, author: T, ts: u64) -> bool {
    prev_author == author && ts >= prev_ts && ts - prev_ts < 300 && ts / 86400 == prev_ts / 86400
}

/// "2026-12-18T19:02:10Z" to unix seconds (days-from-civil, UTC only).
pub fn unix(iso: &str) -> u64 {
    let n = |r: std::ops::Range<usize>| iso[r].parse::<u64>().expect("sent_at must be YYYY-MM-DDTHH:MM:SSZ");
    let (y, m, d) = (n(0..4) - u64::from(n(5..7) <= 2), n(5..7), n(8..10));
    let (era, yoe) = (y / 400, y % 400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    days * 86400 + n(11..13) * 3600 + n(14..16) * 60 + n(17..19)
}

pub fn load(path: &std::path::Path) -> &'static Data {
    let raw = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    Box::leak(Box::new(serde_json::from_str(&raw).expect("chat-data.json does not match the expected shape")))
}

pub fn member_index(d: &Data, unique_id: &str) -> usize {
    d.members.iter().position(|m| m.unique_id == unique_id).expect("message author is not a member")
}

/// The scaling rule of chat-data.json: message i copies messages[i mod 30], one hour later per cycle.
pub fn messages(d: &'static Data, n: usize) -> Vec<Msg> {
    let len = d.messages.len();
    (0..n)
        .map(|i| {
            let (b, cycle) = (&d.messages[i % len], i / len);
            let ts = unix(&b.sent_at) + cycle as u64 * 3600;
            // a base message and the one before it are in the same cycle, except at i mod 30 = 0
            let prev = (i > 0).then(|| (&d.messages[(i - 1) % len], (i - 1) / len));
            let grouped = prev.is_some_and(|(p, c)| grouped(&p.author, unix(&p.sent_at) + c as u64 * 3600, &b.author, ts));
            Msg {
                author: member_index(d, &b.author),
                ts,
                grouped,
                text: b.text.as_str().into(),
                base: Some(b),
                reply_to: b.reply_to_id.map(|id| id as usize - 1 + cycle * len),
                height: row_height(&b.text, grouped, b.link_preview.is_some(), !b.reactions.is_empty()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_rule_check_from_the_data_file() {
        let d = load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../reference/chat-data.json")));
        let m = messages(d, 10_000);
        assert_eq!(m.len(), 10_000);
        // "Message id 10000 is a copy of message 10 with sent_at 2027-01-01T16:11:30Z."
        assert_eq!(unix("1970-01-02T00:00:01Z"), 86401);
        assert_eq!(m[9_999].ts, unix("2027-01-01T16:11:30Z"));
        assert_eq!(m[9_999].text, d.messages[9].text);
        // "Message id 9990 replies to id 9988."
        assert_eq!(m[9_989].reply_to, Some(9_987));
        // heights from tokens.md section 4
        let h: Vec<f32> = m[26..30].iter().map(|m| (m.height * 10.0).round() / 10.0).collect();
        assert_eq!(h, [204.9, 92.2, 109.1, 69.1]);
        // measurements.json: message 6 is the only grouped row of the 30 (30px high)
        let g: Vec<usize> = (0..60).filter(|i| m[*i].grouped).collect();
        assert_eq!((g, m[5].height), (vec![5, 35], 30.0));
    }
}
