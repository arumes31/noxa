//! The chat log: own virtual list (exact heights, scroll anchoring), selection across messages,
//! pointer and key handling. All state lives here; Slint rows are throwaway views of it.
use crate::layout::{rgba, Action, Fonts, RowLayout, ACCENT};
use crate::rich::{self, Msg};
use crate::{Deco, LogState, Main, Row};
use parley::{Affinity, Cursor, Selection};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

const PAD: f64 = 18.0; // chat log padding, top and bottom
const GAP: f32 = 2.0; // vertical margin between rows
const ESTIMATE: f32 = 69.1; // one-line row, used until a row is measured
const ROW_X: f32 = 24.0;

/// A place in the log's text. Ordered, so a selection is just two of these.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Pos {
    pub msg: usize,
    pub unit: usize,
    pub byte: usize,
}

struct Vis {
    lay: RowLayout,
    row: Row,
    sel: Rc<VecModel<Deco>>,
}

pub struct Log {
    pub msgs: Vec<Msg>,
    heights: Vec<f32>,
    measured: Vec<bool>,
    unmeasured: usize,
    /// offsets[i] is the content y of row i; offsets[len] is the end of the last row.
    offsets: Vec<f64>,
    pub scroll: f64,
    pub vw: f32,
    pub vh: f32,
    pub stick: bool,
    pub fonts: Fonts,
    vis: BTreeMap<usize, Vis>,
    window: Range<usize>,
    model: Rc<VecModel<Row>>,
    ui: slint::Weak<Main>,
    /// (anchor, focus)
    pub sel: Option<(Pos, Pos)>,
    pub dragging: bool,
    pointer: (f32, f32),
    press_hot: Option<usize>,
    last_press: (Instant, f32, f32, u8),
    pub events: Vec<String>,
    pub layouts: usize,
}

impl Log {
    pub fn new(msgs: Vec<Msg>, fonts: Fonts, ui: slint::Weak<Main>) -> Self {
        let n = msgs.len();
        let model = Rc::new(VecModel::default());
        ui.unwrap().global::<LogState>().set_rows(ModelRc::from(model.clone()));
        let mut log = Self {
            msgs,
            heights: vec![ESTIMATE; n],
            measured: vec![false; n],
            unmeasured: n,
            offsets: vec![],
            scroll: f64::MAX,
            vw: 0.0,
            vh: 0.0,
            stick: true,
            fonts,
            vis: BTreeMap::new(),
            window: 0..0,
            model,
            ui,
            sel: None,
            dragging: false,
            pointer: (-1.0, -1.0),
            press_hot: None,
            last_press: (Instant::now(), 0.0, 0.0, 0),
            events: vec![],
            layouts: 0,
        };
        log.offsets();
        log
    }

    // shortcut: O(n) prefix sums on every height change (about 10 microseconds at 10,000 rows);
    // use a Fenwick tree if logs grow to millions of rows.
    fn offsets(&mut self) {
        self.offsets.clear();
        let mut y = PAD;
        for h in &self.heights {
            self.offsets.push(y);
            y += (h + GAP) as f64;
        }
        self.offsets.push(y);
    }

    pub fn content_h(&self) -> f64 {
        self.offsets[self.msgs.len()] - GAP as f64 + PAD
    }
    pub fn max_scroll(&self) -> f64 {
        (self.content_h() - self.vh as f64).max(0.0)
    }
    pub fn all_measured(&self) -> bool {
        self.unmeasured == 0
    }
    pub fn row_top(&self, i: usize) -> f64 {
        self.offsets[i]
    }
    fn row_w(&self) -> f32 {
        self.vw - 54.0
    }
    /// Row whose slot (row plus the gap after it) contains content y.
    fn row_at(&self, y: f64) -> usize {
        self.offsets.partition_point(|o| *o <= y).saturating_sub(1).min(self.msgs.len().saturating_sub(1))
    }

