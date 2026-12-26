//! Scripted checks. Input is synthetic (`Window::dispatch_event`); the real mouse, keyboard
//! and clipboard are never used.
use crate::layout::{Fonts, Images};
use crate::log::Log;
use crate::log::Pos;
use crate::{rich, save, LogState, Main, Probe, RICH_AT};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Does a paragraph drawn from our fragments match the same paragraph drawn by one Slint
/// `Text`? Both halves of the window are compared pixel by pixel.
pub fn probe(images: Images, words: bool) {
    let ui = Probe::new().expect("probe window");
    let text = "The quick brown fox jumps over the lazy dog, AVATAR To. Wolf, fi fl ffi; 12:34 and (brackets) wrap over three or four lines of plain text here.";
    let w = 300.0;
    ui.set_text(text.into());
    ui.set_wrap_w(w);
    let weak = ui.as_weak();
    // The scale factor is only known once the window is on screen.
    slint::Timer::single_shot(Duration::from_millis(200), move || {
        let ui = weak.unwrap();
        let mut fonts = Fonts::new(ui.window().scale_factor(), images);
        if std::env::var_os("NOXA_FONT_DEBUG").is_some() {
            fonts.debug_fallback("\u{21aa} Daniel \u{22ef} \u{25be} \u{25b6} \u{2715} \u{1f600}");
        }
        let (frags, h) = fonts.probe(text, w, words);
        println!("probe: {} fragments, layout height {h}", frags.len());
        ui.set_frags(ModelRc::new(VecModel::from(frags)));
    });
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(500), move || {
        let ui = weak.unwrap();
        let shot = ui.window().take_snapshot().expect("snapshot");
        let sf = ui.window().scale_factor();
        let (pw, px, stride) = ((w * sf) as i32, shot.as_slice(), shot.width() as i32);
        let (ax, bx) = ((20.0 * sf) as i32, ((40.0 + w) * sf) as i32);
        let at = |x: i32, y: i32| if x < 0 || y < 0 || x >= stride || y >= shot.height() as i32 { 0 } else { px[(y * stride + x) as usize].r as i32 };
        // Count differing pixels for small shifts of our half, to tell an offset from a real mismatch.
        let mut best = (usize::MAX, 0, 0, 0);
        let (mut ink, mut exact, mut worst) = (0, 0, 0);
        for (dx, dy) in (-2..=2).flat_map(|dy| (-2..=2).map(move |dx| (dx, dy))) {
            let (mut differ, mut big) = (0, 0);
            for y in 0..shot.height() as i32 {
                for x in 0..pw {
                    let d = (at(ax + x, y) - at(bx + x + dx, y + dy)).abs();
                    differ += (d > 0) as usize;
                    big = big.max(d);
                    if (dx, dy) == (0, 0) {
                        ink += (at(ax + x, y) > 40) as usize;
                    }
                }
            }
            if (dx, dy) == (0, 0) {
                (exact, worst) = (differ, big);
            }
            if differ < best.0 {
                best = (differ, dx, dy, big);
            }
        }
        println!("probe: scale {sf}, one fragment per {}: {ink} text pixels, {exact} pixels differ (largest channel difference {worst}/255); best match at shift ({}, {}) with {} pixels differing (largest {})", if words { "word" } else { "line" }, best.1, best.2, best.0, best.3);
        save(ui.window(), if words { "probe-words.png" } else { "probe.png" });
        slint::quit_event_loop().unwrap();
    });
    ui.run().expect("run");
}

fn cpu_ms() -> f64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(process: isize, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: four valid FILETIME-sized out pointers and the pseudo handle of this process.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    (k + u) as f64 / 10_000.0
}

fn find(log: &Log, msg: usize, needle: &str) -> (usize, usize) {
    let units = rich::units(&log.msgs[msg]);
    units.iter().enumerate().find_map(|(u, unit)| unit.text().find(needle).map(|b| (u, b))).unwrap_or_else(|| panic!("{needle} not in message {msg}"))
}

const R0: &str = "Plan for tonight: bold text, italic text, both, struck out, inline code, a link https://example.org/raids/second-boss?tab=loot and @Daniel mentioned, custom emoji :noxa: next to Unicode 😀 👍🏽 🎉, and a hidden spoiler near the end of a paragraph that is long enough to wrap over several lines.";
const R1: &str = "The config that fixed it:\n[voice]\ncodec = \"opus\"\nbitrate = 64000   # was 32000\nRestart the client after saving.";
const R2_PART: &str = "Need before greed, and one item per boss.\nThat was the rule last week too.\nAgreed, and no ex";

#[derive(Default)]
struct Notes {
    step: usize,
    fails: usize,
    scroll: f64,
    row: usize,
    sel: Option<(Pos, Pos)>,
}

