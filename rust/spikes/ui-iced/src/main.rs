//! iced spike: the noXa reference chat screen (see ../reference/README.md).
//! Run: `cargo run --release -- [--messages 30|10000] [--screenshot out.png] [--no-window] [--timing]`
mod data;

use data::{Data, Member, Msg};
use iced::border::Radius;
use iced::font::Weight::{self, Bold, Medium, Normal, Semibold};
use iced::widget::scrollable::{Direction, Rail, Scrollbar, Scroller, Viewport};
use iced::widget::text::LineHeight;
use iced::widget::svg::Svg;
use iced::widget::{button, column, container, image, mouse_area, operation, rich_text, row, scrollable, span, stack, svg, text, text_input, Space, Text};
use iced::{padding, window, Background, Border, Center, Color, Element, Fill, Font, Padding, Size, Subscription, Task, Theme};
use std::path::PathBuf;

const fn hex(v: u32) -> Color {
    Color::from_rgb8((v >> 16) as u8, (v >> 8) as u8, v as u8)
}
// tokens.md section 1
const BG: Color = hex(0x03070a);
const RAISED: Color = hex(0x070d12);
const PANEL: Color = hex(0x0c141c);
const HOVER: Color = hex(0x13222c);
const LINE: Color = hex(0x20313e);
const TEXT: Color = hex(0xedf4f8);
const DIM: Color = hex(0xb5c4d1);
const FAINT: Color = hex(0x8a9dad);
const ACCENT: Color = hex(0x34d9ef);
const ACCENT_DIM: Color = hex(0x0b2833);
const DANGER: Color = hex(0xff8294);
const WARN: Color = hex(0xf2c078);
const ONLINE: Color = hex(0x58d68d);

const OUTFIT: Font = Font::with_name("Outfit");
const MONO: Font = Font::with_name("JetBrains Mono");
// Arrows such as ↪ and ▶ fall back to the colour emoji font unless a symbol font is named (system font, Windows only).
const SYMBOL: Font = Font::with_name("Segoe UI Symbol");
const LOG_PAD: f32 = 18.0;
const CHROME_H: f32 = 303.6; // window height minus chat log height (800 - 496.4)

type El<'a> = Element<'a, Ev>;

#[derive(Debug, Clone)]
pub enum Ev {
    Scrolled(Viewport),
    Resized(Size),
    Maximized(bool),
    ToggleSpeaking,
    Tick(iced::time::Instant),
    Hover(Option<usize>),
    CaptionHover(Option<u8>),
    Draft(String),
    Send,
    Drag,
    ToggleMax,
    Minimize,
    Close,
    Resize(window::Direction),
    Shoot,
    Shot(window::Screenshot),
    Noop,
}

#[derive(Clone, Default)]
pub struct Args {
    pub messages: usize,
    pub screenshot: Option<PathBuf>,
    pub no_window: bool,
    pub timing: bool,
    pub voice: bool, // the second reference picture: self has joined the voice channel
    pub speaking: bool,     // start with the speaking animation on (the S key toggles it)
    pub force_motion: bool, // animate even when Windows has "Animation effects" off (this test machine has)
    pub delay_ms: Option<u64>, // wait before --screenshot, to catch another phase of the animation
    pub scale: Option<f32>, // UI scale factor on top of the monitor's, to look at icons at 125% and 150%
}

pub struct App {
    d: &'static Data,
    msgs: Vec<Msg>,
    tops: Vec<f32>, // tops[i] = y of row i below the log padding; tops[len] = end of the last row
    scroll_y: f32,
    view_h: f32,
    hovered: Option<usize>,
    caption_hover: Option<u8>, // which window button is under the pointer: its icon cannot see the button's hover
    draft: String,
    bar_press: Option<std::time::Instant>,
    thumb: image::Handle,
    logo: image::Handle,
    hero: svg::Handle,
    maximized: bool,
    speaking: iced::Animation<bool>, // true while the speaking light runs
    now: iced::time::Instant,
    reduce_motion: bool,
    args: Args,
}

fn t<'a>(s: impl text::IntoFragment<'a>, size: f32, color: Color, weight: Weight) -> Text<'a> {
    // 1.26 is what Chromium's "normal" line height gives for Outfit (14px text -> 18px box)
    text(s).size(size).color(color).font(Font { weight, ..OUTFIT }).line_height(LineHeight::Relative(1.26))
}

/// Background, optional 1px border and corner radius: the box style used almost everywhere.
fn bx(bg: Option<Color>, line: Option<Color>, radius: impl Into<Radius>) -> impl Fn(&Theme) -> container::Style {
    let radius = radius.into();
    move |_| container::Style {
        background: bg.map(Background::Color),
        border: Border { color: line.unwrap_or(Color::TRANSPARENT), width: if line.is_some() { 1.0 } else { 0.0 }, radius },
        ..Default::default()
    }
}

// iced borders are all four sides or nothing, so every one-sided CSS border is a 1px box of its own.
fn hline<'a>() -> El<'a> {
    container(Space::new()).width(Fill).height(1).style(bx(Some(LINE), None, 0)).into()
}
fn vline<'a>() -> El<'a> {
    container(Space::new()).width(1).height(Fill).style(bx(Some(LINE), None, 0)).into()
}

/// An app icon from `../reference/icons/<name>.svg`, drawn at `size` px in one colour.
/// The files use `stroke="currentColor"`; the svg widget's colour filter replaces it.
fn ico<'a>(name: &str, size: f32, color: Color) -> Svg<'a> {
    let path = ref_dir().join("icons").join(format!("{name}.svg"));
    // The filter paints the whole icon in one colour. These two have a red slash, so their stroke colour is
    // written into the SVG text instead and no filter is used.
    if matches!(name, "headphonesOff" | "phoneOff") {
        let [r, g, b, _] = color.into_rgba8();
        let doc = std::fs::read_to_string(&path).expect("icon file").replace("currentColor", &format!("#{r:02x}{g:02x}{b:02x}"));
        return svg(svg::Handle::from_memory(doc.into_bytes())).width(size).height(size);
    }
    svg(svg::Handle::from_path(path)).width(size).height(size).style(move |_, _| svg::Style { color: Some(color) })
}

/// The same icon centred in a box of the real button's size.
fn icon<'a>(name: &str, size: f32, color: Color, w: f32, h: f32) -> El<'a> {
    container(ico(name, size, color)).center_x(w).center_y(h).into()
}

fn ref_dir() -> &'static PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../reference"));
        if dir.exists() { dir } else { PathBuf::from("../reference") }
    })
}

/// A bordered button-like box with centred content.
fn btn<'a>(w: impl Into<iced::Length>, h: f32, radius: f32, line: Option<Color>, inner: impl Into<El<'a>>) -> El<'a> {
    container(inner).center_x(w).center_y(h).style(bx(line.map(|_| PANEL), line, radius)).into()
}