    /// Applies new heights. Rows above the first visible row push the scroll position, so what
    /// the user looks at stays where it is.
    fn set_heights(&mut self, changes: &[(usize, f32)]) {
        let anchor = self.row_at(self.scroll);
        for &(i, h) in changes {
            if i < anchor {
                self.scroll += (h - self.heights[i]) as f64;
            }
            self.heights[i] = h;
            if !self.measured[i] {
                self.measured[i] = true;
                self.unmeasured -= 1;
            }
        }
        self.offsets();
    }

    fn build(&mut self, i: usize) -> Vis {
        self.layouts += 1;
        let m = &self.msgs[i];
        let mut lay = self.fonts.row(m, self.row_w());
        let list = |v: &mut Vec<Deco>| ModelRc::new(VecModel::from(std::mem::take(v)));
        let sel = Rc::new(VecModel::default());
        let row = Row {
            id: i as i32,
            y: 0.0,
            h: lay.height,
            label: format!("{}, {}", m.author, m.time).into(),
            body: rich::body_text(m).into(),
            body_y: lay.body_y,
            body_h: lay.body_h,
            letter: m.letter.as_str().into(),
            avatar: rgba(m.colour, 1.0),
            under: list(&mut lay.under),
            sel: ModelRc::from(sel.clone()),
            frags: ModelRc::new(VecModel::from(std::mem::take(&mut lay.frags))),
            over: list(&mut lay.over),
            pics: ModelRc::new(VecModel::from(std::mem::take(&mut lay.pics))),
        };
        Vis { lay, row, sel }
    }

    /// Brings the Slint rows in line with the scroll position.
    pub fn refresh(&mut self) {
        if self.msgs.is_empty() || self.vh <= 0.0 {
            return;
        }
        let (mut first, mut last);
        let mut pass = 0;
        loop {
            self.scroll = if self.stick { self.max_scroll() } else { self.scroll.clamp(0.0, self.max_scroll()) };
            first = self.row_at(self.scroll).saturating_sub(1);
            last = (self.row_at(self.scroll + self.vh as f64) + 1).min(self.msgs.len() - 1);
            let need: Vec<usize> = (first..=last).filter(|i| !self.measured[*i]).collect();
            pass += 1;
            if need.is_empty() || pass > 8 {
                break;
            }
            let mut changes = vec![];
            for i in need {
                let v = self.build(i);
                changes.push((i, v.lay.height));
                self.vis.insert(i, v);
            }
            self.set_heights(&changes);
        }
        for i in first..=last {
            if !self.vis.contains_key(&i) {
                let v = self.build(i);
                self.vis.insert(i, v);
                self.sel_rects(i);
            }
        }
        self.vis.retain(|i, _| (first..=last).contains(i));
        // Rows that stay keep their Slint elements: only the ends of the model change.
        let new = first..last + 1;
        let old = self.window.clone();
        if old.start >= new.end || new.start >= old.end {
            self.model.set_vec(new.clone().map(|i| self.vis[&i].row.clone()).collect::<Vec<_>>());
        } else {
            for _ in old.start..new.start.min(old.end) {
                self.model.remove(0);
            }
            for _ in new.end.max(old.start)..old.end {
                self.model.remove(self.model.row_count() - 1);
            }
            for i in (new.start..old.start).rev() {
                self.model.insert(0, self.vis[&i].row.clone());
            }
            for i in old.end..new.end {
                self.model.push(self.vis[&i].row.clone());
            }
        }
        self.window = new;
        // Row y is relative to the first row of the window, so f32 stays exact at any depth.
        // Rows start on whole device pixels: femtovg rounds every glyph to the pixel grid, and a
        // row origin at exactly half a pixel could send two fonts of one line to different rows.
        let sf = self.fonts.sf as f64;
        let snap = |v: f64| ((v * sf).round() / sf) as f32;
        let base = self.offsets[first];
        for (k, i) in (first..=last).enumerate() {
            let y = snap(self.offsets[i] - base);
            let v = self.vis.get_mut(&i).unwrap();
            if v.row.y != y || v.row.h != v.lay.height {
                v.row.y = y;
                self.model.set_row_data(k, v.row.clone());
            }
        }
        let ui = self.ui.unwrap();
        let state = ui.global::<LogState>();
        state.set_origin_y(snap(base - self.scroll));
        let (content, vh) = (self.content_h(), self.vh as f64);
        let thumb = (vh * vh / content).clamp(24.0_f64.min(vh), vh);
        state.set_thumb_h(thumb as f32);
        state.set_thumb_y(if self.max_scroll() > 0.0 { (self.scroll / self.max_scroll() * (vh - thumb)) as f32 } else { 0.0 });
        state.set_at_bottom(self.scroll >= self.max_scroll() - 1.0);
    }