pub fn demo(ui: &Main, log: Rc<RefCell<Log>>, copied: Rc<RefCell<String>>, timer: Rc<slint::Timer>) {
    ui.window().set_size(slint::LogicalSize::new(710.0, 760.0));
    let weak = ui.as_weak();
    let mut n = Notes::default();
    let stop = timer.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(120), move || {
        if !log.borrow().all_measured() || log.borrow().vh < 700.0 {
            return;
        }
        let ui = weak.unwrap();
        let w = ui.window();
        let state = ui.global::<LogState>();
        let at = |p: (f32, f32)| LogicalPosition::new(p.0, p.1);
        let mv = |p| w.dispatch_event(WindowEvent::PointerMoved { position: at(p) });
        let down = |p| w.dispatch_event(WindowEvent::PointerPressed { position: at(p), button: PointerEventButton::Left });
        let up = |p| w.dispatch_event(WindowEvent::PointerReleased { position: at(p), button: PointerEventButton::Left });
        let click = |p, times: usize| {
            mv(p);
            for _ in 0..times {
                down(p);
                up(p);
            }
        };
        let key = |text: slint::SharedString, press: bool| {
            w.dispatch_event(if press { WindowEvent::KeyPressed { text } } else { WindowEvent::KeyReleased { text } })
        };
        // Middle of the word `needle` in message `msg`, in window coordinates.
        let word = |msg: usize, needle: &str| {
            let l = log.borrow();
            let (u, b) = find(&l, msg, needle);
            l.point_of(msg, u, b + 2).unwrap_or_else(|| panic!("message {msg} is not on screen"))
        };
        let mut check = |name: &str, ok: bool, detail: String| {
            println!("{} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
            n.fails += !ok as usize;
        };
        let count = log.borrow().msgs.len();
        // The last showcase cycle with eight rows after it.
        let i = (0..count.saturating_sub(8)).rev().find(|i| i % 30 == RICH_AT).expect("a showcase message");
        let (vw, vh) = (log.borrow().vw, log.borrow().vh);
        n.step += 1;
        match n.step {
            1 => log.borrow_mut().goto(i),
            2 => {
                save(w, "inline-styles.png");
                let lines = log.borrow().lines_of(i, 2);
                let even = lines.iter().all(|(_, h)| (h - 23.1).abs() < 0.01) && lines.windows(2).all(|p| (p[1].0 - p[0].0 - 23.1).abs() < 0.01);
                check("1 line rhythm", even && lines.len() >= 4, format!("{} lines, tops {:?}", lines.len(), lines.iter().map(|l| l.0).collect::<Vec<_>>()));
                let row = state.get_rows().iter().find(|r| r.id == i as i32).unwrap();
                check("1 fragments", row.frags.row_count() > 15, format!("{} text fragments, {} backgrounds, {} overlays, {} pictures in the showcase row", row.frags.row_count(), row.under.row_count(), row.over.row_count(), row.pics.row_count()));
            }
            3 => {
                let p0 = log.borrow().point_of(i, 0, 1).unwrap();
                let p1 = word(i + 2, "exceptions");
                                mv(p0);
                down(p0);
                mv(((p0.0 + p1.0) / 2.0, (p0.1 + p1.1) / 2.0));
                mv(p1);
            }
            4 => {
                save(w, "selection-across-messages.png");
                let l = log.borrow();
                let head = |k: usize| format!("{}: {}", l.msgs[k].author, l.msgs[k].time);
                let want = format!("{}\n{R0}\n{}\n{R1}\n{}\n{R2_PART}", &head(i)[1..], head(i + 1), head(i + 2));
                let got = l.copy_text();
                check("3 drag across three messages", got == want, format!("{} bytes copied, {} highlight rectangles\n--- copied text ---\n{got}\n---", got.len(), l.sel_rect_count()));
                n.scroll = l.scroll;
            }
            5 => mv((300.0, -45.0)), // pointer above the log, button still down
            8 => {
                let l = log.borrow();
                let focus = l.sel.unwrap().1;
                check("3 auto-scroll up while dragging", l.scroll < n.scroll - 100.0 && focus.msg < i, format!("scrolled {:.0}px up in 360ms, selection focus moved to message {}", n.scroll - l.scroll, focus.msg + 1));
                n.scroll = l.scroll;
                drop(l);
                mv((300.0, vh + 45.0));
            }
            11 => {
                let scroll = log.borrow().scroll;
                check("3 auto-scroll down while dragging", scroll > n.scroll + 100.0, format!("scrolled {:.0}px down in 360ms", scroll - n.scroll));
                let p = word(i + 2, "exceptions");
                mv(p);
                up(p);
                n.sel = log.borrow().sel;
            }
            12 => {
                log.borrow_mut().scroll_to(0.0);
                let l = log.borrow();
                let gone = !l.visible_rows().contains(&i);
                check("3 selection kept while its rows are recycled", l.sel == n.sel && (count < 100 || (gone && l.sel_rect_count() == 0)), format!("rows on screen {:?}, selection still {:?}", l.visible_rows(), l.sel.map(|s| (s.0.msg + 1, s.1.msg + 1))));
            }
            13 => {
                log.borrow_mut().goto(i);
                let l = log.borrow();
                check("3 highlight back after scrolling back", l.sel == n.sel && l.sel_rect_count() > 3, format!("{} highlight rectangles", l.sel_rect_count()));
            }
            14 => save(w, "selection-after-recycle.png"),
            15 => {
                click(word(i, "italic"), 2);
                check("3 double-click selects a word", log.borrow().copy_text() == "italic", format!("{:?}", log.borrow().copy_text()));
            }
            16 => log.borrow_mut().goto(i + 13),
            20 => {
                // Message 28 of the cycle has two lines in one paragraph.
                click(word(i + 13, "greed"), 3);
                check("3 triple-click selects a paragraph line", log.borrow().copy_text() == "Need before greed, and one item per boss.", format!("{:?}", log.borrow().copy_text()));
            }
            21 => {
                let t = Instant::now();
                key(Key::Control.into(), true);
                key("a".into(), true);
                key("a".into(), false);
                key("c".into(), true);
                key("c".into(), false);
                key(Key::Control.into(), false);
                let (l, text) = (log.borrow(), copied.borrow());
                let all = l.sel.is_some_and(|(a, f)| a.msg == 0 && a.byte == 0 && f.msg == count - 1);
                let first = format!("{}: {}", l.msgs[0].author, l.msgs[0].time);
                check("3 Ctrl+A then Ctrl+C", all && text.starts_with(&first) && text.ends_with(&l.msgs[count - 1].text), format!("{} messages, {} bytes, {} lines, {:.1}ms for both keys; first line {:?}", count, text.len(), text.lines().count(), t.elapsed().as_secs_f64() * 1000.0, text.lines().next().unwrap_or("")));
                drop((l, text));
                key(Key::Escape.into(), true);
                key(Key::Escape.into(), false);
                check("3 Escape clears", log.borrow().sel.is_none(), String::new());
            }
            22 => log.borrow_mut().goto(i),
            23 => {
                let link = word(i, "https://");
                mv(link);
                let over_link = state.get_cursor();
                click(link, 1);
                click(word(i, "@Daniel"), 1);
                mv(word(i, "Plan"));
                let over_text = state.get_cursor();
                mv((30.0, link.1));
                let l = log.borrow();
                check("1 link and mention", over_link == 1 && over_text == 2 && state.get_cursor() == 0 && l.events == ["link https://example.org/raids/second-boss?tab=loot", "mention Daniel"], format!("cursor over link {over_link} (1 = pointer), over text {over_text} (2 = text), over avatar {}; events {:?}", state.get_cursor(), l.events));
            }
            24 => {
                let h = state.get_rows().iter().find(|r| r.id == i as i32).unwrap().h;
                click(word(i, "hidden"), 1);
                let l = log.borrow();
                let h2 = state.get_rows().iter().find(|r| r.id == i as i32).unwrap().h;
                check("1 spoiler opens on click", l.msgs[i].revealed && l.events.last().is_some_and(|e| e == "spoiler") && h == h2, format!("row height {h} before, {h2} after"));
            }
            25 => save(w, "spoiler-open.png"),
            26 if count >= 1000 => log.borrow_mut().goto(count / 2),
            27 if count >= 1000 => {
                let mut l = log.borrow_mut();
                let j = l.first_visible() + 1;
                let (y0, s0) = (l.row_top(j) - l.scroll, l.scroll);
                let card = crate::rich::Card { provider: "▶ YouTube".into(), title: "Added later".into(), author: "Preview arrived".into(), site: "youtube.com".into() };
                l.edit(j - 5, |m| m.card = Some(card.clone()));
                let (y1, s1) = (l.row_top(j) - l.scroll, l.scroll);
                l.edit(j + 40, |m| m.card = Some(card));
                check("4 row above grows, view stays", (y1 - y0).abs() < 0.01 && (s1 - s0 - 135.8).abs() < 0.01 && l.scroll == s1, format!("message {} got a link card (+{:.1}px): row {} stayed at y {y0:.2} -> {y1:.2}; a row below changed the scroll position by {}", j - 4, s1 - s0, j + 1, l.scroll - s1));
                n.row = j;
            }
            28 => {
                let (ty, th) = (state.get_thumb_y(), state.get_thumb_h());
                let (x, target) = (vw - 3.0, vh / 2.0);
                mv((x, ty + th / 2.0));
                down((x, ty + th / 2.0));
                mv((x, target));
                up((x, target));
                let l = log.borrow();
                let want = ((target - th / 2.0) / (vh - th)) as f64 * l.max_scroll();
                check("4 scrollbar drag", (l.scroll - want).abs() < 2.0 && !state.get_at_bottom(), format!("thumb dragged to the middle: scroll {:.0} of {:.0} (expected {want:.0}), thumb {th}px", l.scroll, l.max_scroll()));
            }
            29 => {
                click((vw / 2.0, vh - 31.0), 1);
                let l = log.borrow();
                check("4 jump to bottom", l.scroll == l.max_scroll() && state.get_at_bottom() && l.visible_rows().end == count, format!("scroll {:.0} = max, last row {} on screen", l.scroll, l.visible_rows().end));
            }
            30 => {
                let mut l = log.borrow_mut();
                let t = Instant::now();
                let worst = l.verify_heights();
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                let thumb = (vh as f64 * vh as f64 / l.content_h()).max(24.0);
                check("4 thumb from exact heights", worst == 0.0 && (state.get_thumb_h() as f64 - thumb).abs() < 0.01, format!("fresh layout of all {count} rows took {ms:.0}ms ({:.1} microseconds per row); largest difference to the stored heights {worst}px; content {:.1}px, view {vh}px, thumb {:.1}px", ms * 1000.0 / count as f64, l.content_h(), state.get_thumb_h()));
            }
            31 if count >= 1000 => {
                log.borrow_mut().goto(count / 2 + 7);
                n.row = log.borrow().first_visible();
                w.set_size(slint::LogicalSize::new(560.0, 760.0));
            }
            // The guard at the top waits here until every row is measured at the new width.
            33 if count >= 1000 => {
                let l = log.borrow();
                check("4 window made narrower", l.first_visible() == n.row && l.vw == 560.0, format!("first visible row {} before and {} after re-wrapping all rows at 560px", n.row + 1, l.first_visible() + 1));
            }
            34 => save(w, "narrow.png"),
            35 => {
                println!("demo finished, {} failed", n.fails);
                stop.stop();
                slint::quit_event_loop().unwrap();
            }
            _ => {}
        }
    });
}

