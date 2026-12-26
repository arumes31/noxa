//! Text layout in Rust with parley (the same version and font collection Slint uses), turned
//! into a display list of positioned fragments that Slint paints.
use crate::rich::{self, Kind, Msg, Span};
use crate::{Deco, Frag, Pic};
use parley::{
    Alignment, AlignmentOptions, FontContext, FontFamily, FontFamilyName, FontStyle, FontWeight, GenericFamily,
    InlineBox, InlineBoxKind, Layout, LayoutContext, LineHeight, OverflowWrap, PositionedLayoutItem, StyleProperty,
};
use slint::{Color, Image};
use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

pub const TEXT: u32 = 0xedf4f8;
pub const DIM: u32 = 0xb5c4d1;
pub const FAINT: u32 = 0x8a9dad;
pub const ACCENT: u32 = 0x34d9ef;
pub const PANEL: u32 = 0x0c141c;
pub const BORDER: u32 = 0x20313e;
const MONO: &str = "JetBrains Mono";
// The bundled TTF names its family "Outfit Thin" (name ID 1 of the variable font); "Outfit"
// is not found and silently falls back to Segoe UI.
const SANS: &str = "Outfit Thin";

pub fn rgba(c: u32, a: f32) -> Color {
    Color::from_argb_u8((a * 255.0) as u8, (c >> 16) as u8, (c >> 8) as u8, c as u8)
}
pub fn rgb(c: u32) -> Color {
    rgba(c, 1.0)
}

/// Paragraph style. `lh` 0 means the font's own line height, as a plain Slint `Text` uses.
#[derive(Clone, Copy)]
pub struct Base {
    pub family: &'static str,
    pub size: f32,
    pub weight: f32,
    pub lh: f32,
    pub color: u32,
}
pub const BODY: Base = Base { family: SANS, size: 14.0, weight: 400.0, lh: 23.1, color: TEXT };
const AUTHOR: Base = Base { weight: 600.0, lh: 18.0, ..BODY };
const TIME: Base = Base { size: 11.2, lh: 16.0, color: FAINT, ..BODY };
const QUOTE: Base = Base { color: DIM, ..BODY };
const CODE: Base = Base { family: MONO, size: 12.0, lh: 18.0, ..BODY };
const CHIP: Base = Base { size: 12.0, lh: 19.8, color: DIM, ..BODY };
const REACT: Base = Base { size: 11.9, lh: 16.0, ..BODY };

const BOX_PAD: u64 = 1;
const BOX_CHIP: u64 = 2;
const BOX_EMOJI: u64 = 3;

#[derive(Clone)]
pub enum Action {
    Link(Rc<str>),
    Mention(Rc<str>),
    Spoiler,
}

pub struct Hot {
    pub rect: [f32; 4], // x0, y0, x1, y1 in row coordinates
    pub action: Action,
}

/// A selectable text piece of a row, kept for hit testing and selection geometry.
pub struct UnitLayout {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// In physical pixels (logical x scale factor), like Slint's own text layout.
    pub layout: Layout<u32>,
}

#[derive(Default)]
pub struct RowLayout {
    pub height: f32,
    pub units: Vec<UnitLayout>,
    pub hot: Vec<Hot>,
    pub under: Vec<Deco>,
    pub frags: Vec<Frag>,
    pub over: Vec<Deco>,
    pub pics: Vec<Pic>,
    pub body_y: f32,
    pub body_h: f32,
}

pub struct Images {
    pub emoji: Image,
    pub attach: Image,
    pub thumb: Image,
}

pub struct Fonts {
    fcx: FontContext,
    lcx: LayoutContext<u32>,
    natural: HashMap<(&'static str, u16, bool), f32>,
    /// Window scale factor; baselines are snapped to physical pixels like Slint does.
    pub sf: f32,
    pub images: Images,
}

struct TextArgs<'a> {
    spans: &'a [Span],
    base: Base,
    width: Option<f32>,
    x: f32,
    y: f32,
    chip_w: Option<f32>,
    revealed: bool,
    selectable: bool,
}

struct TextOut {
    w: f32,
    h: f32,
    chip: Option<(f32, f32)>,
}

fn sel(spans: &[Span], base: Base, width: Option<f32>, x: f32, y: f32, revealed: bool) -> TextArgs<'_> {
    TextArgs { spans, base, width, x, y, chip_w: None, revealed, selectable: true }
}

