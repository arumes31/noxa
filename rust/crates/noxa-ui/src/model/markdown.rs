//! Message markdown: the blocks and formatted runs of a text, without any drawing.
//! The chat view and the link cards read messages through it, so both see the same links.

use super::links::{autolink_len, is_link_boundary, markdown_link};

/// A part of the message that has its own lines.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Block<'a> {
    Text(&'a str),
    Heading(usize, &'a str),
    /// The first row is the header.
    Table(Vec<Vec<String>>),
}

/// The cells of a table row; `\|` is a bar inside a cell.
fn table_cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let mut cells = vec![String::new()];
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        let last = cells.len() - 1;
        match c {
            '\\' if chars.peek() == Some(&'|') => cells[last].extend(chars.next()),
            '|' if chars.peek().is_some() => cells.push(String::new()),
            '|' => {}
            c => cells[last].push(c),
        }
    }
    for cell in &mut cells {
        *cell = cell.trim().to_owned();
    }
    cells
}

/// `| --- | :-: |`, the line that makes the one above it a table header.
fn table_rule_columns(line: &str) -> Option<usize> {
    if !line.contains('|') || !line.contains('-') {
        return None;
    }
    let cells = table_cells(line);
    cells
        .iter()
        .all(|cell| {
            let dashes = cell.strip_prefix(':').unwrap_or(cell);
            let dashes = dashes.strip_suffix(':').unwrap_or(dashes);
            !dashes.is_empty() && dashes.bytes().all(|b| b == b'-')
        })
        .then_some(cells.len())
}

/// `## Title`: the level and the title.
fn heading(line: &str) -> Option<(usize, &str)> {
    let title = line.trim_start_matches(' ');
    if line.len() - title.len() > 3 {
        return None;
    }
    let text = title.trim_start_matches('#');
    let level = title.len() - text.len();
    if !(1..=6).contains(&level) || !text.starts_with([' ', '\t']) {
        return None;
    }
    let text = text.trim();
    let open = text.trim_end_matches('#');
    // Closing marks count only after a space: `C#` keeps its mark.
    let text = if open.is_empty() || open.ends_with([' ', '\t']) {
        open.trim_end()
    } else {
        text
    };
    (!text.is_empty()).then_some((level, text))
}

pub(crate) fn parse_blocks(text: &str) -> Vec<Block<'_>> {
    let mut blocks = Vec::new();
    let mut lines = text.split_inclusive('\n').peekable();
    let (mut pos, mut plain_start) = (0usize, 0usize);
    while let Some(line) = lines.next() {
        let start = pos;
        pos += line.len();
        let block = if let Some((level, title)) = heading(line) {
            Block::Heading(level, title)
        } else if line.contains('|')
            && let Some(columns) = lines.peek().and_then(|rule| table_rule_columns(rule))
            && let header = table_cells(line)
            && header.len() == columns
        {
            pos += lines.next().map_or(0, str::len);
            let mut rows = vec![header];
            while let Some(row) =
                lines.next_if(|row| !row.trim().is_empty() && heading(row).is_none())
            {
                pos += row.len();
                let mut cells = table_cells(row);
                cells.truncate(columns);
                rows.push(cells);
            }
            Block::Table(rows)
        } else {
            continue;
        };
        blocks.push(Block::Text(&text[plain_start..start]));
        blocks.push(block);
        plain_start = pos;
    }
    blocks.push(Block::Text(&text[plain_start..]));
    // The line break next to a heading or table is not an empty line.
    let last = blocks.len() - 1;
    for (i, block) in blocks.iter_mut().enumerate() {
        if let Block::Text(run) = block
            && i < last
        {
            *run = run.strip_suffix('\n').unwrap_or(run);
        }
    }
    blocks.retain(|block| !matches!(block, Block::Text(run) if run.trim().is_empty()));
    blocks
}

/// How a run of text looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Look {
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
    pub(crate) strike: bool,
}

/// Longer marks first: `**` is not two `*`.
const MARKS: [&str; 4] = ["**", "__", "~~", "*"];