/// Minimize, maximize/restore or close button in the top bar: 42 x 35 with a 12px icon (tokens.md section 8).
fn caption<'a>(name: &'static str, ev: Ev, nr: u8, hovered: Option<u8>) -> El<'a> {
    let close = nr == 2;
    // The svg widget's own hover status is true only over the 12px glyph (seen in a picture), so the app keeps the hover.
    let colour = if hovered != Some(nr) { DIM } else if close { Color::WHITE } else { TEXT };
    let glyph = svg(svg::Handle::from_path(ref_dir().join("icons").join(format!("{name}.svg")))).width(12).height(12)
        .style(move |_, _| svg::Style { color: Some(colour) });
    let button = button(container(glyph).center(Fill)).on_press(ev).padding(0).width(42).height(35)
        .style(move |_, status| button::Style {
            background: match status {
                button::Status::Hovered | button::Status::Pressed if close => Some(hex(0xc42b1c).into()),
                button::Status::Hovered => Some(HOVER.into()),
                button::Status::Pressed => Some(LINE.into()),
                _ => None,
            },
            text_color: TEXT,
            ..Default::default()
        });
    mouse_area(button).on_enter(Ev::CaptionHover(Some(nr))).on_exit(Ev::CaptionHover(None)).into()
}

/// The room picture of the right panel (CSS art in the app), as one generated SVG: sky, moon, two mountain rows.
fn hero_svg() -> svg::Handle {
    const SHAPE: [(f32, f32); 9] = [(0.0, 80.0), (16.0, 40.0), (25.0, 65.0), (40.0, 8.0), (58.0, 62.0), (72.0, 22.0), (100.0, 75.0), (100.0, 100.0), (0.0, 100.0)];
    // each row is the same polygon in its own box (x, y, width, height); the front row is mirrored
    let row = |x: f32, y: f32, w: f32, h: f32, flip: bool, fill: &str| {
        let pts: String = SHAPE.iter().map(|(px, py)| format!("{:.1},{:.1} ", x + w * if flip { 100.0 - px } else { *px } / 100.0, y + h * py / 100.0)).collect();
        format!(r#"<polygon points="{pts}" fill="{fill}"/>"#)
    };
    let doc = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 273 110"><defs>
<linearGradient id="sky" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#081224"/><stop offset="1" stop-color="#203347"/></linearGradient>
<radialGradient id="glow"><stop offset="0.23" stop-color="#bfd9ef" stop-opacity="0.125"/><stop offset="1" stop-color="#bfd9ef" stop-opacity="0"/></radialGradient></defs>
<rect width="273" height="110" fill="url(#sky)"/><circle cx="204.75" cy="30.8" r="26" fill="url(#glow)"/><circle cx="204.75" cy="30.8" r="5" fill="#dcecf8"/>{}{}</svg>"##,
        row(-13.65, 22.0, 300.3, 88.0, false, "#101d2b"),
        row(-32.76, 46.2, 338.52, 64.8, true, "#080f18"),
    );
    svg::Handle::from_memory(doc.into_bytes())
}

fn scroll_style(theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    use scrollable::Status::{Dragged, Hovered};
    let thumb = match status {
        Dragged { is_vertical_scrollbar_dragged: true, .. } => ACCENT,
        Hovered { is_vertical_scrollbar_hovered: true, .. } => Color { a: 0.55, ..FAINT },
        _ => Color { a: 0.35, ..FAINT },
    };
    let rail = Rail { background: None, border: Border::default(), scroller: Scroller { background: thumb.into(), border: iced::border::rounded(999) } };
    scrollable::Style { vertical_rail: rail, horizontal_rail: rail, gap: None, ..scrollable::default(theme, status) }
}

/// Resize grips for the frameless window: invisible strips on the four edges and corners.
fn grips<'a>() -> El<'a> {
    use iced::mouse::Interaction::{ResizingDiagonallyDown as Down, ResizingDiagonallyUp as Up, ResizingHorizontally as Horizontal, ResizingVertically as Vertical};
    use window::Direction::*;
    let g = |w: iced::Length, h: iced::Length, dir, cursor| mouse_area(Space::new().width(w).height(h)).on_press(Ev::Resize(dir)).interaction(cursor);
    let (edge, corner) = (iced::Length::Fixed(4.0), iced::Length::Fixed(8.0));
    column![
        row![g(corner, edge, NorthWest, Down), g(Fill, edge, North, Vertical), g(corner, edge, NorthEast, Up)],
        row![g(edge, Fill, West, Horizontal), Space::new().width(Fill).height(Fill), g(edge, Fill, East, Horizontal)].height(Fill),
        row![g(corner, edge, SouthWest, Up), g(Fill, edge, South, Vertical), g(corner, edge, SouthEast, Down)],
    ].into()
}

/// CSS `ease-in-out` is cubic-bezier(0.42, 0, 0.58, 1): find t for x by bisection, return y.
fn css_ease_in_out(x: f32) -> f32 {
    let bezier = |t: f32, p1: f32, p2: f32| 3.0 * (1.0 - t).powi(2) * t * p1 + 3.0 * (1.0 - t) * t * t * p2 + t.powi(3);
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if bezier(mid, 0.42, 0.58) < x { lo = mid } else { hi = mid }
    }
    bezier((lo + hi) / 2.0, 0.0, 1.0)
}

/// CSS `filter: brightness(b) saturate(s)` on one colour (both work on sRGB values and clamp).
fn css_filter(c: Color, brightness: f32, s: f32) -> Color {
    let (r, g, b) = ((c.r * brightness).min(1.0), (c.g * brightness).min(1.0), (c.b * brightness).min(1.0));
    let grey = 0.213 * r + 0.715 * g + 0.072 * b;
    let sat = |v: f32| (grey + (v - grey) * s).clamp(0.0, 1.0);
    Color { r: sat(r), g: sat(g), b: sat(b), a: c.a }
}

fn mix(a: Color, b: Color, share_of_b: f32) -> Color {
    let m = |x: f32, y: f32| x + (y - x) * share_of_b;
    Color { r: m(a.r, b.r), g: m(a.g, b.g), b: m(a.b, b.b), a: 1.0 }
}

/// The Windows setting "Animation effects" (CSS prefers-reduced-motion). iced has no API for it, so one Win32 call.
fn reduce_motion() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SystemParametersInfoW(action: u32, param: u32, out: *mut i32, flags: u32) -> i32;
        }
        let mut on: i32 = 1;
        // SAFETY: SPI_GETCLIENTAREAANIMATION (0x1042) writes one BOOL to `out`, which points to a live i32.
        let ok = unsafe { SystemParametersInfoW(0x1042, 0, &mut on, 0) };
        ok != 0 && on == 0
    }
    #[cfg(not(windows))]
    false
}

fn avatar<'a>(letter: &'a str, bg: Color, size: f32, font: f32, fg: Color, line: Option<Color>) -> El<'a> {
    container(t(letter, font, fg, Semibold)).center(size).style(bx(Some(bg), line, size / 2.0)).into()
}

fn colour(css: &str) -> Color {
    hex(u32::from_str_radix(&css[1..], 16).expect("colour must be #rrggbb"))
}