fn deco(x: f32, y: f32, w: f32, h: f32, color: Color, radius: f32) -> Deco {
    Deco { x, y, w, h, color, radius, border: Color::default(), dotted: false }
}

impl Fonts {
    /// Call after the Slint component exists, so the fonts it imports are registered.
    pub fn new(sf: f32, images: Images) -> Self {
        let mut collection = slint::fontique_012::shared_collection();
        // fontique 0.12 on Windows has no fallback font for symbols such as U+21AA or U+22EF
        // (they are not in Outfit or Segoe UI), so they came out blank in the first spike.
        // The collection is shared with Slint, so this also fixes plain Slint `Text`.
        if let Some(id) = collection.family_id("Segoe UI Symbol") {
            let latin = parley::fontique::FallbackKey::new(parley::fontique::Script::from_bytes(*b"Latn"), None);
            collection.append_fallbacks(latin, std::iter::once(id));
        }
        if std::env::var_os("NOXA_FONT_DEBUG").is_some() {
            let names: Vec<String> = collection.family_names().filter(|n| n.contains("Outfit") || n.contains("JetBrains") || n.contains("Inter")).map(Into::into).collect();
            println!("families: {names:?}");
        }
        // A family that is not found falls back to Segoe UI without any warning.
        for family in [SANS, MONO] {
            assert!(collection.family_id(family).is_some(), "font family {family:?} is not registered");
        }
        let fcx = FontContext { collection, source_cache: Default::default() };
        Self { fcx, lcx: LayoutContext::new(), natural: HashMap::new(), sf, images }
    }

