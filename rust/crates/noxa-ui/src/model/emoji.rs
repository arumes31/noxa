//! Built-in emoji and their search (`markdown.js EMOJI`, `emoji-picker-model.js`).

/// Shortcode, emoji and German search words.
pub const EMOJI: &[(&str, &str, &str)] = &[
    ("smile", "😄", "lächeln freude"),
    ("smiley", "😃", "lächeln"),
    ("grin", "😁", "grinsen"),
    ("laughing", "😆", "lachen"),
    ("sweat_smile", "😅", "erleichtert schweiß"),
    ("joy", "😂", "tränen lachen"),
    ("rofl", "🤣", "kugeln lachen"),
    ("wink", "😉", "zwinkern"),
    ("blush", "😊", "erröten verlegen"),
    ("yum", "😋", "lecker"),
    ("sunglasses", "😎", "sonnenbrille cool"),
    ("heart_eyes", "😍", "verliebt herzaugen"),
    ("kissing_heart", "😘", "kuss"),
    ("thinking", "🤔", "nachdenken grübeln"),
    ("neutral_face", "😐", "neutral"),
    ("expressionless", "😑", "ausdruckslos"),
    ("rolling_eyes", "🙄", ""),
    ("smirk", "😏", ""),
    ("worried", "😟", "besorgt"),
    ("cry", "😢", "weinen traurig"),
    ("sob", "😭", "schluchzen"),
    ("angry", "😠", "wütend sauer"),
    ("rage", "🤬", "zorn"),
    ("scream", "😱", "schreien angst"),
    ("sleeping", "😴", "schlafen"),
    ("mask", "😷", "maske krank"),
    ("nerd", "🤓", "streber nerd"),
    ("innocent", "😇", ""),
    ("upside_down", "🙃", ""),
    ("salute", "🫡", ""),
    ("thumbsup", "👍", "daumen hoch gut"),
    ("+1", "👍", "daumen hoch gut"),
    ("thumbsdown", "👎", "daumen runter schlecht"),
    ("-1", "👎", "daumen runter"),
    ("ok_hand", "👌", "okay"),
    ("clap", "👏", "klatschen applaus"),
    ("wave", "👋", "winken hallo"),
    ("muscle", "💪", "muskel stark"),
    ("pray", "🙏", "beten danke bitte"),
    ("eyes", "👀", "augen schauen"),
    ("eye", "👁️", ""),
    ("fire", "🔥", "feuer"),
    ("sparkles", "✨", "funkeln"),
    ("star", "⭐", "stern"),
    ("tada", "🎉", "party feier konfetti"),
    ("heart", "❤️", "herz liebe"),
    ("broken_heart", "💔", "gebrochenes herz"),
    ("hundred", "💯", ""),
    ("100", "💯", "hundert perfekt"),
    ("boom", "💥", ""),
    ("zap", "⚡", ""),
    ("rocket", "🚀", "rakete"),
    ("check", "✅", "haken erledigt"),
    ("x", "❌", "kreuz falsch"),
    ("warning", "⚠️", "warnung"),
    ("question", "❓", ""),
    ("exclamation", "❗", ""),
    ("bulb", "💡", ""),
    ("lock", "🔒", ""),
    ("unlock", "🔓", ""),
    ("microphone", "🎙️", ""),
    ("speaker", "🔊", ""),
    ("mute", "🔇", ""),
    ("computer", "💻", ""),
    ("bug", "🐛", ""),
    ("poop", "💩", "kacke"),
    ("skull", "💀", "totenkopf"),
    ("ghost", "👻", "geist"),
    ("robot", "🤖", "roboter"),
    ("pizza", "🍕", "pizza"),
];

/// Section titles with the range of [`unique_emoji`] they show.
pub const EMOJI_SECTIONS: [(&str, usize, usize); 3] = [
    ("Faces", 0, 30),
    ("Reactions", 30, 49),
    ("Objects and symbols", 49, usize::MAX),
];

/// Every built-in emoji once, with its first shortcode.
pub fn unique_emoji() -> Vec<(&'static str, &'static str)> {
    let mut out: Vec<(&str, &str)> = Vec::with_capacity(EMOJI.len());
    for (code, emoji, _) in EMOJI {
        if !out.iter().any(|(_, seen)| seen == emoji) {
            out.push((code, emoji));
        }
    }
    out
}

/// Emoji whose shortcodes or keywords contain every word of `query`, best match
/// first: exact, then prefix, then anywhere. Server emoji are `:name:`.
pub fn search_emoji<'a>(query: &str, server: impl Iterator<Item = &'a str>) -> Vec<String> {
    let phrase = query.to_lowercase().replace([':', '_'], " ");
    let phrase = phrase.split_whitespace().collect::<Vec<_>>().join(" ");
    if phrase.is_empty() {
        return Vec::new();
    }
    let built_in = unique_emoji().into_iter().map(|(_, emoji)| {
        let keys = EMOJI
            .iter()
            .filter(|(_, e, _)| *e == emoji)
            .flat_map(|(code, _, de)| {
                std::iter::once(code.replace('_', " "))
                    .chain(de.split_whitespace().map(str::to_owned))
            })
            .collect::<Vec<_>>();
        (emoji.to_owned(), keys)
    });
    let custom = server.map(|name| {
        (
            format!(":{name}:"),
            vec![name.to_lowercase().replace('_', " ")],
        )
    });
    let mut found: Vec<(u8, String)> = built_in
        .chain(custom)
        .filter_map(|(emoji, keys)| {
            let all = keys.join(" ");
            if !phrase.split(' ').all(|term| all.contains(term)) {
                return None;
            }
            let rank = if keys.contains(&phrase) {
                0
            } else if keys.iter().any(|k| k.starts_with(&phrase)) {
                1
            } else {
                2
            };
            Some((rank, emoji))
        })
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, emoji)| emoji).collect()
}

/// Recently used emoji with `emoji` in front, at most 24.
pub fn record_emoji_use(recents: &mut Vec<String>, emoji: &str) {
    recents.retain(|e| e != emoji);
    recents.insert(0, emoji.to_owned());
    recents.truncate(24);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_finds_codes_german_words_and_server_emoji() {
        let server = || ["party_parrot"].into_iter();
        assert_eq!(search_emoji("fire", server())[0], "🔥");
        assert_eq!(search_emoji(":Heart:", server())[0], "❤️");
        assert!(search_emoji("weinen", server()).contains(&"😢".to_owned()));
        assert_eq!(search_emoji("müde", server()), Vec::<String>::new());
        assert!(search_emoji("daumen hoch", server()).contains(&"👍".to_owned()));
        assert_eq!(search_emoji("parrot", server()), [":party_parrot:"]);
        assert!(search_emoji("  ", server()).is_empty());
    }

    #[test]
    fn recents_are_unique_and_bounded() {
        let mut recents = Vec::new();
        for i in 0..30 {
            record_emoji_use(&mut recents, &i.to_string());
        }
        record_emoji_use(&mut recents, "10");
        assert_eq!(recents.len(), 24);
        assert_eq!(recents[..2], ["10", "29"]);
    }
}