fn ui(d: &'static Data, keys: &[&str]) -> &'static str {
    keys.iter().fold(&d.ui_text, |v, k| &v[*k]).as_str().unwrap_or_else(|| panic!("ui_text {keys:?} missing"))
}

fn log_id() -> iced::widget::Id {
    iced::widget::Id::new("chat-log")
}
fn input_id() -> iced::widget::Id {
    iced::widget::Id::new("chat-text")
}

impl App {
    pub fn new(args: Args) -> Self {
        let dir = ref_dir();
        let d = data::load(&dir.join("chat-data.json"));
        let thumb = d.messages.iter().find_map(|m| m.link_preview.as_ref()).map(|c| dir.join(&c.image));
        let mut app = App {
            d,
            msgs: data::messages(d, args.messages),
            tops: Vec::new(),
            scroll_y: 0.0,
            view_h: 800.0 - CHROME_H,
            hovered: None,
            caption_hover: None,
            draft: String::new(),
            bar_press: None,
            thumb: image::Handle::from_path(thumb.expect("the data has one link card")),
            logo: image::Handle::from_path(dir.join("icons/logo.png")),
            hero: hero_svg(),
            maximized: false,
            // CSS: animation: speaking-avatar-light 1.1s ease-in-out infinite alternate
            speaking: iced::Animation::new(false).duration(std::time::Duration::from_millis(1100)).easing(iced::animation::Easing::Custom(css_ease_in_out)).repeat_forever().auto_reverse(),
            now: iced::time::Instant::now(),
            reduce_motion: reduce_motion() && !args.force_motion,
            args,
        };
        app.to_end();
        if app.args.speaking {
            app.speaking.go_mut(true, app.now);
        }
        app
    }

    pub fn boot(args: Args) -> (Self, Task<Ev>) {
        let shoot = args.screenshot.is_some();
        let delay = args.delay_ms.unwrap_or(1500);
        // shortcut: the app scrolls the open channel into view; here the voice picture's 26px is a fixed number
        let side = if args.voice { 26.0 } else { 0.0 };
        let start = Task::batch([
            operation::snap_to_end(log_id()),
            operation::focus(input_id()),
            operation::scroll_to(iced::widget::Id::new("sidebar"), scrollable::AbsoluteOffset { x: 0.0, y: side }),
        ]);
        // wait for fonts, the picture and the first layout before the screenshot
        let wait = Task::perform(async move { std::thread::sleep(std::time::Duration::from_millis(delay)) }, |()| Ev::Shoot);
        (Self::new(args), if shoot { start.chain(wait) } else { start })
    }

    /// Recomputes the row positions and puts the scroll offset at the end.
    fn to_end(&mut self) {
        let mut y = 0.0;
        self.tops = self.msgs.iter().map(|m| { let top = y; y += m.height + 2.0; top }).collect();
        self.tops.push(y);
        self.scroll_y = (y + 2.0 * LOG_PAD - self.view_h).max(0.0);
    }

    pub fn update(&mut self, ev: Ev) -> Task<Ev> {
        match ev {
            Ev::Scrolled(v) => {
                self.scroll_y = v.absolute_offset().y;
                self.view_h = v.bounds().height;
            }
            Ev::Resized(size) => {
                self.view_h = size.height - CHROME_H;
                // snap and Win+Up also maximise, so ask the window instead of counting clicks
                return window::latest().and_then(window::is_maximized).map(Ev::Maximized);
            }
            Ev::Maximized(yes) => self.maximized = yes,
            Ev::ToggleSpeaking => {
                self.now = iced::time::Instant::now();
                self.speaking = self.speaking.clone().go(!self.speaking.value(), self.now); // restart from the "from" keyframe
                if self.args.timing {
                    eprintln!("speaking {}", self.speaking.value());
                }
            }
            Ev::Tick(now) => self.now = now,
            Ev::Hover(row) => self.hovered = row,
            Ev::CaptionHover(button) => self.caption_hover = button,
            Ev::Draft(s) => self.draft = s,
            Ev::Send if !self.draft.trim().is_empty() => {
                let text = std::mem::take(&mut self.draft);
                // shortcut: wall clock in UTC like the reference, use the local time zone in the real app
                let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let author = data::member_index(self.d, &self.d.me.unique_id);
                let grouped = self.msgs.last().is_some_and(|p| data::grouped(p.author, p.ts, author, ts));
                self.msgs.push(Msg {
                    author,
                    ts,
                    grouped,
                    height: data::row_height(&text, grouped, false, false),
                    text: text.into(),
                    base: None,
                    reply_to: None,
                });
                self.to_end();
                return operation::snap_to_end(log_id());
            }
            // task (e): the window has no OS title bar; these are all built-in iced window tasks
            Ev::Drag => {
                // The OS move loop started by the first press eats the rest of that click, so mouse_area's
                // on_double_click never fires on the bar. Two presses within 400 ms count as a double-click here.
                let second = self.bar_press.replace(std::time::Instant::now()).is_some_and(|t| t.elapsed().as_millis() < 400);
                if second {
                    self.bar_press = None;
                    return window::latest().and_then(window::toggle_maximize);
                }
                return window::latest().and_then(window::drag);
            }
            Ev::ToggleMax => return window::latest().and_then(window::toggle_maximize),
            Ev::Minimize => return window::latest().and_then(|id| window::minimize(id, true)),
            Ev::Close => return window::latest().and_then(window::close),
            Ev::Resize(dir) => return window::latest().and_then(move |id| window::drag_resize(id, dir)),
            Ev::Shoot => return window::latest().and_then(window::screenshot).map(Ev::Shot),
            Ev::Shot(s) => {
                eprintln!("screenshot {}x{} scale {}", s.size.width, s.size.height, s.scale_factor);
                if self.speaking.value() {
                    eprintln!("speaking phase {:.2} (0 = from, 1 = to), reduce motion {}", self.speaking.interpolate(0.0, 1.0, self.now), self.reduce_motion); // phase at the last frame tick
                }
                let path = self.args.screenshot.as_ref().expect("Shot only follows --screenshot");
                ::image::save_buffer(path, &s.rgba, s.size.width, s.size.height, ::image::ColorType::Rgba8).expect("cannot write the screenshot");
                return iced::exit();
            }
            Ev::Send | Ev::Noop => {}
        }
        Task::none()
    }

    pub fn subscription(&self) -> Subscription<Ev> {
        // S toggles the speaking animation, unless a widget (the composer) took the key
        let keys = iced::event::listen_with(|event, status, _| match (event, status) {
            (iced::Event::Keyboard(iced::keyboard::Event::KeyPressed { key: iced::keyboard::Key::Character(c), .. }), iced::event::Status::Ignored) if c.as_str() == "s" => Some(Ev::ToggleSpeaking),
            _ => None,
        });
        // frames are requested only while the animation runs, so the idle window stays idle
        let frames = if self.speaking.value() && !self.reduce_motion { window::frames().map(Ev::Tick) } else { Subscription::none() };
        Subscription::batch([window::resize_events().map(|(_, size)| Ev::Resized(size)), keys, frames])
    }

    pub fn view(&self) -> El<'_> {
        let started = std::time::Instant::now();
        let body = row![self.sidebar(), vline(), self.center(), vline(), self.details()];
        let all = stack![column![self.topbar(), hline(), body], grips()].into();
        if self.args.timing {
            eprintln!("view_us {}", started.elapsed().as_micros());
        }
        all
    }

    /// The member's voice channel; in the voice picture self has joined channel 1.
    fn channel_of(&self, m: &Member) -> u64 {
        let v = &self.d.voice_state;
        if self.args.voice && m.unique_id == self.d.me.unique_id { v["self_voice_channel_id"].as_u64().expect("voice_state") } else { m.voice_channel_id }
    }

    // ---- top bar: 1280 x 44, also the drag area of the frameless window ----
    fn topbar(&self) -> El<'_> {
        let d = self.d;
        let menu = ["Connections", "Settings", "View", "Tools", "Help"].map(|m| t(m, 13.3, DIM, Normal).into());
        let tab = container(row![
            container(Space::new()).width(8).height(8).style(bx(Some(ONLINE), None, 4)),
            Space::new().width(9),
            t(d.server["name"].as_str().expect("server name"), 13.0, TEXT, Semibold),
            Space::new().width(Fill),
            container(t("✕", 12.0, FAINT, Normal).font(SYMBOL)).center_x(24).center_y(28),
        ].align_y(Center))
        .padding(Padding { top: 0.0, right: 10.0, bottom: 0.0, left: 9.0 }).center_y(30).width(155).style(bx(Some(PANEL), Some(ACCENT_DIM), 7));
        let search = container(row![
            ico("search", 16.0, DIM),
            t("Search or jump to…", 12.0, DIM, Medium),
            container(text("Ctrl K").size(10).font(MONO).color(DIM).wrapping(text::Wrapping::None)).padding([2, 5]).style(bx(Some(HOVER), Some(LINE), 4)),
        ].spacing(7).align_y(Center))
        .padding([0, 9]).center_y(30).width(202.7).style(bx(Some(PANEL), Some(LINE), 8));
        let alpha = container(t("ALPHA", 9.0, WARN, Medium)).center_x(48).center_y(20).style(bx(None, Some(LINE), 999));
        // voice latency: dot colour by connection.quality, value in the mono font
        let c = &d.connection;
        let quality = match c["quality"].as_str() { Some("good") => hex(0x54dfac), Some("fair") => WARN, _ => DANGER };
        let latency = container(row![
            container(Space::new()).width(7).height(7).style(bx(Some(quality), None, 4)),
            text(format!("{} ms", c["latency_ms"])).size(12).font(MONO).color(DIM).wrapping(text::Wrapping::None),
        ].spacing(6).align_y(Center)).center_x(63).center_y(24); // the 8px glow of the "good" dot is not drawn
        let bar = container(row![
            Space::new().width(12),
            image(self.logo.clone()).width(22).height(22),
            Space::new().width(8),
            container(t("noXa", 14.0, TEXT, Semibold)).width(40.8),
            container(iced::widget::Row::from_vec(menu.into()).spacing(22).align_y(Center)).padding(padding::left(22)).width(334.4).center_y(Fill),
            vline(),
            Space::new().width(10),
            tab,
            Space::new().width(4.7),
            container(t("+", 20.0, ACCENT, Semibold)).center_x(36).center_y(32),
            Space::new().width(Fill),
            alpha,
            Space::new().width(9.3),
            search,
            Space::new().width(9),
            latency,
            Space::new().width(9),
            btn(28.0, 28.0, 4.0, Some(LINE), ico("bell", 16.0, DIM)),
            Space::new().width(13),
            caption("window-minimise", Ev::Minimize, 0, self.caption_hover),
            caption(if self.maximized { "window-restore" } else { "window-maximise" }, Ev::ToggleMax, 1, self.caption_hover),
            caption("window-close", Ev::Close, 2, self.caption_hover),
        ].align_y(Center))
        .height(43).style(bx(Some(RAISED), None, 0));
        // the bar itself is the drag area; the caption buttons capture their own clicks first
        mouse_area(bar).on_press(Ev::Drag).into()
    }

    // ---- left sidebar: 289px + 1px border ----
    fn sidebar(&self) -> El<'_> {
        let d = self.d;
        let voice_on = self.args.voice;
        let wide = if voice_on { 267.0 } else { 273.0 }; // 6px less when the list scrolls and shows its scrollbar
        let heading = |label: &'static str| t(label, 11.0, FAINT, Semibold); // letter spacing 0.5px is not available
        let head = container(row![
            container(image(self.logo.clone()).width(30).height(30)).center(36).style(bx(Some(PANEL), Some(LINE), 8)),
            column![t(ui(d, &["sidebar_server_name"]), 15.4, TEXT, Semibold), t(ui(d, &["sidebar_server_summary"]), 12.0, DIM, Normal)].spacing(5),
            Space::new().width(Fill),
            ico("chevron", 16.0, DIM),
            Space::new().width(16),
        ].spacing(8).align_y(Center)).padding(padding::left(14)).center_y(75);

        let messages = container(row![ico("messages", 16.0, FAINT), t(ui(d, &["sidebar_direct_row"]), 14.0, DIM, Medium)].spacing(8).align_y(Center))
            .padding([0, 8]).center_y(30).width(wide);

        let voice = d.channels.iter().find(|c| c.kind == "voice").expect("one voice channel");
        let mut in_voice: Vec<&Member> = d.members.iter().filter(|m| self.channel_of(m) == voice.id).collect();
        in_voice.sort_by(|a, b| a.name.cmp(&b.name));
        // the joined voice channel is drawn selected, with a 2px accent edge on the left
        let lobby = row![
            container(Space::new()).width(3).height(30).style(bx(voice_on.then_some(ACCENT), None, 0)),
            container(row![
                ico("chevron", 12.0, if voice_on { TEXT } else { DIM }),
                ico("speaker", 14.0, if voice_on { ACCENT } else { FAINT }),
                t(&voice.name, 14.0, if voice_on { TEXT } else { DIM }, Medium),
                Space::new().width(Fill),
                t(in_voice.len().to_string(), 11.9, DIM, Normal),
            ].spacing(7).align_y(Center)).padding(Padding { top: 0.0, right: 8.0, bottom: 0.0, left: if voice_on { 8.0 } else { 6.0 } }).center_y(30).width(wide - 3.0)
                .style(bx(voice_on.then_some(ACCENT_DIM), None, Radius::default().top_right(4).bottom_right(4))),
        ];
        let rows = in_voice.len() as f32;
        let mut tree = column![].spacing(1);
        for m in in_voice {
            let away = m.status == "away";
            let own = m.unique_id == d.me.unique_id;
            let dot = container(Space::new()).width(10).height(10).style(move |_| container::Style {
                background: Some(if away { WARN } else { ONLINE }.into()),
                border: Border { color: PANEL, width: 2.0, radius: 5.0.into() },
                ..Default::default()
            });
            // item 11: Bene is the member who speaks (speaking-avatar.css)
            let speaks = self.speaking.value() && m.unique_id == "u-bene";
            let face: El<'_> = if speaks {
                // keyframes: brightness 1.12 -> 1.32, saturate 1.04 -> 1.12; with "reduce motion" the fixed 1.22 / 1.08
                let p: f32 = if self.reduce_motion { 0.5 } else { self.speaking.interpolate(0.0, 1.0, self.now) };
                let lit = move |c: Color| css_filter(c, 1.12 + 0.20 * p, 1.04 + 0.08 * p);
                let ring = mix(ACCENT, Color::WHITE, 0.15); // inset 0 0 0 1px color-mix(accent 85%, white)
                let glow = iced::Shadow { color: Color { a: 0.6, ..ACCENT }, offset: iced::Vector::ZERO, blur_radius: 7.0 };
                let light = container(t(&m.avatar.text, 11.0, lit(hex(0x101820)), Semibold)).center(26).style(move |_| container::Style {
                    background: Some(lit(colour(&m.avatar.colour)).into()),
                    border: Border { color: ring, width: 1.0, radius: 13.0.into() },
                    shadow: glow,
                    ..Default::default()
                });
                stack![light, container(dot).align_right(28).align_bottom(28)].into()
            } else {
                stack![avatar(&m.avatar.text, colour(&m.avatar.colour), 26.0, 11.0, hex(0x101820), None), container(dot).align_right(28).align_bottom(28)].into()
            };
            let name = if own { format!("{} (you)", m.name) } else { m.name.clone() };
            let mut marks = row![].spacing(8).align_y(Center);
            if voice_on {
                // "exchanging encryption keys" ring; the app leaves one quarter open and spins it, a container border cannot
                if !own {
                    marks = marks.push(container(container(Space::new()).width(10).height(10).style(move |_| container::Style {
                        border: Border { color: ACCENT, width: 2.0, radius: 5.0.into() },
                        ..Default::default()
                    })).center_x(16));
                }
            }
            if away {
                marks = marks.push(t("🕐", 11.0, DIM, Normal));
            }
            match m.voice.as_str() {
                "idle" if own => marks = marks.push(ico("mic", 16.0, DIM)),
                "idle" => {}
                "deafened" => marks = marks.push(ico("micOff", 16.0, DIM)).push(ico("headphonesOff", 16.0, DIM)),
                _ => marks = marks.push(ico("micOff", 16.0, DIM)),
            }
            let line = row![face, t(name, 14.0, Color { a: if away { 0.6 } else { 1.0 }, ..if speaks { TEXT } else { DIM } }, Normal), Space::new().width(Fill), marks].spacing(12).align_y(Center);
            tree = tree.push(container(line).padding([0, 7]).center_y(36).width(wide - 25.0));
        }
        let tree = row![Space::new().width(18), container(Space::new()).width(1).height(37.0 * rows - 1.0).style(bx(Some(LINE), None, 0)), Space::new().width(6), tree];

        let mut channels = column![];
        for c in &d.channels {
            let open = c.id == d.open_channel_id;
            let linked = c.kind == "voice";
            let live = linked && voice_on; // the linked chat of the joined voice channel
            let mut line = row![ico("hash", 14.0, FAINT), t(&c.name, 13.5, if open { TEXT } else { DIM }, Medium)].spacing(8).align_y(Center);
            if linked {
                line = line.push(Space::new().width(Fill)).push(ico("speaker", 12.0, if live { ACCENT } else { FAINT }));
            }
            let bg = if open { Some(ACCENT_DIM) } else if live { Some(hex(0x0b1f26)) } else { None };
            channels = channels.push(row![
                container(Space::new()).width(2).height(30).style(bx(live.then_some(hex(0x1b6976)), None, 0)),
                container(line).padding(Padding { top: 0.0, right: 8.0, bottom: 0.0, left: 6.0 }).center_y(30).width(wide - 2.0).style(bx(bg, None, 4)),
            ]);
        }

        let list = column![
            Space::new().height(14),
            container(heading("Direct")).padding(padding::left(6)),
            Space::new().height(8),
            messages,
            Space::new().height(25),
            container(row![heading("Voice"), Space::new().width(Fill), ico("search", 14.0, FAINT), Space::new().width(20), ico("plus", 14.0, FAINT)].align_y(Center).height(18)).padding(padding::left(6).right(7)).width(wide),
            Space::new().height(6),
            lobby,
            Space::new().height(4),
            tree,
            Space::new().height(36),
            container(heading("Text")).padding(padding::left(6)),
            Space::new().height(8),
            channels,
        ].padding([0, 8]);
        let bar = Scrollbar::new().width(6).scroller_width(6).margin(0);
        let list = scrollable(list).id(iced::widget::Id::new("sidebar")).direction(Direction::Vertical(bar)).height(Fill).width(Fill).style(scroll_style);

        container(column![head, hline(), list, container(self.voice_bar()).padding(10)])
            .width(289).height(Fill).style(bx(Some(RAISED), None, 0)).into()
    }

    // ---- voice bar card: 269 x 195 (236 with the leave button) ----
    fn voice_bar(&self) -> El<'_> {
        let d = self.d;
        let on = self.args.voice;
        let v = &d.ui_text["voice_bar"];
        let s = |k: &str| v[k].as_str().expect("voice_bar text");
        // iced has no text-overflow: ellipsis, so the status line is cut by hand
        let status: String = if on {
            let joined = d.channels.iter().find(|c| Some(c.id) == d.voice_state["self_voice_channel_id"].as_u64()).expect("joined channel");
            format!("{} · {}", d.server["address"].as_str().expect("server address"), joined.name).chars().take(21).collect::<String>() + "…"
        } else {
            s("status_line").chars().take(32).collect::<String>() + "…"
        };
        let tool = |name: &'static str, w: f32, opacity: f32| btn(w, 36.0, 6.0, Some(LINE), ico(name, 20.0, TEXT).opacity(opacity));
        let state = if on {
            row![ico("server", 16.0, hex(0x75d6a6)), Space::new().width(13), ico("phone", 16.0, DIM), Space::new().width(19), ico("phone", 16.0, DIM), Space::new().width(13), ico("lock", 16.0, ACCENT)].align_y(Center)
        } else {
            row![ico("server", 16.0, hex(0x75d6a6)), Space::new().width(13), ico("phoneOff", 16.0, DIM)]
        };
        let mut card = column![
            row![avatar("D", hex(0xbd905e), 32.0, 13.0, Color::WHITE, None), t(s("name"), 14.0, TEXT, Semibold)].spacing(9).align_y(Center),
            row![t(status, 10.5, DIM, Normal), Space::new().width(Fill), state, Space::new().width(4)].align_y(Center).height(20),
            container(t(s("hint"), 10.5, TEXT, Medium)).padding(padding::left(8)).center_y(22),
            btn(Fill, 27.0, 4.0, Some(LINE), t(s("button"), 10.0, TEXT, Semibold)),
            row![tool("mic", 36.0, 1.0), tool("headphones", 51.0, 1.0), tool("cameraOff", 51.0, if on { 1.0 } else { 0.55 }), tool("screen", 51.0, 1.0), stack![tool("settings", 36.0, 1.0), container(t("⌄", 9.0, TEXT, Normal).font(SYMBOL)).align_right(35).align_bottom(37)]].spacing(4.5),
        ].spacing(8);
        if on {
            let leave = container(row![ico("disconnect", 20.0, DANGER), t("Leave voice channel", 12.6, DANGER, Medium)].spacing(5).align_y(Center))
                .center_x(Fill).center_y(30).style(bx(Some(hex(0x8a2635)), Some(hex(0xb43d50)), 7));
            card = card.push(column![Space::new().height(3), leave]);
        }
        container(card).padding(13).width(269).height(if on { 236 } else { 195 }).style(bx(Some(PANEL), Some(LINE), 12)).into()
    }

    // ---- centre column ----
    fn center(&self) -> El<'_> {
        let d = self.d;
        let in_voice = d.members.iter().filter(|m| self.channel_of(m) != 0).count();
        let count = if self.args.voice { format!("{in_voice} in voice") } else { ui(d, &["chat_header_right"]).to_owned() };
        let header = container(row![
            column![t(ui(d, &["chat_header_title"]), 19.6, TEXT, Bold), t(ui(d, &["chat_header_topic"]), 13.0, DIM, Normal)].spacing(6),
            Space::new().width(Fill),
            t(count, 12.0, DIM, Normal),
            Space::new().width(8),
            ico("search", 20.0, DIM),
            Space::new().width(14),
            ico("more", 20.0, DIM),
            Space::new().width(18),
            btn(47.0, 34.0, 4.0, Some(LINE), t("Inbox", 12.0, TEXT, Medium)),
            Space::new().width(5),
            btn(34.0, 34.0, 4.0, Some(LINE), ico("bookmark", 20.0, TEXT)),
            Space::new().width(1),
        ].align_y(Center)).padding(Padding { top: 3.0, right: 20.0, bottom: 0.0, left: 20.0 }).center_y(75);

        let tab = |label: &'static str, name: &'static str, on: bool| {
            let c = if on { ACCENT } else { DIM };
            column![
                container(row![ico(name, 20.0, c), t(label, 14.0, c, Medium)].spacing(8).align_y(Center)).padding([0, 14]).center_y(41),
                container(Space::new()).width(86.7).height(2).style(bx(on.then_some(ACCENT), None, 0)),
            ].width(86.7)
        };
        let tabs = container(row![tab("Chat", "chat", true), Space::new().width(2), tab("Files", "file", false), Space::new().width(Fill), icon("transfer", 20.0, DIM, 32.0, 32.0)].align_y(Center))
            .padding([0, 18]).height(43);

        let chip = container(row![t(ui(d, &["conversation_tab"]), 12.0, TEXT, Normal), t("✕", 10.0, FAINT, Normal).font(SYMBOL)].spacing(8).align_y(Center))
            .padding([0, 9]).center_y(27).style(bx(Some(ACCENT_DIM), Some(ACCENT), 7));
        let strip = container(row![chip, Space::new().width(Fill), btn(30.0, 30.0, 6.0, Some(LINE), ico("chevron", 14.0, DIM))].align_y(Center))
            .padding(Padding { top: 15.0, right: 14.0, bottom: 9.0, left: 23.0 }).height(54);

        // the "Room details" toggle sits on the edge between the chat log and the right panel
        let toggle = container(container(icon("users", 20.0, ACCENT, 30.0, 32.0)).style(bx(Some(ACCENT_DIM), None, Radius::default().top_left(6).bottom_left(6))))
            .align_right(Fill).padding(padding::top(188));

        column![header, hline(), tabs, hline(), strip, stack![self.chat_log(), toggle].height(Fill), self.composer()].width(Fill).into()
    }

    /// The rows to build: those within 300px of the viewport.
    fn window(&self) -> (usize, usize) {
        let n = self.msgs.len();
        if self.args.no_window {
            return (0, n);
        }
        let (y0, y1) = (self.scroll_y - LOG_PAD - 300.0, self.scroll_y + self.view_h + 300.0);
        (self.tops.partition_point(|t| *t <= y0).saturating_sub(1), self.tops.partition_point(|t| *t < y1).min(n))
    }

    /// The chat log. iced has no virtual list, so only the rows near the viewport are built;
    /// two spacers stand in for the rows above and below (`--no-window` builds all rows).
    fn chat_log(&self) -> El<'_> {
        let n = self.msgs.len();
        let (a, b) = self.window();
        let mut rows = column![Space::new().height(self.tops[a])];
        for i in a..b {
            rows = rows.push(self.message(i));
        }
        rows = rows.push(Space::new().height(self.tops[n] - self.tops[b]));

        let bar = Scrollbar::new().width(6).scroller_width(6).margin(0).spacing(0); // spacing() makes it take layout space
        scrollable(rows.padding(Padding { top: LOG_PAD, right: 24.0, bottom: LOG_PAD, left: 24.0 }))
            .id(log_id())
            .direction(Direction::Vertical(bar))
            .on_scroll(Ev::Scrolled)
            .width(Fill)
            .height(Fill)
            .style(scroll_style)
            .into()
    }

    fn message(&self, i: usize) -> El<'_> {
        let m = &self.msgs[i];
        let who = &self.d.members[m.author];
        let own = who.unique_id == self.d.me.unique_id;
        let shield = || ico("shield", 14.0, DIM).opacity(0.7_f32);
        let time = format!("{:02}:{:02}", m.ts / 3600 % 24, m.ts / 60 % 60);
        let head = row![
            t(format!("{}:", who.name), 14.0, if own { ACCENT } else { TEXT }, Semibold),
            row![t(time, 11.2, FAINT, Normal), shield()].spacing(6).align_y(Center),
        ].spacing(12).height(18).align_y(Center);

        // one link per message is enough for the spike; the dotted underline is drawn solid
        let text: &str = &m.text;
        let (before, link, after) = match text.find("https://") {
            Some(p) => {
                let end = text[p..].find(char::is_whitespace).map_or(text.len(), |e| p + e);
                (&text[..p], &text[p..end], &text[end..])
            }
            None => (text, "", ""),
        };
        let words = rich_text([span(before), span(link).color(ACCENT).underline(true).link(()), span(after)])
            .size(14).line_height(LineHeight::Absolute(23.1.into())).color(TEXT).font(OUTFIT).on_link_click(|()| Ev::Noop);
        let mut body = column![];
        body = body.push(match m.reply_to {
            Some(r) => {
                let quoted = &self.d.members[self.msgs[r].author].name;
                let chip = container(row![
                    container(Space::new()).width(2).height(Fill).style(bx(Some(FAINT), None, 0)),
                    container(row![t("↪", 12.0, DIM, Normal).font(SYMBOL), t(format!("{quoted}:"), 12.0, DIM, Normal)].spacing(3)).padding([0, 6]).center_y(Fill),
                ]).height(19.8).style(bx(Some(PANEL), None, 3));
                El::from(row![chip, words].spacing(6).align_y(Center))
            }
            None => words.into(),
        });
        let base = m.base;
        if let Some(c) = base.and_then(|b| b.link_preview.as_ref()) {
            body = body.push(Space::new().height(12)).push(self.card(c));
        }
        // a grouped row has no avatar and no header: only the text, and the shield at the right edge
        let mut cells = if m.grouped { column![body] } else { column![head, body] }.spacing(6).width(Fill);
        if let Some(b) = base.filter(|b| !b.reactions.is_empty()) {
            let chips = b.reactions.iter().map(|(emoji, count)| {
                container(row![t(emoji, 11.9, TEXT, Normal), t(count.to_string(), 11.9, TEXT, Normal)].spacing(4).align_y(Center))
                    .padding([0, 9]).center_y(28).style(bx(Some(PANEL), Some(LINE), 999)).into()
            });
            cells = cells.push(container(iced::widget::Row::from_iter(chips).spacing(6)).padding(Padding { top: 3.0, right: 0.0, bottom: 3.0, left: 8.0 }));
        }
        let hovered = self.hovered == Some(i);
        let row = if m.grouped {
            container(row![Space::new().width(34), cells, shield()].spacing(12)).padding([3, 2])
        } else {
            let avatar = avatar(&who.avatar.text, colour(&who.avatar.colour), 32.0, 14.0, hex(0x101820), None);
            container(row![container(avatar).width(34), cells].spacing(12)).padding([11, 2])
        };
        let row = row.width(Fill).height(m.height).style(bx(hovered.then_some(RAISED), None, 8));
        // 2px below every row is the collapsed CSS margin
        container(mouse_area(row).on_enter(Ev::Hover(Some(i))).on_exit(Ev::Hover(None))).padding(padding::bottom(2)).into()
    }

    fn card(&self, c: &'static data::Card) -> El<'_> {
        let (red, rest) = c.provider_label.split_at(c.provider_label.find(' ').unwrap_or(0));
        let play = container(t("▶", 16.0, Color::WHITE, Normal).font(SYMBOL)).center(36).style(bx(Some(Color { a: 0.67, ..Color::BLACK }), Some(Color { a: 0.63, ..Color::WHITE }), 18));
        let picture = stack![
            image(self.thumb.clone()).width(202.8).height(114).border_radius(Radius::default().top_left(11).bottom_left(11)),
            container(play).center_x(202.8).center_y(114),
        ];
        let words = column![
            rich_text([span(red).color(hex(0xff4e45)).font(SYMBOL), span(rest)]).size(10.9).line_height(LineHeight::Absolute(18.0.into())).color(DIM).font(OUTFIT).on_link_click(|()| Ev::Noop),
            t(&c.title, 14.6, TEXT, Bold).line_height(LineHeight::Absolute(19.7.into())),
            t(&c.description, 12.2, DIM, Normal).line_height(LineHeight::Absolute(20.1.into())),
            t(&c.site, 10.9, FAINT, Normal).line_height(LineHeight::Absolute(18.0.into())),
        ].spacing(6).padding(12);
        let picture = container(picture).center_y(Fill).style(bx(Some(hex(0x020405)), None, Radius::default().top_left(11).bottom_left(11)));
        container(row![picture, words])
            .width((0.8 * data::TEXT_COLUMN).min(544.0)).height(119.8).padding(1).style(bx(Some(PANEL), Some(LINE), 12)).into()
    }

    // ---- composer: 674 x 55.6 box with 12/18/18 margins ----
    fn composer(&self) -> El<'_> {
        let d = self.d;
        let scope = container(row![t(ui(d, &["composer_scope"]), 13.0, TEXT, Normal), Space::new().width(Fill), ico("chevron", 12.0, TEXT)].align_y(Center))
            .padding([0, 12]).center_y(36).width(121).style(bx(Some(PANEL), Some(LINE), 4));
        let field = text_input(ui(d, &["composer_placeholder"]), &self.draft)
            .id(input_id())
            .on_input(Ev::Draft)
            .on_submit(Ev::Send)
            .font(OUTFIT)
            .size(14)
            .line_height(LineHeight::Absolute(19.6.into()))
            .padding(9)
            .style(|_, _| text_input::Style {
                background: Color::TRANSPARENT.into(),
                border: Border::default(),
                icon: DIM,
                placeholder: FAINT,
                value: TEXT,
                selection: Color { a: 0.35, ..ACCENT },
            });
        // these two are text symbols in the app as well, not SVG icons
        let symbol = |glyph: &'static str| container(t(glyph, 14.0, DIM, Normal).font(SYMBOL)).center_x(36).center_y(36).style(bx(Some(HOVER), Some(LINE), 4));
        let voice_note = container(ico("mic", 20.0, DIM)).center_x(38).center_y(36).style(bx(Some(HOVER), Some(LINE), 4));
        let bar = row![scope, field, icon("attach", 20.0, DIM, 32.0, 36.0), voice_note, symbol("☷"), symbol("▥"), icon("smile", 20.0, DIM, 32.0, 36.0), icon("send", 20.0, ACCENT, 32.0, 36.0)].spacing(4).align_y(Center);
        container(container(bar).padding([0, 9]).center_y(55.6).style(bx(Some(PANEL), Some(LINE), 12)))
            .padding(Padding { top: 12.0, right: 18.0, bottom: 18.0, left: 18.0 }).into()
    }

    // ---- right panel: 279px + 1px border ----
    fn details(&self) -> El<'_> {
        let d = self.d;
        let p = |k: &str| ui(d, &["right_panel", k]);
        let section = |i: usize| t(d.ui_text["right_panel"]["sections"][i].as_str().expect("section heading"), 12.9, TEXT, Bold);
        let inset = |e: El<'static>| container(e).padding(Padding { top: 0.0, right: 22.0, bottom: 0.0, left: 16.0 });
        let hero = svg(self.hero.clone()).width(273).height(110);
        let action = |name: &'static str| btn(75.0, 38.0, 9.0, Some(LINE), ico(name, 20.0, TEXT));

        // members of voice channels first, then the others (member_notes.right_panel_order)
        let mut people = column![];
        for m in d.members.iter().filter(|m| self.channel_of(m) != 0).chain(d.members.iter().filter(|m| self.channel_of(m) == 0)) {
            let state = d.member_notes["right_panel_state_text"][&m.voice].as_str().expect("state text for every voice state");
            people = people.push(container(row![
                avatar(&m.avatar.text, colour(&m.avatar.colour), 34.0, 11.0, hex(0x091016), Some(LINE)),
                column![t(&m.name, 14.0, TEXT, Semibold), t(state, 11.2, FAINT, Normal)].spacing(4),
                Space::new().width(Fill),
                ico(if m.voice == "muted" { "micOff" } else { "mic" }, 20.0, FAINT),
            ].spacing(10).align_y(Center)).center_y(51));
        }

        let panel = column![
            inset(row![t(p("heading"), 13.3, TEXT, Semibold), Space::new().width(Fill), ico("close", 20.0, DIM), Space::new().width(8)].align_y(Center).height(57).into()),
            inset(hline()),
            row![Space::new().width(1), hero],
            Space::new().height(20),
            inset(column![
                t(p("room_name"), 21.7, TEXT, Bold), // letter spacing -0.5px is not available
                Space::new().height(8),
                t(p("room_topic"), 12.3, DIM, Normal).line_height(LineHeight::Absolute(18.5.into())),
                Space::new().height(16),
                row![action("chat"), action("file"), action("pin")].spacing(8),
                Space::new().height(20),
                hline(),
                Space::new().height(19),
                section(0),
                Space::new().height(29),
                section(1),
                Space::new().height(12),
                people,
                Space::new().height(20),
                hline(),
            ].into()),
        ];
        container(panel).width(279).height(Fill).style(bx(Some(RAISED), None, 0)).into()
    }
}

