// noXa UI spike: a full chat log in Slint 1.19 (inline styles, blocks, selection across
// messages, 10,000 rows). See REPORT.md.

mod check;
mod layout;
mod log;
mod rich;

slint::include_modules!();

use layout::{Fonts, Images};
use log::Log;
use rich::{Card, Msg};
use serde_json::Value;
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

/// Showcase messages. They replace base messages 15 to 22 of every 30-message cycle, because
/// chat-data.json has no styled text. Fields: text, reply-to author, image name.
pub const RICH: [(&str, Option<&str>, Option<&str>); 8] = [
    ("Plan for tonight: **bold text**, *italic text*, ***both***, ~~struck out~~, `inline code`, a link https://example.org/raids/second-boss?tab=loot and @Daniel mentioned, custom emoji :noxa: next to Unicode 😀 👍🏽 🎉, and a ||hidden spoiler|| near the end of a paragraph that is long enough to wrap over several lines.", None, None),
    ("The config that fixed it:\n```\n[voice]\ncodec = \"opus\"\nbitrate = 64000   # was 32000\n```\nRestart the client after saving.", None, None),
    ("> Need before greed, and one item per boss.\n> That was the rule last week too.\nAgreed, and **no** exceptions for @Joshi 😀", None, None),
    ("Screenshot of the wipe at 2%:", None, Some("wipe.png")),
    ("Yes, see `loot.toml` and https://wiki.example.org/loot for the details. ~~Greed first~~ **Need first**, as written there.", Some("Daniel"), None),
    ("Grüße aus Ærøskøbing! 日本語のテキスト and عربى mixed in. Links: https://a.example/x, https://b.example/a-very-long-path/that-should-wrap/when-the-line-ends/because-overflow-wrap-anywhere/is-set?q=1 and @Mia @Bene.", None, None),
    ("🎉🎉🎉 :noxa: :noxa: GG everyone 👍🏽 👨‍👩‍👧‍👦 🏳️‍🌈 ❤️", None, None),
    ("Boss tactic: ||stand behind the left pillar at 30%|| or run `/roll 100` and *hope*.", None, None),
];
pub const RICH_AT: usize = 14; // index of the first showcase message inside a cycle

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn build_messages(data: &Value, n: usize, showcase: bool) -> Vec<Msg> {
    let me = s(&data["self"]["unique_id"]);
    let base = data["messages"].as_array().expect("messages");
    let member = |id: &str| data["members"].as_array().unwrap().iter().find(|m| s(&m["unique_id"]) == id).expect("member");
    (0..n)
        .map(|i| {
            let (b, cycle) = (&base[i % base.len()], i / base.len());
            let a = member(s(&b["author"]));
            let sent = s(&b["sent_at"]);
            let hour: usize = sent[11..13].parse().expect("hour");
            let lp = &b["link_preview"];
            let mut m = Msg {
                author: s(&a["name"]).into(),
                own: s(&b["author"]) == me,
                letter: s(&a["avatar"]["text"]).into(),
                colour: u32::from_str_radix(&s(&a["avatar"]["colour"])[1..], 16).expect("colour"),
                time: format!("{:02}:{}", (hour + cycle) % 24, &sent[14..16]),
                text: s(&b["text"]).into(),
                reply: b["reply_to_id"].as_u64().map(|id| s(&member(s(&base[(id as usize - 1) % base.len()]["author"]))["name"]).into()),
                image: None,
                card: lp.is_object().then(|| Card {
                    provider: s(&lp["provider_label"]).into(),
                    title: s(&lp["title"]).into(),
                    author: s(&lp["description"]).into(),
                    site: s(&lp["site"]).into(),
                }),
                reactions: b["reactions"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0) as u32)).collect()).unwrap_or_default(),
                revealed: false,
            };
            if let Some((text, reply, image)) = (i % base.len()).checked_sub(RICH_AT).and_then(|k| RICH.get(k)).filter(|_| showcase) {
                m.text = (*text).into();
                m.reply = reply.map(Into::into);
                m.image = image.map(Into::into);
            }
            m
        })
        .collect()
}