    fn build(&mut self, text: &str, spans: &[Span], ranges: &[std::ops::Range<usize>], base: Base, chip_w: Option<f32>) -> Layout<u32> {
        // The same family list, wrapping and quantize settings as i-slint-core's sharedparley.
        let stack = |family: &'static str| {
            FontFamily::List(Cow::Owned(vec![
                FontFamilyName::named(family),
                FontFamilyName::Generic(GenericFamily::SystemUi),
                FontFamilyName::Generic(GenericFamily::SansSerif),
            ]))
        };
        let natural = if base.lh == 0.0 { Some(self.natural(base.family, base.weight, false)) } else { None };
        // Laid out in physical pixels like Slint does (parley rounds some metrics there);
        // inline box sizes and the wrap width are scaled by hand, results are divided again.
        let sf = self.sf;
        let mut b = self.lcx.ranged_builder(&mut self.fcx, text, sf, false);
        b.push_default(stack(base.family));
        b.push_default(StyleProperty::FontSize(base.size));
        b.push_default(StyleProperty::FontWeight(FontWeight::new(base.weight)));
        b.push_default(StyleProperty::LineHeight(match natural {
            Some(ratio) => LineHeight::FontSizeRelative(ratio),
            None => LineHeight::Absolute(base.lh),
        }));
        b.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere));
        let pad = |index| InlineBox {
            id: BOX_PAD,
            kind: InlineBoxKind::InFlow,
            index,
            width: 4.0 * sf,
            height: 1.0,
            baseline: None,
            vertical_align: Default::default(),
        };
        if let Some(w) = chip_w {
            b.push_inline_box(InlineBox { id: BOX_CHIP, width: (w + 6.0) * sf, height: 19.8 * sf, baseline: Some(14.6 * sf), ..pad(0) });
        }
        for (i, (s, r)) in spans.iter().zip(ranges).enumerate() {
            b.push(StyleProperty::Brush(i as u32), r.clone());
            if s.st.bold {
                b.push(StyleProperty::FontWeight(FontWeight::new(700.0)), r.clone());
            }
            if s.st.italic {
                b.push(StyleProperty::FontStyle(FontStyle::Italic), r.clone());
            }
            if s.st.code {
                b.push(stack(MONO), r.clone());
                b.push(StyleProperty::FontSize(base.size * 12.0 / 14.0), r.clone());
                // A second font centres differently in the line; with the full line height its
                // box would stick out and make the line taller than 23.1px (browsers do that too).
                if base.lh > 6.0 {
                    b.push(StyleProperty::LineHeight(LineHeight::Absolute(base.lh - 4.0)), r.clone());
                }
            }
            if s.st.emoji.is_some() {
                b.push_inline_box(InlineBox { id: BOX_EMOJI, width: 20.0 * sf, height: 20.0 * sf, baseline: Some(16.0 * sf), ..pad(r.start) });
            } else if s.st.code || s.st.mention.is_some() {
                b.push_inline_box(pad(r.start));
                b.push_inline_box(pad(r.end));
            }
        }
        b.build(text)
    }

    /// `(ascent + descent + leading) / size` of the font a request resolves to: the line height
    /// Slint gives a `Text` of that family, needed to place a fragment's baseline exactly.
    fn natural(&mut self, family: &'static str, weight: f32, italic: bool) -> f32 {
        let key = (family, weight as u16, italic);
        if let Some(r) = self.natural.get(&key) {
            return *r;
        }
        let st = rich::St { italic, ..Default::default() };
        let spans = [Span { text: "x".into(), st }];
        let l = self.build("x", &spans, &[0..1], Base { family, size: 100.0, weight, lh: 1.0, color: 0 }, None);
        let mut l = l;
        l.break_all_lines(None);
        let ratio = l
            .lines()
            .next()
            .and_then(|line| line.runs().next().map(|r| *r.font_metrics()))
            .map_or(1.2, |m| (m.ascent + m.descent + m.leading) / (100.0 * self.sf));
        self.natural.insert(key, ratio);
        ratio
    }

    /// Lays `spans` out and appends their display list to `out`.
    fn text(&mut self, out: &mut RowLayout, a: TextArgs) -> TextOut {
        let (mut text, mut ranges) = (String::new(), Vec::new());
        for s in a.spans {
            let at = text.len();
            if s.st.emoji.is_none() {
                text.push_str(&s.text);
            }
            ranges.push(at..text.len());
        }
        let mut layout = self.build(&text, a.spans, &ranges, a.base, a.chip_w);
        let (sf, inv) = (self.sf, 1.0 / self.sf);
        layout.break_all_lines(a.width.map(|w| w * sf));
        layout.align(Alignment::Start, AlignmentOptions::default());
        let mut res = TextOut { w: layout.full_width() * inv, h: layout.height() * inv, chip: None };
        // (span, line, index into out.under) of the last code/mention background, to extend it.
        let mut last_bg: Option<(usize, usize, usize)> = None;
        let mut emoji = a.spans.iter().filter(|s| s.st.emoji.is_some());
        for (li, line) in layout.lines().enumerate() {
            let lm = *line.metrics();
            let (top, lh) = (a.y + lm.block_min_coord * inv, (lm.block_max_coord - lm.block_min_coord) * inv);
            for item in line.items() {
                let gr = match item {
                    PositionedLayoutItem::InlineBox(b) => {
                        match b.id {
                            BOX_CHIP => res.chip = Some((a.x + b.x * inv, a.y + b.y * inv)),
                            BOX_EMOJI if emoji.next().is_some() => out.pics.push(Pic {
                                x: a.x + b.x * inv,
                                y: a.y + b.y * inv,
                                w: b.width * inv,
                                h: b.height * inv,
                                source: self.images.emoji.clone(),
                                radius: 0.0,
                            }),
                            _ => {}
                        }
                        continue;
                    }
                    PositionedLayoutItem::GlyphRun(gr) => gr,
                };
                let si = gr.style().brush as usize;
                let (st, run) = (&a.spans[si].st, gr.run());
                // shortcut: assumes left-to-right text, where a glyph run is the part of its
                // line run inside one span; right-to-left runs need cluster walking.
                let r = run.text_range();
                let (lo, hi) = (r.start.max(ranges[si].start), r.end.min(ranges[si].end));
                if lo >= hi {
                    continue;
                }
                let t = text[lo..hi].trim_end_matches('\n');
                if t.is_empty() {
                    continue;
                }
                // Font metrics and positions come back in physical pixels.
                let (m, size) = (*run.font_metrics(), run.font_size() * inv);
                let (ascent, descent) = (m.ascent * inv, m.descent * inv);
                let (family, weight) = if st.code { (MONO, a.base.weight) } else { (a.base.family, if st.bold { 700.0 } else { a.base.weight }) };
                let (x, adv) = (a.x + gr.offset() * inv, gr.advance() * inv);
                // femtovg snaps glyphs to whole device pixels; snap the baseline the same way,
                // or fragments of one line could round to different rows.
                let baseline = (a.y * sf + gr.baseline()).round() * inv;
                // Slint centres the font's content area in the requested font's natural line height.
                let natural = self.natural(family, weight, st.italic) * size;
                let y = baseline - ascent - (natural - (ascent + descent)) / 2.0;
                let color = if st.link.is_some() || st.mention.is_some() { ACCENT } else { a.base.color };
                out.frags.push(Frag {
                    x,
                    y,
                    text: t.into(),
                    family: family.into(),
                    size,
                    weight: weight as i32,
                    italic: st.italic,
                    color: rgb(color),
                });
                if st.code || st.mention.is_some() || (st.spoiler && a.revealed) {
                    match last_bg {
                        Some((s, l, i)) if s == si && l == li => out.under[i].w = x + adv + 4.0 - out.under[i].x,
                        _ => {
                            last_bg = Some((si, li, out.under.len()));
                            let (c, radius) = match () {
                                _ if st.mention.is_some() => (rgba(ACCENT, 0.16), (lh - 4.0) / 2.0),
                                _ if st.code => (rgb(0x13222c), 4.0),
                                _ => (rgba(TEXT, 0.08), 3.0),
                            };
                            out.under.push(deco(x - 4.0, top + 2.0, adv + 8.0, lh - 4.0, c, radius));
                        }
                    }
                }
                if st.strike {
                    out.over.push(deco(x, baseline - m.strikethrough_offset * inv, adv, (m.strikethrough_size * inv).max(1.0), rgb(color), 0.0));
                }
                if st.link.is_some() {
                    out.over.push(Deco { dotted: true, ..deco(x, baseline - (m.underline_offset * inv).min(-2.0), adv, 1.0, rgb(ACCENT), 0.0) });
                }
                let action = match (&st.link, &st.mention) {
                    _ if st.spoiler && !a.revealed => {
                        out.over.push(deco(x, top + 2.0, adv, lh - 4.0, rgb(BORDER), 3.0));
                        Some(Action::Spoiler)
                    }
                    (Some(url), _) => Some(Action::Link(url.clone())),
                    (_, Some(name)) => Some(Action::Mention(name.clone())),
                    _ => None,
                };
                if let Some(action) = action {
                    out.hot.push(Hot { rect: [x, top, x + adv, top + lh], action });
                }
            }
        }
        if a.selectable {
            out.units.push(UnitLayout { x: a.x, y: a.y, w: res.w, h: res.h, layout });
        }
        res
    }

    fn plain(&mut self, out: &mut RowLayout, text: &str, base: Base, x: f32, y: f32) -> TextOut {
        let spans = [Span { text: text.into(), st: Default::default() }];
        self.text(out, TextArgs { spans: &spans, base, width: None, x, y, chip_w: None, revealed: true, selectable: false })
    }

    /// One message row. Sizes follow ../reference/tokens.md, section 4.
    pub fn row(&mut self, m: &Msg, row_w: f32) -> RowLayout {
        let mut out = RowLayout::default();
        let (tx, tw) = (46.0, row_w - 50.0);
        let units = rich::units(m);
        let mut y = 11.0;
        let rev = m.revealed;
        let author = Base { color: if m.own { ACCENT } else { TEXT }, ..AUTHOR };
        let aw = self.text(&mut out, sel(&units[0].spans, author, None, tx, y, rev)).w;
        self.text(&mut out, sel(&units[1].spans, TIME, None, tx + aw + 8.0, y + 2.0, rev));
        y += 18.0 + 6.0;
        out.body_y = y;
        for (i, u) in units[2..].iter().enumerate() {
            match u.kind {
                Kind::Quote => {
                    y += 4.0;
                    let h = self.text(&mut out, sel(&u.spans, QUOTE, Some(tw - 14.0), tx + 14.0, y, rev)).h;
                    out.under.push(deco(tx, y, 3.0, h, rgb(FAINT), 1.5));
                    y += h + 4.0;
                }
                Kind::Code => {
                    y += 4.0;
                    let h = self.text(&mut out, sel(&u.spans, CODE, Some(tw - 24.0), tx + 12.0, y + 8.0, rev)).h;
                    out.under.push(Deco { border: rgb(BORDER), ..deco(tx, y, tw, h + 16.0, rgb(PANEL), 6.0) });
                    y += h + 16.0 + 4.0;
                }
                _ => {
                    // The reply chip is an inline box at the start of the first paragraph, so
                    // following lines wrap under the chip like in the web UI.
                    let chip = m.reply.as_ref().filter(|_| i == 0).map(|name| format!("\u{21aa} {name}:"));
                    let chip_w = chip.as_ref().map(|label| {
                        let mut scratch = RowLayout::default();
                        self.plain(&mut scratch, label, CHIP, 0.0, 0.0).w + 14.0
                    });
                    let r = self.text(&mut out, TextArgs { chip_w, ..sel(&u.spans, BODY, Some(tw), tx, y, rev) });
                    if let (Some(label), Some(w), Some((cx, cy))) = (chip, chip_w, r.chip) {
                        out.under.push(deco(cx, cy, w, 19.8, rgb(PANEL), 3.0));
                        out.under.push(deco(cx, cy, 2.0, 19.8, rgb(FAINT), 0.0));
                        self.plain(&mut out, &label, CHIP, cx + 8.0, cy);
                    }
                    y += r.h;
                }
            }
        }
        if m.image.is_some() {
            out.pics.push(Pic { x: tx, y: y + 6.0, w: 320.0, h: 180.0, source: self.images.attach.clone(), radius: 8.0 });
            y += 6.0 + 180.0 + 4.0;
        }
        if let Some(c) = &m.card {
            y += 12.0;
            let cw = (tw * 0.8).min(544.0);
            out.under.push(Deco { border: rgb(BORDER), ..deco(tx, y, cw, 119.8, rgb(PANEL), 12.0) });
            let pw = (cw - 2.0) * 0.42;
            out.pics.push(Pic { x: tx + 1.0, y: y + 1.0 + (117.8 - pw * 9.0 / 16.0) / 2.0, w: pw, h: pw * 9.0 / 16.0, source: self.images.thumb.clone(), radius: 0.0 });
            let (lx, mut ly) = (tx + 1.0 + pw + 12.0, y + 13.0);
            let small = Base { size: 10.9, lh: 18.0, color: DIM, ..BODY };
            for (text, base) in [
                (&c.provider, small),
                (&c.title, Base { size: 14.6, weight: 700.0, lh: 19.7, ..BODY }),
                (&c.author, Base { size: 12.2, lh: 20.1, color: DIM, ..BODY }),
                (&c.site, Base { color: FAINT, ..small }),
            ] {
                ly += self.plain(&mut out, text, base, lx, ly).h + 6.0;
            }
            y += 119.8 + 4.0;
        }
        if !m.reactions.is_empty() {
            y += 6.0 + 3.0;
            let mut x = tx + 8.0;
            for (emoji, n) in &m.reactions {
                let at = out.under.len();
                let w = self.plain(&mut out, &format!("{emoji} {n}"), REACT, x + 9.0, y + 6.0).w + 18.0;
                out.under.insert(at, Deco { border: rgb(BORDER), ..deco(x, y, w, 28.0, rgb(PANEL), 14.0) });
                x += w + 6.0;
            }
            y += 28.0 + 3.0;
        }
        out.body_h = y - out.body_y;
        out.height = y + 11.0;
        out
    }

    /// Debug aid: which font families does the collection fall back to for symbols?
    pub fn debug_fallback(&mut self, text: &str) {
        for tag in [b"Zyyy", b"Zsym", b"Zsye", b"Latn"] {
            let ids: Vec<_> = self.fcx.collection.fallback_families(parley::fontique::FallbackKey::new(parley::fontique::Script::from_bytes(*tag), None)).collect();
            let names: Vec<_> = ids.iter().map(|id| self.fcx.collection.family_name(*id).unwrap_or("?").to_string()).collect();
            println!("fallback {}: {names:?}", String::from_utf8_lossy(tag));
        }
        let spans = rich::inline(text);
        let l = self.build(text, &spans, &[0..text.len()], BODY, None);
        let mut l = l;
        l.break_all_lines(None);
        for line in l.lines() {
            for run in line.runs() {
                let f = run.font();
                println!("run {:?} blob {} len {} index {}", &text[run.text_range()], f.data.id(), f.data.len(), f.index);
            }
        }
    }

    /// For `--probe`: one paragraph with the font's own line height, as fragments.
    /// `words` cuts it into one span per word, so fragments start at fractional x positions.
    pub fn probe(&mut self, text: &str, width: f32, words: bool) -> (Vec<Frag>, f32) {
        let mut out = RowLayout::default();
        let spans: Vec<Span> = if words {
            text.split_inclusive(' ').map(|w| Span { text: w.into(), st: Default::default() }).collect()
        } else {
            rich::inline(text)
        };
        let base = Base { lh: 0.0, ..BODY };
        let r = self.text(&mut out, TextArgs { spans: &spans, base, width: Some(width), x: 0.0, y: 0.0, chip_w: None, revealed: true, selectable: false });
        (out.frags, r.h)
    }
}