/// Wheel scrolling: 120 steps of 80px up and 120 down, one per 16ms timer tick (the method of
/// the first spike), plus the CPU time of the process while it runs.
pub fn bench(ui: &Main, log: Rc<RefCell<Log>>, timer: Rc<slint::Timer>) {
    let weak = ui.as_weak();
    let stop = timer.clone();
    let (mut step, mut last, mut gaps) = (0usize, Instant::now(), Vec::<f64>::new());
    let (mut cpu0, mut t0, mut layouts0, mut scroll0) = (0.0, Instant::now(), 0, 0.0);
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        if !log.borrow().all_measured() {
            return;
        }
        let ui = weak.unwrap();
        if step == 0 {
            (cpu0, t0, layouts0, scroll0) = (cpu_ms(), Instant::now(), log.borrow().layouts, log.borrow().scroll);
        } else {
            gaps.push(last.elapsed().as_secs_f64() * 1000.0);
        }
        last = Instant::now();
        if step == 240 {
            let (wall, cpu) = (t0.elapsed().as_secs_f64() * 1000.0, cpu_ms() - cpu0);
            gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let l = log.borrow();
            println!("bench: {} messages, 240 wheel steps of 80px; back at start: {}", l.msgs.len(), l.scroll == scroll0);
            println!("bench: gap between steps median {:.1}ms, p95 {:.1}ms, max {:.1}ms", gaps[gaps.len() / 2], gaps[gaps.len() * 95 / 100], gaps[gaps.len() - 1]);
            println!("bench: CPU {cpu:.0}ms in {wall:.0}ms = {:.1}% of one core; {} row layouts", cpu / wall * 100.0, l.layouts - layouts0);
            drop(l);
            // Jumps that replace every row on screen (what a scrollbar drag does): Rust side only.
            let mut l = log.borrow_mut();
            let max = l.max_scroll();
            let mut jumps: Vec<f64> = (1..=50)
                .map(|k| {
                    let t = Instant::now();
                    l.scroll_to(max * ((k * 37) % 50) as f64 / 50.0);
                    t.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            jumps.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!("bench: 50 jumps to far-away places: layout and row model update median {:.2}ms, max {:.2}ms", jumps[25], jumps[49]);
            stop.stop();
            slint::quit_event_loop().unwrap();
            return;
        }
        let delta_y = if step < 120 { 80.0 } else { -80.0 };
        ui.window().dispatch_event(WindowEvent::PointerScrolled { position: LogicalPosition::new(300.0, 300.0), delta_x: 0.0, delta_y });
        step += 1;
    });
}