    /// Measures rows that were never shown, newest first. Returns false when nothing is left.
    /// Until then the scrollbar thumb is based on the 69.1px estimate for those rows.
    pub fn measure_some(&mut self, budget: Duration) -> bool {
        let start = Instant::now();
        let mut changes = vec![];
        let mut i = self.msgs.len();
        while i > 0 && self.unmeasured > changes.len() && start.elapsed() < budget {
            i -= 1;
            if !self.measured[i] {
                self.layouts += 1;
                changes.push((i, self.fonts.row(&self.msgs[i], self.row_w()).height));
            }
        }
        if !changes.is_empty() {
            self.set_heights(&changes);
            self.refresh();
        }
        self.unmeasured > 0
    }

    pub fn resized(&mut self, w: f32, h: f32) {
        // shortcut: the scale factor is read here only; a window dragged to a monitor with
        // another scale needs a ScaleFactorChanged hook that calls this.
        let sf = self.ui.unwrap().window().scale_factor();
        if w != self.vw || sf != self.fonts.sf {
            self.fonts.sf = sf;
            // Text wraps differently: every height is unknown again. Keep the first visible row in place.
            let anchor = self.row_at(self.scroll);
            let delta = self.scroll - self.offsets[anchor];
            self.vw = w;
            self.measured.fill(false);
            self.unmeasured = self.msgs.len();
            self.vis.clear();
            self.window = 0..0;
            self.model.set_vec(vec![]);
            self.vh = h;
            self.refresh();
            if !self.stick {
                self.scroll = self.offsets[anchor] + delta;
            }
        }
        self.vh = h;
        self.refresh();
    }

    pub fn scroll_to(&mut self, y: f64) {
        self.scroll = y.clamp(0.0, self.max_scroll());
        self.stick = self.scroll >= self.max_scroll() - 1.0;
        self.refresh();
        self.hover();
    }

    /// Puts the top of message `i` at the top of the view.
    pub fn goto(&mut self, i: usize) {
        self.scroll_to(self.offsets[i] - PAD);
        self.scroll_to(self.offsets[i] - PAD); // again: rows measured by the first pass moved the target
    }

    pub fn thumb_dragged(&mut self, thumb_y: f32) {
        let free = self.vh - self.ui.unwrap().global::<LogState>().get_thumb_h();
        if free > 0.0 {
            self.scroll_to((thumb_y / free).clamp(0.0, 1.0) as f64 * self.max_scroll());
        }
    }

    /// Replaces a message's content (edit, link preview arrived, spoiler opened) and re-measures it.
    pub fn edit(&mut self, i: usize, f: impl FnOnce(&mut Msg)) {
        f(&mut self.msgs[i]);
        self.vis.remove(&i);
        if self.window.contains(&i) {
            let v = self.build(i);
            self.model.set_row_data(i - self.window.start, v.row.clone());
            self.set_heights(&[(i, v.lay.height)]);
            self.vis.insert(i, v);
            self.sel_rects(i);
        } else {
            self.layouts += 1;
            let h = self.fonts.row(&self.msgs[i], self.row_w()).height;
            self.set_heights(&[(i, h)]);
        }
        self.refresh();
    }

    // ---- hit testing and selection ----

