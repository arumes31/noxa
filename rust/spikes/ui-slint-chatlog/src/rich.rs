//! Message model, a small inline markup tokenizer, and the plain text used for selection and copy.
//! shortcut: the tokenizer is not the app's Markdown rules (no escapes, no nesting checks);
//! replace it with the real parser when this becomes product code.
use std::rc::Rc;

#[derive(Clone, Default, PartialEq, Debug)]
pub struct St {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    pub spoiler: bool,
    pub link: Option<Rc<str>>,
    pub mention: Option<Rc<str>>,
    /// Custom emoji: drawn as an inline picture, has no characters in the layout text.
    pub emoji: Option<Rc<str>>,
}

#[derive(Clone, Debug)]
pub struct Span {
    pub text: String,
    pub st: St,
}

#[derive(Clone, Debug)]
pub struct Card {
    pub provider: String,
    pub title: String,
    pub author: String,
    pub site: String,
}

#[derive(Clone)]
pub struct Msg {
    pub author: String,
    pub own: bool,
    pub letter: String,
    pub colour: u32,
    pub time: String,
    pub text: String,
    /// Author name of the message this one replies to.
    pub reply: Option<String>,
    pub image: Option<String>,
    pub card: Option<Card>,
    pub reactions: Vec<(String, u32)>,
    pub revealed: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Author,
    Time,
    Para,
    Quote,
    Code,
}

/// One selectable piece of a message. Selection offsets are bytes of `text()`.
pub struct Unit {
    pub kind: Kind,
    pub spans: Vec<Span>,
}

impl Unit {
    pub fn text(&self) -> String {
        self.spans.iter().filter(|s| s.st.emoji.is_none()).map(|s| s.text.as_str()).collect()
    }

    /// Plain text of the byte range `a..b`; a custom emoji inside the range becomes `:name:`.
    pub fn copy(&self, a: usize, b: usize) -> String {
        let (mut out, mut at) = (String::new(), 0);
        for s in &self.spans {
            if let Some(name) = &s.st.emoji {
                if a <= at && at < b {
                    out += &format!(":{name}:");
                }
                continue;
            }
            let (lo, hi) = (a.max(at), b.min(at + s.text.len()));
            if lo < hi {
                out += &s.text[lo - at..hi - at];
            }
            at += s.text.len();
        }
        out
    }
}

fn plain(text: &str) -> Vec<Span> {
    vec![Span { text: text.into(), st: St::default() }]
}

pub fn units(m: &Msg) -> Vec<Unit> {
    let mut out = vec![
        Unit { kind: Kind::Author, spans: plain(&format!("{}:", m.author)) },
        Unit { kind: Kind::Time, spans: plain(&m.time) },
    ];
    let (mut para, mut quote): (Vec<&str>, Vec<&str>) = (vec![], vec![]);
    let mut code: Option<Vec<&str>> = None;
    fn flush(out: &mut Vec<Unit>, lines: &mut Vec<&str>, kind: Kind) {
        if !lines.is_empty() {
            out.push(Unit { kind, spans: inline(&lines.join("\n")) });
            lines.clear();
        }
    }
    for line in m.text.split('\n') {
        if let Some(c) = &mut code {
            if line.trim_end() == "```" {
                out.push(Unit { kind: Kind::Code, spans: plain(&c.join("\n")) });
                code = None;
            } else {
                c.push(line);
            }
        } else if line.starts_with("```") {
            flush(&mut out, &mut para, Kind::Para);
            flush(&mut out, &mut quote, Kind::Quote);
            code = Some(vec![]);
        } else if let Some(q) = line.strip_prefix("> ") {
            flush(&mut out, &mut para, Kind::Para);
            quote.push(q);
        } else {
            flush(&mut out, &mut quote, Kind::Quote);
            para.push(line);
        }
    }
    if let Some(c) = code {
        out.push(Unit { kind: Kind::Code, spans: plain(&c.join("\n")) });
    }
    flush(&mut out, &mut para, Kind::Para);
    flush(&mut out, &mut quote, Kind::Quote);
    out
}