impl Look {
    fn mark(&mut self, index: usize) -> &mut bool {
        match index {
            0 => &mut self.bold,
            1 => &mut self.underline,
            2 => &mut self.strike,
            _ => &mut self.italic,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind<'a> {
    Text,
    Code,
    Mention,
    Link { url: &'a str, image: bool },
}

/// One run of message text with a single look.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Span<'a> {
    pub(crate) text: &'a str,
    pub(crate) look: Look,
    pub(crate) kind: Kind<'a>,
}

/// Length of the inline code or markdown link at the start of `rest`.
fn atom_len(rest: &str) -> Option<usize> {
    if let Some(code) = rest.strip_prefix('`') {
        return code.find('`').filter(|end| *end > 0).map(|end| end + 2);
    }
    rest.starts_with(['[', '!'])
        .then(|| markdown_link(rest).map(|link| link.len))?
}

/// Where the mark at the start of `rest` is closed: the length of the text between.
/// Marks inside code and markdown links do not count.
fn closing_mark(rest: &str, mark: &str) -> Option<usize> {
    let mut i = mark.len();
    let mut before = None;
    while i < rest.len() {
        let here = &rest[i..];
        let step = if let Some(len) = atom_len(here) {
            len
        } else if let Some(after) = here.strip_prefix(mark) {
            // `*` must not take half of a `**`, and `a__b` is a word.
            let double = mark == "*" && after.starts_with('*');
            let closes = match mark {
                "*" => !double && before != Some('*'),
                "__" => !after.starts_with(|c: char| c.is_ascii_alphanumeric()),
                _ => true,
            };
            if closes && before.is_some_and(|c: char| !c.is_whitespace()) {
                return Some(i - mark.len());
            }
            mark.len() + usize::from(double)
        } else {
            here.chars().next().map_or(1, char::len_utf8)
        };
        before = here[..step].chars().next_back();
        i += step;
    }
    None
}

/// Splits `text` into formatted runs. Marks inside a run of the same mark stay text.
pub(crate) fn parse_spans(text: &str, look: Look) -> Vec<Span<'_>> {
    let plain = |text| Span {
        text,
        look,
        kind: Kind::Text,
    };
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    // A mark that is never closed again is not searched for a second time.
    let mut unclosed = [false; MARKS.len()];
    while i < bytes.len() {
        let rest = &text[i..];
        // What starts here, and how many bytes it takes.
        let mut found: Option<(Vec<Span<'_>>, usize)> = None;
        if matches!(bytes[i], b'[' | b'!')
            && let Some(link) = markdown_link(rest)
        {
            let span = Span {
                text: if link.label.is_empty() {
                    link.url
                } else {
                    link.label
                },
                look,
                kind: Kind::Link {
                    url: link.url,
                    image: link.image,
                },
            };
            found = Some((vec![span], link.len));
        } else if matches!(bytes[i], b'h' | b'H')
            && is_link_boundary(text, i)
            && let Some(len) = autolink_len(rest)
        {
            let url = &rest[..len];
            let span = Span {
                text: url,
                look,
                kind: Kind::Link { url, image: false },
            };
            found = Some((vec![span], len));
        } else if bytes[i] == b'`'
            && let Some(end) = rest[1..].find('`')
            && end > 0
        {
            let span = Span {
                text: &rest[1..=end],
                look,
                kind: Kind::Code,
            };
            found = Some((vec![span], end + 2));
        } else if let Some(m) = MARKS.iter().position(|mark| rest.starts_with(mark)) {
            let mark = MARKS[m];
            let mut inner_look = look;
            let opens = rest[mark.len()..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
                // `snake__case__name` is a word, not underlined.
                && (mark != "__" || i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
            if opens && !unclosed[m] && !std::mem::replace(inner_look.mark(m), true) {
                if let Some(end) = closing_mark(rest, mark) {
                    let inner = &rest[mark.len()..][..end];
                    found = Some((parse_spans(inner, inner_look), end + 2 * mark.len()));
                } else {
                    unclosed[m] = true;
                }
            }
            if found.is_none() {
                i += mark.len();
                continue;
            }
        } else if bytes[i] == b'@' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let name = rest[1..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count();
            if name > 0 {
                let span = Span {
                    text: &rest[..=name],
                    look,
                    kind: Kind::Mention,
                };
                found = Some((vec![span], name + 1));
            }
        }
        match found {
            Some((run, len)) => {
                if i > plain_start {
                    spans.push(plain(&text[plain_start..i]));
                }
                spans.extend(run);
                i += len;
                plain_start = i;
            }
            None => i += rest.chars().next().map_or(1, char::len_utf8),
        }
    }
    if plain_start < text.len() {
        spans.push(plain(&text[plain_start..]));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs as `kind+look:text`, short enough to compare at a glance.
    fn runs(text: &str) -> Vec<String> {
        parse_spans(text, Look::default())
            .iter()
            .map(|span| {
                let kind = match span.kind {
                    Kind::Text => String::new(),
                    Kind::Code => "code ".to_owned(),
                    Kind::Mention => "mention ".to_owned(),
                    Kind::Link { url, .. } => format!("<{url}> "),
                };
                let looks = [
                    (span.look.bold, 'b'),
                    (span.look.italic, 'i'),
                    (span.look.underline, 'u'),
                    (span.look.strike, 's'),
                ];
                let look: String = looks.iter().filter(|l| l.0).map(|l| l.1).collect();
                format!("{kind}{look}:{}", span.text)
            })
            .collect()
    }

    #[test]
    fn spans_keep_text_around_links() {
        assert_eq!(
            runs("Hi @bob, **see https://a.example/x** or [docs](https://b.example)."),
            [
                ":Hi ",
                "mention :@bob",
                ":, ",
                "b:see ",
                "<https://a.example/x> b:https://a.example/x",
                ": or ",
                "<https://b.example> :docs",
                ":."
            ]
        );
        assert_eq!(
            runs("`https://a.example` é"),
            ["code :https://a.example", ": é"]
        );
        assert_eq!(
            runs("[x](javascript:alert(1))"),
            [":[x](javascript:alert(1))"]
        );
    }

    #[test]
    fn marks_format_text_and_unclosed_ones_stay() {
        assert_eq!(
            runs("~~old~~ *new* __line__ **a *b* ~~c~~**"),
            [
                "s:old", ": ", "i:new", ": ", "u:line", ": ", "b:a ", "bi:b", "b: ", "bs:c"
            ]
        );
        for text in [
            "2 * 3 * 4",
            "~~open",
            "a ** b **",
            "snake__case__name",
            "****",
            "~~ é ~~",
            "__a__b",
            "*",
        ] {
            assert_eq!(runs(text), [format!(":{text}")], "{text}");
        }
        // Marks inside code and links close nothing.
        assert_eq!(runs("*see `a*b` now*"), ["i:see ", "code i:a*b", "i: now"]);
        assert_eq!(
            runs("**[a**b](https://a.example/**) c**"),
            ["<https://a.example/**> b:a**b", "b: c"]
        );
        let started = std::time::Instant::now();
        runs(&" *a **b ~~c __d".repeat(20_000));
        runs(&" *a `[**b ``[x](y ~~c __d".repeat(20_000));
        assert!(started.elapsed().as_secs() < 2);
    }

    #[test]
    fn headings_and_tables_are_blocks() {
        let row = |cells: &[&str]| cells.iter().map(|&c| c.to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_blocks("hi\n## C# ##\nx\n| a | b |\n|---|:-:|\n| 1 \\| 2 | |\n|3|\n\nend"),
            [
                Block::Text("hi"),
                Block::Heading(2, "C#"),
                Block::Text("x"),
                Block::Table(vec![row(&["a", "b"]), row(&["1 | 2", ""]), row(&["3"])]),
                Block::Text("\nend"),
            ]
        );
        for text in [
            "#channel",
            "####### x",
            "#",
            "a | b\n--- | --- | ---",
            "a | b",
            "    # x",
        ] {
            assert_eq!(parse_blocks(text), [Block::Text(text)], "{text}");
        }
    }
}