    /// Text position nearest to a point of the view. `y` is clamped into the view.
    fn hit(&mut self, x: f32, y: f32) -> Option<(Pos, f32, f32)> {
        let cy = self.scroll + y.clamp(0.0, self.vh - 1.0) as f64;
        let i = self.row_at(cy);
        let (lx, ly) = (x - ROW_X, (cy - self.offsets[i]) as f32);
        let v = self.vis.get(&i)?;
        let dist = |lo: f32, hi: f32, p: f32| if p < lo { lo - p } else if p > hi { p - hi } else { 0.0 };
        let (u, unit) = v.lay.units.iter().enumerate().min_by(|(_, a), (_, b)| {
            let key = |u: &crate::layout::UnitLayout| (dist(u.y, u.y + u.h, ly), dist(u.x, u.x + u.w, lx));
            key(a).partial_cmp(&key(b)).unwrap()
        })?;
        // Unit layouts are in physical pixels.
        let (px, py) = ((lx - unit.x) * self.fonts.sf, (ly - unit.y) * self.fonts.sf);
        let byte = Cursor::from_point(&unit.layout, px, py).index();
        Some((Pos { msg: i, unit: u, byte }, px, py))
    }

    fn hot_at(&self, x: f32, y: f32) -> Option<(usize, usize)> {
        if y < 0.0 || y >= self.vh {
            return None;
        }
        let cy = self.scroll + y as f64;
        let i = self.row_at(cy);
        let (lx, ly) = (x - ROW_X, (cy - self.offsets[i]) as f32);
        let hot = &self.vis.get(&i)?.lay.hot;
        hot.iter().position(|h| lx >= h.rect[0] && lx < h.rect[2] && ly >= h.rect[1] && ly < h.rect[3]).map(|k| (i, k))
    }

    fn over_text(&self, x: f32, y: f32) -> bool {
        let cy = self.scroll + y as f64;
        let i = self.row_at(cy);
        let (lx, ly) = (x - ROW_X, (cy - self.offsets[i]) as f32);
        self.vis.get(&i).is_some_and(|v| v.lay.units.iter().any(|u| lx >= u.x && lx < u.x + u.w && ly >= u.y && ly < u.y + u.h))
    }

    fn hover(&mut self) {
        let (x, y) = self.pointer;
        let ui = self.ui.unwrap();
        let state = ui.global::<LogState>();
        if x < 0.0 || y < 0.0 || y >= self.vh {
            state.set_hover_id(-1);
            return;
        }
        let cy = self.scroll + y as f64;
        let i = self.row_at(cy);
        let inside = cy >= self.offsets[i] && cy < self.offsets[i] + self.heights[i] as f64;
        state.set_hover_id(if inside { i as i32 } else { -1 });
        let cursor = if self.dragging || self.hot_at(x, y).is_none() { if self.over_text(x, y) || self.dragging { 2 } else { 0 } } else { 1 };
        state.set_cursor(cursor);
    }

    /// Selection highlight of one visible row, from the selection held here.
    fn sel_rects(&mut self, i: usize) {
        let Some(v) = self.vis.get(&i) else { return };
        let mut rects = vec![];
        if let Some((a, b)) = self.sel.map(|(a, f)| (a.min(f), a.max(f))).filter(|(a, b)| a != b && a.msg <= i && i <= b.msg) {
            for (u, unit) in v.lay.units.iter().enumerate() {
                let here = |byte| Pos { msg: i, unit: u, byte };
                let (lo, hi) = (a.max(here(0)), b.min(here(usize::MAX)));
                if lo.msg != i || hi.msg != i || lo.unit != u || hi.unit != u || lo.byte >= hi.byte {
                    continue;
                }
                let l = &unit.layout;
                let s = Selection::new(Cursor::from_byte_index(l, lo.byte, Affinity::Downstream), Cursor::from_byte_index(l, hi.byte, Affinity::Upstream));
                let inv = 1.0 / self.fonts.sf;
                for (r, _) in s.geometry(l) {
                    rects.push(Deco {
                        x: unit.x + r.x0 as f32 * inv,
                        y: unit.y + r.y0 as f32 * inv,
                        w: (r.x1 - r.x0) as f32 * inv,
                        h: (r.y1 - r.y0) as f32 * inv,
                        color: rgba(ACCENT, 0.32),
                        ..Default::default()
                    });
                }
            }
        }
        if !(rects.is_empty() && v.sel.row_count() == 0) {
            v.sel.set_vec(rects);
        }
    }