pub fn save(window: &slint::Window, file: &str) {
    let shot = window.take_snapshot().expect("snapshot");
    image::save_buffer(file, shot.as_bytes(), shot.width(), shot.height(), image::ColorType::Rgba8).expect("save png");
    println!("saved {file} {}x{}", shot.width(), shot.height());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let flag = |name: &str| args.iter().any(|a| a == name);
    let n: usize = arg("--messages").map(|v| v.parse().expect("--messages N")).unwrap_or(30);

    let mut dir = PathBuf::from("../reference");
    if !dir.join("chat-data.json").exists() {
        dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../reference"));
    }
    let data: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("chat-data.json")).expect("chat-data.json")).expect("json");
    let picture = |file: &str| Image::load_from_path(&dir.join(file)).unwrap_or_else(|_| panic!("{file}"));
    let images = Images { emoji: picture("icons/logo.png"), attach: picture("link-thumb.jpg"), thumb: picture("link-thumb.jpg") };

    if flag("--probe") || flag("--probe-words") {
        return check::probe(images, flag("--probe-words"));
    }

    let ui = Main::new().expect("window");
    let state = ui.global::<LogState>();
    let mut dot = SharedPixelBuffer::<Rgba8Pixel>::new(2, 1);
    dot.make_mut_bytes()[..4].fill(255);
    state.set_dot(Image::from_rgba8(dot));

    let fonts = Fonts::new(ui.window().scale_factor(), images);
    let log = Rc::new(RefCell::new(Log::new(build_messages(&data, n, !flag("--plain")), fonts, ui.as_weak())));
    // The scripted checks must not touch the user's clipboard.
    let real_clipboard = !flag("--demo");
    let copied = Rc::new(RefCell::new(String::new()));

    // Runs only while a drag selection is in progress.
    let auto = Rc::new(slint::Timer::default());
    state.on_pointer({
        let (log, auto) = (log.clone(), auto.clone());
        move |kind, x, y, shift| {
            log.borrow_mut().pointer(kind, x, y, shift);
            let dragging = log.borrow().dragging;
            if dragging && !auto.running() {
                let log = log.clone();
                auto.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || log.borrow_mut().autoscroll());
            } else if !dragging {
                auto.stop();
            }
        }
    });
    state.on_wheel({
        let log = log.clone();
        move |dy| log.borrow_mut().wheel(dy)
    });
    state.on_key({
        let (log, ui, copied) = (log.clone(), ui.as_weak(), copied.clone());
        move |text, ctrl, _shift| {
            let (handled, copy) = log.borrow_mut().key(&text, ctrl);
            if let Some(text) = copy {
                if real_clipboard {
                    ui.unwrap().invoke_copy_to_clipboard(text.as_str().into());
                }
                *copied.borrow_mut() = text;
            }
            handled
        }
    });
    // Heights of rows never shown are measured in the background, newest first, 6ms per tick.
    let measure = Rc::new(slint::Timer::default());
    let start_measure = {
        let (log, measure) = (log.clone(), measure.clone());
        move || {
            let (log, stop) = (log.clone(), measure.clone());
            measure.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
                if !log.borrow_mut().measure_some(Duration::from_millis(6)) {
                    stop.stop();
                }
            });
        }
    };
    state.on_resized({
        let log = log.clone();
        let start_measure = start_measure.clone();
        move |w, h| {
            if w >= 200.0 && h > 0.0 {
                log.borrow_mut().resized(w, h);
                if !log.borrow().all_measured() {
                    start_measure();
                }
            }
        }
    });
    state.on_thumb_dragged({
        let log = log.clone();
        move |y| log.borrow_mut().thumb_dragged(y)
    });
    state.on_jump_bottom({
        let log = log.clone();
        move || log.borrow_mut().scroll_to(f64::MAX)
    });

    // --size WxH: logical window size (the log fills the window).
    if let Some((w, h)) = arg("--size").as_deref().and_then(|v| v.split_once('x')) {
        ui.window().set_size(slint::LogicalSize::new(w.parse().expect("width"), h.parse().expect("height")));
    }
    let goto: Option<usize> = arg("--goto").map(|v| v.parse().expect("--goto ID"));
    let extra = Rc::new(slint::Timer::default());
    if flag("--demo") {
        check::demo(&ui, log.clone(), copied, extra.clone());
    } else if flag("--bench") {
        check::bench(&ui, log.clone(), extra.clone());
    } else if flag("--clip-check") {
        // The one check that writes the real clipboard: select all, copy, quit.
        let (ui_weak, log) = (ui.as_weak(), log.clone());
        extra.start(slint::TimerMode::SingleShot, Duration::from_millis(1500), move || {
            log.borrow_mut().select_all();
            let text = log.borrow().copy_text();
            println!("clip-check: {} bytes, {} lines sent to the clipboard", text.len(), text.lines().count());
            ui_weak.unwrap().invoke_copy_to_clipboard(text.into());
            slint::Timer::single_shot(Duration::from_millis(300), || slint::quit_event_loop().unwrap());
        });
    } else if goto.is_some() || arg("--screenshot").is_some() {
        let (ui_weak, log, shot) = (ui.as_weak(), log.clone(), arg("--screenshot"));
        extra.start(slint::TimerMode::SingleShot, Duration::from_millis(1500), move || {
            if let Some(id) = goto {
                log.borrow_mut().goto(id - 1);
            }
            if let Some(file) = shot.clone() {
                let ui = ui_weak.unwrap();
                let (l, state) = (log.borrow(), ui.global::<LogState>());
                println!("state: {} messages, all measured {}, content {:.1}px, view {}x{}, thumb {:.1}px at {:.1}px", l.msgs.len(), l.all_measured(), l.content_h(), l.vw, l.vh, state.get_thumb_h(), state.get_thumb_y());
                drop(l);
                slint::Timer::single_shot(Duration::from_millis(300), move || {
                    save(ui.window(), &file);
                    slint::quit_event_loop().unwrap();
                });
            }
        });
    }
    ui.run().expect("run");
}