pub fn inline(s: &str) -> Vec<Span> {
    let (mut st, mut out, mut buf, mut i) = (St::default(), Vec::new(), String::new(), 0);
    fn flush(out: &mut Vec<Span>, buf: &mut String, st: &St) {
        if !buf.is_empty() {
            out.push(Span { text: std::mem::take(buf), st: st.clone() });
        }
    }
    while i < s.len() {
        let rest = &s[i..];
        let toggle = [("**", 0), ("~~", 1), ("||", 2), ("*", 3)].into_iter().find(|(m, _)| rest.starts_with(m));
        if let Some((mark, which)) = toggle {
            flush(&mut out, &mut buf, &st);
            match which {
                0 => st.bold ^= true,
                1 => st.strike ^= true,
                2 => st.spoiler ^= true,
                _ => st.italic ^= true,
            }
            i += mark.len();
        } else if let Some(end) = rest.strip_prefix('`').and_then(|r| r.find('`')).filter(|e| *e > 0) {
            flush(&mut out, &mut buf, &st);
            out.push(Span { text: rest[1..1 + end].into(), st: St { code: true, ..st.clone() } });
            i += end + 2;
        } else if rest.starts_with("https://") || rest.starts_with("http://") {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let url = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
            flush(&mut out, &mut buf, &st);
            out.push(Span { text: url.into(), st: St { link: Some(url.into()), ..st.clone() } });
            i += url.len();
        } else if let Some(name) = rest
            .strip_prefix('@')
            .filter(|_| !s[..i].ends_with(char::is_alphanumeric))
            .map(|r| &r[..r.find(|c: char| !c.is_alphanumeric()).unwrap_or(r.len())])
            .filter(|n| !n.is_empty())
        {
            flush(&mut out, &mut buf, &st);
            out.push(Span { text: format!("@{name}"), st: St { mention: Some(name.into()), ..st.clone() } });
            i += name.len() + 1;
        } else if rest.starts_with(":noxa:") {
            flush(&mut out, &mut buf, &st);
            out.push(Span { text: String::new(), st: St { emoji: Some("noxa".into()), ..st.clone() } });
            i += 6;
        } else {
            let c = rest.chars().next().unwrap();
            buf.push(c);
            i += c.len_utf8();
        }
    }
    flush(&mut out, &mut buf, &st);
    out
}

/// What a screen reader gets for the body: the text without markup, blocks on their own lines.
pub fn body_text(m: &Msg) -> String {
    let us = units(m);
    // A closed spoiler must not be readable through the accessibility tree either.
    let hide = |u: &Unit| Unit {
        kind: u.kind,
        spans: u.spans.iter().map(|s| if s.st.spoiler && !m.revealed { Span { text: "(spoiler)".into(), st: St::default() } } else { s.clone() }).collect(),
    };
    let mut parts: Vec<String> = us[2..].iter().map(|u| hide(u).copy(0, usize::MAX)).collect();
    if let Some(alt) = &m.image {
        parts.push(format!("Image: {alt}"));
    }
    if let Some(c) = &m.card {
        parts.push(format!("Link preview: {}, {}, {}", c.title, c.author, c.site));
    }
    if !m.reactions.is_empty() {
        parts.push(m.reactions.iter().map(|(e, n)| format!("{e} {n}")).collect::<Vec<_>>().join(", "));
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_styles_and_copy() {
        let sp = inline("a **b** *c* ~~d~~ `e*f` https://x.org/y. @Mia :noxa: ||s||");
        let get = |t: &str| sp.iter().find(|s| s.text == t).unwrap().st.clone();
        assert!(get("b").bold && get("c").italic && get("d").strike && get("e*f").code && get("s").spoiler);
        assert_eq!(get("https://x.org/y").link.as_deref(), Some("https://x.org/y"));
        assert_eq!(get("@Mia").mention.as_deref(), Some("Mia"));
        let u = Unit { kind: Kind::Para, spans: sp };
        assert_eq!(u.copy(0, usize::MAX), "a b c d e*f https://x.org/y. @Mia :noxa: s");
        assert_eq!(u.copy(2, 3), "b");
    }

    #[test]
    fn blocks() {
        let m = Msg {
            author: "A".into(), own: false, letter: "A".into(), colour: 0, time: "10:00".into(),
            text: "one\ntwo\n```\nlet x = 1;\n```\n> q1\n> q2\nend".into(),
            reply: None, image: None, card: None, reactions: vec![], revealed: false,
        };
        let kinds: Vec<Kind> = units(&m).iter().map(|u| u.kind).collect();
        assert_eq!(kinds, [Kind::Author, Kind::Time, Kind::Para, Kind::Code, Kind::Quote, Kind::Para]);
        assert_eq!(body_text(&m), "one\ntwo\nlet x = 1;\nq1\nq2\nend");
    }
}