    fn sel_changed(&mut self) {
        for i in self.window.clone() {
            self.sel_rects(i);
        }
    }

    pub fn sel_rect_count(&self) -> usize {
        self.vis.values().map(|v| v.sel.row_count()).sum()
    }

    pub fn select_all(&mut self) {
        if let Some(last) = self.msgs.len().checked_sub(1) {
            self.sel = Some((Pos { msg: 0, unit: 0, byte: 0 }, Pos { msg: last, unit: usize::MAX, byte: usize::MAX }));
            self.sel_changed();
        }
    }

    /// The selection as plain text: "Author: time", then the body, one block per line.
    pub fn copy_text(&self) -> String {
        let Some((a, b)) = self.sel.map(|(a, f)| (a.min(f), a.max(f))) else { return String::new() };
        let mut out = String::new();
        for i in a.msg..=b.msg.min(self.msgs.len() - 1) {
            let mut first = true;
            for (u, unit) in rich::units(&self.msgs[i]).iter().enumerate() {
                let here = |byte| Pos { msg: i, unit: u, byte };
                let (lo, hi) = (a.max(here(0)), b.min(here(usize::MAX)));
                if lo.msg != i || hi.msg != i || lo.unit != u || hi.unit != u {
                    continue;
                }
                let part = unit.copy(lo.byte, hi.byte);
                // A unit only touched at its edge (drag ended at its start) adds nothing.
                if part.is_empty() && (lo.byte > 0 || hi.byte == 0) {
                    continue;
                }
                if !out.is_empty() {
                    out += if !first && unit.kind == rich::Kind::Time { " " } else { "\n" };
                }
                first = false;
                out += &part;
            }
        }
        out
    }

    // ---- input ----

    pub fn pointer(&mut self, kind: i32, x: f32, y: f32, shift: bool) -> Option<Action> {
        let mut fired = None;
        match kind {
            0 => {
                let (t, px, py, n) = self.last_press;
                let again = t.elapsed() < Duration::from_millis(500) && (px - x).abs() < 4.0 && (py - y).abs() < 4.0;
                let clicks = if again { n % 3 + 1 } else { 1 };
                self.last_press = (Instant::now(), x, y, clicks);
                self.pointer = (x, y);
                self.press_hot = self.hot_at(x, y).map(|(_, k)| k);
                if let Some((pos, ux, uy)) = self.hit(x, y) {
                    let layout = &self.vis[&pos.msg].lay.units[pos.unit].layout;
                    let at = |byte| Pos { byte, ..pos };
                    self.sel = match clicks {
                        // parley knows word and paragraph ("hard line") boundaries.
                        2 => Some(Selection::word_from_point(layout, ux, uy).text_range()).map(|r| (at(r.start), at(r.end))),
                        3 => Some(Selection::hard_line_from_point(layout, ux, uy).text_range()).map(|r| (at(r.start), at(r.end))),
                        _ => Some((self.sel.filter(|_| shift).map_or(pos, |s| s.0), pos)),
                    };
                    self.dragging = clicks == 1;
                    self.sel_changed();
                }
            }
            2 => {
                self.pointer = (x, y);
                if self.dragging {
                    self.extend();
                }
                self.hover();
            }
            1 => {
                let was_drag = self.dragging;
                self.dragging = false;
                if was_drag && self.sel.is_some_and(|(a, f)| a == f) {
                    self.sel = None;
                    self.sel_changed();
                    if let Some((i, k)) = self.hot_at(x, y).filter(|(_, k)| Some(*k) == self.press_hot) {
                        let action = self.vis[&i].lay.hot[k].action.clone();
                        match &action {
                            Action::Link(url) => self.events.push(format!("link {url}")),
                            Action::Mention(name) => self.events.push(format!("mention {name}")),
                            Action::Spoiler => {
                                self.events.push("spoiler".into());
                                self.edit(i, |m| m.revealed = true);
                            }
                        }
                        fired = Some(action);
                    }
                }
                self.hover();
            }
            _ => {
                self.pointer = (-1.0, -1.0);
                self.hover();
            }
        }
        fired
    }