fn main() -> iced::Result {
    let mut args = Args { messages: 30, ..Default::default() };
    let mut argv = std::env::args().skip(1);
    while let Some(a) = argv.next() {
        match a.as_str() {
            "--messages" => args.messages = argv.next().and_then(|n| n.parse().ok()).expect("--messages needs a number"),
            "--screenshot" => args.screenshot = Some(argv.next().expect("--screenshot needs a path").into()),
            "--no-window" => args.no_window = true,
            "--timing" => args.timing = true,
            "--voice" => args.voice = true,
            "--speaking" => args.speaking = true,
            "--force-motion" => args.force_motion = true,
            "--delay" => args.delay_ms = argv.next().and_then(|n| n.parse().ok()),
            "--scale" => args.scale = argv.next().and_then(|n| n.parse().ok()),
            other => panic!("unknown argument {other}"),
        }
    }
    let scale = args.scale.unwrap_or(1.0);
    iced::application(move || App::boot(args.clone()), App::update, App::view)
        .scale_factor(move |_| scale)
        .title("noXa iced spike")
        .subscription(App::subscription)
        .font(include_bytes!("../fonts/Outfit-Variable.ttf").as_slice())
        .font(include_bytes!("../fonts/JetBrainsMono-Variable.ttf").as_slice())
        .default_font(OUTFIT)
        .style(|_, _| iced::theme::Style { background_color: BG, text_color: TEXT })
        .window(window::Settings {
            size: Size::new(1280.0, 800.0),
            decorations: false,
            // without these two an undecorated window on Windows has no shadow and square corners
            #[cfg(target_os = "windows")]
            platform_specific: window::settings::PlatformSpecific {
                undecorated_shadow: true,
                corner_preference: window::settings::platform::CornerPreference::Round,
                ..Default::default()
            },
            ..Default::default()
        })
        .run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::keyboard::key::Named;
    use iced_test::Simulator;

    fn ui(app: &App) -> Simulator<'_, Ev> {
        Simulator::with_size(iced_test::core::Settings::default(), Size::new(1280.0, 800.0), app.view())
    }

    /// Runs one round of headless input and feeds the messages back into the app.
    fn round(app: &mut App, act: impl FnOnce(&mut Simulator<'_, Ev>)) -> Vec<Ev> {
        let mut sim = ui(app);
        act(&mut sim);
        let evs: Vec<Ev> = sim.into_messages().collect();
        for ev in evs.clone() {
            let _ = app.update(ev);
        }
        evs
    }

    // task (c): typing shows the text, Enter appends a message by Daniel at the end and clears the composer
    #[test]
    fn typing_and_enter_send_a_message() {
        let mut app = App::new(Args { messages: 30, ..Default::default() });
        for ch in ["h", "i", "!"] {
            // the simulator forgets focus between rounds, so click the field every time
            round(&mut app, |sim| {
                sim.click(input_id()).expect("composer field");
                sim.typewrite(ch);
            });
        }
        assert_eq!(app.draft, "hi!");
        assert!(ui(&app).find("hi!").is_ok(), "the typed text is on screen");
        round(&mut app, |sim| {
            sim.click(input_id()).expect("composer field");
            sim.tap_key(Named::Enter);
        });
        let last = app.msgs.last().expect("messages");
        assert_eq!((app.msgs.len(), &*last.text, app.d.members[last.author].name.as_str()), (31, "hi!", "Daniel"));
        assert_eq!(app.draft, "");
        // the scroll offset is at the new end: content height minus viewport height
        assert_eq!(app.scroll_y, app.tops[31] + 2.0 * LOG_PAD - app.view_h);
    }

    // task (d): the row under the pointer gets the hover state and loses it when the pointer leaves
    #[test]
    fn hover_follows_the_pointer() {
        let mut app = App::new(Args { messages: 10_000, ..Default::default() });
        app.scroll_y = 0.0; // a fresh simulator shows the top of the log
        // chat log starts at y 218, 18px padding, rows repeat every 71px; then leave to the sidebar.
        // Both moves go to one simulator: a new one would not remember that the pointer was inside.
        let evs = round(&mut app, |sim| {
            for (x, y) in [(640.0, 218.0 + 18.0 + 71.0 + 30.0), (100.0, 300.0)] {
                sim.point_at((x, y));
                sim.simulate([iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: (x, y).into() })]);
            }
        });
        let hovers: Vec<_> = evs.iter().filter_map(|e| if let Ev::Hover(h) = e { Some(*h) } else { None }).collect();
        assert_eq!(hovers, [Some(1), None]);
        assert_eq!(app.hovered, None);
    }

    // item 11: the easing is CSS ease-in-out, and the filter maths matches CSS brightness() saturate()
    #[test]
    fn speaking_animation_maths() {
        // cubic-bezier(0.42, 0, 0.58, 1): fixed points and the known value at x = 0.25 (0.1292)
        for (x, y) in [(0.0, 0.0), (0.5, 0.5), (1.0, 1.0), (0.25, 0.1292), (0.75, 0.8708)] {
            assert!((css_ease_in_out(x) - y).abs() < 0.001, "{x}: {}", css_ease_in_out(x));
        }
        // grey stays grey under saturate, brightness scales it
        let g = css_filter(Color::from_rgb(0.5, 0.5, 0.5), 1.2, 1.1);
        assert!((g.r - 0.6).abs() < 1e-5 && (g.g - 0.6).abs() < 1e-5 && (g.b - 0.6).abs() < 1e-5);
        let mut app = App::new(Args { messages: 30, ..Default::default() });
        assert!(!app.speaking.value());
        let _ = app.update(Ev::ToggleSpeaking);
        assert!(app.speaking.value());
    }

    // task (b): only the rows near the viewport are built, wherever the log is scrolled to
    #[test]
    fn window_covers_the_viewport() {
        let mut app = App::new(Args { messages: 10_000, ..Default::default() });
        for y in [0.0, 1234.5, 350_000.0, app.scroll_y] {
            app.scroll_y = y;
            let (a, b) = app.window();
            assert!(app.tops[a] <= (y - LOG_PAD).max(0.0) && app.tops[b] >= (y + app.view_h - LOG_PAD).min(app.tops[10_000]), "{y}: {a}..{b}");
            assert!(b - a < 40, "{y}: {} rows built", b - a);
        }
    }
}