    fn extend(&mut self) {
        let (x, y) = self.pointer;
        if let (Some((pos, _, _)), Some((anchor, _))) = (self.hit(x, y), self.sel) {
            if self.sel != Some((anchor, pos)) {
                self.sel = Some((anchor, pos));
                self.sel_changed();
            }
        }
    }

    /// Called by a timer while a drag is in progress: scrolls when the pointer is above or
    /// below the log, faster the further away it is, and extends the selection.
    pub fn autoscroll(&mut self) {
        let y = self.pointer.1;
        let over = if y < 0.0 { y } else if y > self.vh { y - self.vh } else { return };
        if self.dragging {
            let step = (over / 3.0).clamp(-60.0, 60.0);
            let step = if step.abs() < 2.0 { 2.0 * step.signum() } else { step };
            self.scroll_to(self.scroll + step as f64);
            self.extend();
        }
    }

    pub fn wheel(&mut self, dy: f32) {
        self.scroll_to(self.scroll - dy as f64);
        if self.dragging {
            self.extend();
        }
    }

    /// Returns the text to put on the clipboard for Ctrl+C.
    pub fn key(&mut self, text: &str, ctrl: bool) -> (bool, Option<String>) {
        let page = (self.vh - 40.0) as f64;
        match (text, ctrl) {
            ("a" | "A" | "\u{1}", true) => self.select_all(),
            ("c" | "C" | "\u{3}", true) => return (true, self.sel.map(|_| self.copy_text())),
            (k, _) if k == key(slint::platform::Key::End) => self.scroll_to(f64::MAX),
            (k, _) if k == key(slint::platform::Key::Home) => self.scroll_to(0.0),
            (k, _) if k == key(slint::platform::Key::PageUp) => self.scroll_to(self.scroll - page),
            (k, _) if k == key(slint::platform::Key::PageDown) => self.scroll_to(self.scroll + page),
            (k, _) if k == key(slint::platform::Key::Escape) => {
                self.sel = None;
                self.sel_changed();
            }
            _ => return (false, None),
        }
        (true, None)
    }

    /// View coordinates of a text position, if its row is on screen (for the scripted checks).
    pub fn point_of(&self, msg: usize, unit: usize, byte: usize) -> Option<(f32, f32)> {
        let u = self.vis.get(&msg)?.lay.units.get(unit)?;
        let r = Cursor::from_byte_index(&u.layout, byte, Affinity::Downstream).geometry(&u.layout, 1.0);
        let inv = 1.0 / self.fonts.sf;
        Some((ROW_X + u.x + r.x0 as f32 * inv, (self.offsets[msg] - self.scroll) as f32 + u.y + ((r.y0 + r.y1) / 2.0) as f32 * inv))
    }

    /// Top and height of every line of a unit, in row coordinates.
    pub fn lines_of(&self, msg: usize, unit: usize) -> Vec<(f32, f32)> {
        let Some(u) = self.vis.get(&msg).and_then(|v| v.lay.units.get(unit)) else { return vec![] };
        let inv = 1.0 / self.fonts.sf;
        u.layout.lines().map(|l| (u.y + l.metrics().block_min_coord * inv, (l.metrics().block_max_coord - l.metrics().block_min_coord) * inv)).collect()
    }

    /// Lays every row out again and returns the largest difference to the stored heights.
    pub fn verify_heights(&mut self) -> f32 {
        let w = self.row_w();
        (0..self.msgs.len()).map(|i| (self.fonts.row(&self.msgs[i], w).height - self.heights[i]).abs()).fold(0.0, f32::max)
    }

    pub fn visible_rows(&self) -> Range<usize> {
        self.window.clone()
    }

    pub fn first_visible(&self) -> usize {
        self.row_at(self.scroll)
    }
}

fn key(k: slint::platform::Key) -> String {
    slint::SharedString::from(k).to_string()
}
