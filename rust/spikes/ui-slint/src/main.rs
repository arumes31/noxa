// noXa UI spike in Slint: the reference chat screen, built from ../reference/chat-data.json.
//
//   ui-slint [--messages N] [--voice] [--screenshot FILE] [--demo] [--demo-window] [--bench]
//
// --voice       the "connected to voice" state of chat-voice-1280x800.png (voice_state in the data)
// --screenshot  save the window as PNG after it has settled, then quit
// --demo        scripted self-check with synthetic input: hover, text selection, typing + Enter,
//               scrollbar drag. Saves demo-*.png and quits.
// --demo-window  the same for the window buttons in the top bar (maximises the window for a moment)
// --speak       start with the speaking animation on (key S toggles it); --reduce-motion forces the still form,
//               --force-motion animates even when Windows has animations switched off
// --speak-shots key S, then pictures of the animation at different phases
// --bench       send mouse wheel events for a few seconds and print frame time numbers
use serde_json::Value;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{Color, ComponentHandle, Image, LogicalPosition, Model, ModelRc, StyledText, VecModel};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

slint::include_modules!();

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn colour(hex: &str) -> Color {
    let n = u32::from_str_radix(hex.trim_start_matches('#'), 16).expect("colour");
    Color::from_rgb_u8((n >> 16) as u8, (n >> 8) as u8, n as u8)
}

/// CSS `filter: brightness(b) saturate(s)` applied to one colour (speaking-avatar.css).
fn css_filter(c: Color, b: f32, s: f32) -> Color {
    let [r, g, bl] = [c.red(), c.green(), c.blue()].map(|v| (v as f32 * b).min(255.0));
    let grey = 0.213 * r + 0.715 * g + 0.072 * bl;
    let sat = |v: f32| (grey + (v - grey) * s).clamp(0.0, 255.0) as u8;
    Color::from_rgb_u8(sat(r), sat(g), sat(bl))
}

/// Windows "Animation effects" setting, the source of CSS prefers-reduced-motion.
fn reduce_motion() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn SystemParametersInfoW(action: u32, param: u32, out: *mut i32, flags: u32) -> i32;
        }
        let mut on: i32 = 1;
        // SPI_GETCLIENTAREAANIMATION = 0x1042; safe: writes one BOOL into `on`
        if unsafe { SystemParametersInfoW(0x1042, 0, &mut on, 0) } != 0 {
            return on == 0;
        }
    }
    false
}

/// One line of message text as Slint styled text: everything escaped, URLs turned into links.
fn styled_line(line: &str) -> StyledText {
    let esc = |t: &str| -> String {
        t.chars().flat_map(|c| c.is_ascii_punctuation().then_some('\\').into_iter().chain([c])).collect()
    };
    let md: Vec<String> = line
        .split(' ')
        .map(|w| {
            if w.starts_with("https://") || w.starts_with("http://") {
                format!("[{}](<{}>)", esc(w), w)
            } else {
                esc(w)
            }
        })
        .collect();
    StyledText::from_markdown(&md.join(" ")).unwrap_or_else(|_| StyledText::from_plain_text(line))
}

/// "2026-12-18T19:02:10Z" plus `cycle` hours, as "HH:MM".
fn hhmm(sent_at: &str, cycle: usize) -> String {
    let h: usize = sent_at[11..13].parse().expect("hour");
    format!("{:02}:{}", (h + cycle) % 24, &sent_at[14..16])
}

struct Author {
    name: String,
    letter: String,
    colour: Color,
}

fn build_messages(data: &Value, authors: &HashMap<String, Author>, dir: &PathBuf, n: usize) -> Vec<Msg> {
    let me = s(&data["self"]["unique_id"]);
    let base = data["messages"].as_array().expect("messages");
    // The 30 base rows are built once; the scaling rule only changes id, time and reply id.
    let rows: Vec<Msg> = base
        .iter()
        .map(|b| {
            let a = &authors[s(&b["author"])];
            let lp = &b["link_preview"];
            let reply = b["reply_to_id"].as_u64().map(|id| {
                let target = &base[(id as usize - 1) % base.len()];
                authors[s(&target["author"])].name.clone()
            });
            let reactions: Vec<Reaction> = b["reactions"]
                .as_object()
                .map(|o| o.iter().map(|(k, v)| Reaction { emoji: k.into(), count: v.as_i64().unwrap_or(0) as i32 }).collect())
                .unwrap_or_default();
            let lines: Vec<StyledText> = s(&b["text"]).split('\n').map(styled_line).collect();
            Msg {
                letter: a.letter.as_str().into(),
                colour: a.colour,
                author: a.name.as_str().into(),
                own: s(&b["author"]) == me,
                time: Default::default(),
                plain: s(&b["text"]).into(),
                lines: ModelRc::new(VecModel::from(lines)),
                reply: reply.unwrap_or_default().into(),
                reactions: ModelRc::new(VecModel::from(reactions)),
                card: lp.is_object(),
                provider: s(&lp["provider_label"]).into(),
                title: s(&lp["title"]).into(),
                card_author: s(&lp["description"]).into(),
                site: s(&lp["site"]).into(),
                thumb: lp["image"].as_str().and_then(|f| Image::load_from_path(&dir.join(f)).ok()).unwrap_or_default(),
            }
        })
        .collect();
    (0..n)
        .map(|i| {
            let mut m = rows[i % rows.len()].clone();
            m.time = hhmm(s(&base[i % base.len()]["sent_at"]), i / base.len()).into();
            m
        })
        .collect()
}

fn member(m: &Value, state: &str) -> Member {
    Member {
        letter: s(&m["avatar"]["text"]).into(),
        colour: colour(s(&m["avatar"]["colour"])),
        name: s(&m["name"]).into(),
        state: state.into(),
        away: s(&m["status"]) == "away",
        muted: s(&m["voice"]) != "idle",
        deafened: s(&m["voice"]) == "deafened",
        you: false,
        speak_from: css_filter(colour(s(&m["avatar"]["colour"])), 1.12, 1.04),
        speak_to: css_filter(colour(s(&m["avatar"]["colour"])), 1.32, 1.12),
    }
}

fn save(ui: &Main, file: &str) {
    let shot = ui.window().take_snapshot().expect("snapshot");
    image::save_buffer(file, shot.as_bytes(), shot.width(), shot.height(), image::ColorType::Rgba8).expect("save png");
    println!("saved {file} {}x{}", shot.width(), shot.height());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let flag = |name: &str| args.iter().any(|a| a == name);
    let n: usize = arg("--messages").map(|v| v.parse().expect("--messages N")).unwrap_or(30);

    // Runtime data: ../reference next to the working directory, else next to the source.
    let mut dir = PathBuf::from("../reference");
    if !dir.join("chat-data.json").exists() {
        dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../reference"));
    }
    let mut data: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("chat-data.json")).expect("chat-data.json")).expect("json");

    // --voice: self joins the voice channel named in voice_state.
    let voice = flag("--voice");
    let me_id = s(&data["self"]["unique_id"]).to_string();
    if voice {
        let channel = data["voice_state"]["self_voice_channel_id"].clone();
        let me = data["members"].as_array_mut().expect("members").iter_mut().find(|m| s(&m["unique_id"]) == me_id).expect("self");
        me["voice_channel_id"] = channel;
    }
    let members = data["members"].as_array().expect("members");
    let authors: HashMap<String, Author> = members
        .iter()
        .map(|m| {
            let a = Author { name: s(&m["name"]).into(), letter: s(&m["avatar"]["text"]).into(), colour: colour(s(&m["avatar"]["colour"])) };
            (s(&m["unique_id"]).to_string(), a)
        })
        .collect();

    let messages = build_messages(&data, &authors, &dir, n);
    // The check from the data file (scaling_rule.check).
    if n == 10000 {
        assert_eq!(messages[9999].time, "16:11");
        assert_eq!(messages[9999].plain, s(&data["messages"][9]["text"]));
        assert_eq!(messages[9989].reply, "Daniel"); // id 9990 replies to id 9988, a copy of message 28
    }
    let model = Rc::new(VecModel::from(messages));

    // Sidebar tree: members in a voice channel, by name. Right panel: voice members first.
    let mut tree: Vec<&Value> = members.iter().filter(|m| m["voice_channel_id"] != 0).collect();
    tree.sort_by_key(|m| s(&m["name"]));
    let panel = tree.iter().copied().chain(members.iter().filter(|m| m["voice_channel_id"] == 0));
    let state_text = &data["member_notes"]["right_panel_state_text"];
    let mut panel: Vec<Member> = panel.map(|m| member(m, s(&state_text[s(&m["voice"])]))).collect();
    // right_panel_order keeps the data order inside the voice group, not the name order
    let order: Vec<&str> = members.iter().map(|m| s(&m["name"])).collect();
    panel[..tree.len()].sort_by_key(|m| order.iter().position(|n| *n == m.name.as_str()));

    let open = data["open_channel_id"].as_i64();
    let channels: Vec<Channel> = data["channels"]
        .as_array()
        .expect("channels")
        .iter()
        .map(|c| Channel { name: s(&c["name"]).into(), selected: c["id"].as_i64() == open, linked: s(&c["kind"]) == "voice" })
        .collect();

    let ui = Main::new().expect("window");
    let script = Rc::new(slint::Timer::default());
    let t = &data["ui_text"];
    ui.set_messages(model.clone().into());
    let tree_rows: Vec<Member> = tree
        .iter()
        .map(|m| {
            let mut row = member(m, "");
            row.you = s(&m["unique_id"]) == me_id;
            if row.you {
                row.name = format!("{} (you)", row.name).into();
            }
            row
        })
        .collect();
    ui.set_voice(voice);
    ui.set_latency(data["connection"]["latency_ms"].as_i64().unwrap_or(0) as i32);
    ui.set_in_voice(if voice { format!("{} in voice", tree_rows.len()).into() } else { s(&t["chat_header_right"]).into() });
    ui.set_status(if voice {
        format!("{} · Lobby", s(&data["server"]["address"])).into()
    } else {
        s(&t["voice_bar"]["status_line"]).into()
    });
    ui.set_tree(ModelRc::new(VecModel::from(tree_rows)));
    ui.set_members(ModelRc::new(VecModel::from(panel)));
    ui.set_channels(ModelRc::new(VecModel::from(channels)));
    ui.set_title_text(s(&t["chat_header_title"]).into());
    ui.set_topic(s(&t["chat_header_topic"]).into());
    ui.set_placeholder(s(&t["composer_placeholder"]).into());
    ui.set_server_name(s(&t["sidebar_server_name"]).into());
    ui.set_summary(s(&t["sidebar_server_summary"]).into());

    // (c) Enter in the composer adds a message by Daniel with the current UTC time.
    let me = authors.get(s(&data["self"]["unique_id"])).expect("self");
    let own = Msg { letter: me.letter.as_str().into(), colour: me.colour, author: me.name.as_str().into(), own: true, ..Default::default() };
    let send_model = model.clone();
    ui.on_send(move |text| {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let mut m = own.clone();
        m.time = format!("{:02}:{:02}", secs / 3600 % 24, secs / 60 % 60).into();
        m.lines = ModelRc::new(VecModel::from(text.split('\n').map(styled_line).collect::<Vec<_>>()));
        m.plain = text;
        send_model.push(m);
    });

    ui.set_reduce_motion(reduce_motion() || flag("--reduce-motion"));
    ui.set_force_motion(flag("--force-motion"));
    ui.set_speaking(flag("--speak"));
    if flag("--speak-shots") {
        println!("speaking: Windows reduce-motion setting = {}, --reduce-motion = {}", reduce_motion(), flag("--reduce-motion"));
        // Item 11 evidence: key S, then five pictures 275ms apart (a quarter of the 1.1s run each).
        let weak = ui.as_weak();
        let mut shot = 0;
        script.start(slint::TimerMode::Repeated, Duration::from_millis(275), move || {
            let ui = weak.unwrap();
            match shot {
                0..=3 => {}
                4 => "s".chars().for_each(|c| {
                    ui.window().dispatch_event(WindowEvent::KeyPressed { text: c.into() });
                    ui.window().dispatch_event(WindowEvent::KeyReleased { text: c.into() });
                }),
                5..=9 => {
                    let img = ui.window().take_snapshot().expect("snapshot");
                    let px = img.as_slice()[318 * img.width() as usize + 47]; // inside Bene's avatar, beside the letter
                    println!("speaking: {} ms after key S: avatar pixel #{:02x}{:02x}{:02x}", (shot - 4) * 275, px.r, px.g, px.b);
                    if shot == 5 || shot == 8 {
                        save(&ui, &format!("speaking-{}ms.png", (shot - 4) * 275));
                    }
                }
                _ => {
                    slint::quit_event_loop().ok();
                }
            }
            shot += 1;
        });
    }

    // The log starts at the end.
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(50), move || weak.unwrap().invoke_scroll_to_end());

    if let Some(file) = arg("--screenshot") {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            save(&weak.unwrap(), &file);
            slint::quit_event_loop().ok();
        });
    }
    if flag("--demo") {
        demo(&ui, script.clone(), model.clone());
    }
    if flag("--demo-window") {
        demo_window(&ui, script.clone());
    }
    if flag("--bench") {
        bench(&ui, script.clone());
    }
    ui.run().expect("run");
    if flag("--demo-window") {
        println!("window demo: close button ended the event loop");
    }
}

/// Scripted self-check. Uses Slint's own event dispatch, so the real mouse is not touched.
fn demo(ui: &Main, timer: Rc<slint::Timer>, model: Rc<VecModel<Msg>>) {
    let at = |x: f32, y: f32| LogicalPosition::new(x, y);
    let left = PointerEventButton::Left;
    let key = |t: &str| [WindowEvent::KeyPressed { text: t.into() }, WindowEvent::KeyReleased { text: t.into() }];
    let mut steps: Vec<(Vec<WindowEvent>, Option<&str>)> = vec![
        // (d) pointer over message 29, then away again
        (vec![WindowEvent::PointerMoved { position: at(700.0, 590.0) }], Some("demo-1-hover.png")),
        (vec![WindowEvent::PointerMoved { position: at(1100.0, 300.0) }], Some("demo-2-hover-gone.png")),
        // item 4: drag over the first text line of message 28, then go on into message 29
        (
            vec![
                WindowEvent::PointerMoved { position: at(366.0, 465.0) },
                WindowEvent::PointerPressed { position: at(366.0, 465.0), button: left },
                WindowEvent::PointerMoved { position: at(430.0, 466.0) },
                WindowEvent::PointerMoved { position: at(470.0, 560.0) },
            ],
            Some("demo-3-select-drag.png"),
        ),
        (vec![WindowEvent::PointerReleased { position: at(470.0, 560.0), button: left }], None),
        // (c) click the composer, type, press Enter
        (
            vec![
                WindowEvent::PointerMoved { position: at(600.0, 754.0) },
                WindowEvent::PointerPressed { position: at(600.0, 754.0), button: left },
                WindowEvent::PointerReleased { position: at(600.0, 754.0), button: left },
            ],
            None,
        ),
        ("Hello from Slint".chars().flat_map(|c| key(&c.to_string())).collect(), Some("demo-4-typed.png")),
        (key(&String::from(char::from(Key::Return))).to_vec(), Some("demo-5-sent.png")),
        // (b) drag the scrollbar thumb up by 200px
        (
            vec![
                WindowEvent::PointerMoved { position: at(997.0, 700.0) },
                WindowEvent::PointerPressed { position: at(997.0, 700.0), button: left },
                WindowEvent::PointerMoved { position: at(997.0, 600.0) },
                WindowEvent::PointerMoved { position: at(997.0, 500.0) },
            ],
            Some("demo-6-scrollbar-drag.png"),
        ),
        (vec![WindowEvent::PointerReleased { position: at(997.0, 500.0), button: left }], None),
        // item 10: pointer over the bell button recolours its SVG icon
        (vec![WindowEvent::PointerMoved { position: at(1127.0, 21.0) }], Some("demo-7-icon-hover.png")),
        // (e) pointer over the close button: red background
        (vec![WindowEvent::PointerMoved { position: at(1259.0, 21.0) }], Some("demo-8-close-hover.png")),
    ];
    steps.reverse();
    let weak = ui.as_weak();
    let before = model.row_count();
    let mut pending: Option<&str> = None;
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(700), move || {
        let ui = weak.unwrap();
        // The picture of a step is taken one tick later, after the frame was drawn.
        if let Some(file) = pending.take() {
            save(&ui, file);
        }
        match steps.pop() {
            Some((events, shot)) => {
                events.into_iter().for_each(|e| ui.window().dispatch_event(e));
                pending = shot;
            }
            None => {
                let last = model.row_data(model.row_count() - 1).expect("last row");
                assert_eq!(model.row_count(), before + 1, "Enter must add one message");
                assert_eq!(last.plain, "Hello from Slint");
                println!("demo ok: {} -> {} messages, last = {:?} at {}", before, model.row_count(), last.plain, last.time);
                slint::quit_event_loop().ok();
            }
        }
    });
}

/// (e) Scripted check of the window buttons and the double click on the top bar.
fn demo_window(ui: &Main, timer: Rc<slint::Timer>) {
    // `clicks` presses at `from_right` px left of the window's right edge, in the top bar.
    fn press(ui: &Main, from_right: f32, clicks: usize) {
        let w = ui.window();
        let position = LogicalPosition::new(w.size().to_logical(w.scale_factor()).width - from_right, 22.0);
        w.dispatch_event(WindowEvent::PointerMoved { position });
        for _ in 0..clicks {
            w.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
            w.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
        }
    }
    type Step = (&'static str, f32, usize, fn(&slint::Window) -> bool);
    let mut steps: Vec<Step> = vec![
        ("maximize button maximizes", 54.0, 1, |w| w.is_maximized()),
        ("same button restores", 54.0, 1, |w| !w.is_maximized()),
        ("double click on the bar maximizes", 500.0, 2, |w| w.is_maximized()),
        ("double click on the bar restores", 500.0, 2, |w| !w.is_maximized()),
        ("minimize button minimizes", 90.0, 1, |w| {
            let ok = w.is_minimized();
            w.set_minimized(false);
            ok
        }),
        ("close button", 18.0, 1, |_| true),
    ];
    steps.reverse();
    let weak = ui.as_weak();
    let mut pending: Option<Step> = None;
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(900), move || {
        let ui = weak.unwrap();
        if let Some((name, _, _, check)) = pending.take() {
            let size = ui.window().size();
            assert!(check(ui.window()), "{name}");
            println!("window demo ok: {name} (window now {}x{})", size.width, size.height);
        }
        if let Some(step) = steps.pop() {
            press(&ui, step.1, step.2);
            pending = Some(step);
        }
    });
}

/// Wheel scrolling: 240 wheel steps of 80px, one every 16ms (up, then down).
/// Slint 1.19 refused a rendering notifier here ("Unsupported"), so this measures the gap between
/// timer ticks instead: drawing runs on the same event loop, so a slow frame delays the next tick.
fn bench(ui: &Main, timer: Rc<slint::Timer>) {
    let weak = ui.as_weak();
    let mut ticks = Vec::<Instant>::new();
    let mut tick = 0;
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        let ui = weak.unwrap();
        tick += 1;
        if tick < 60 {
            return; // let the window settle first
        }
        if tick == 60 || tick == 180 {
            println!("bench: tick {tick}, chat log content-y = {:.0}px", ui.get_log_y());
        }
        if tick < 300 {
            ticks.push(Instant::now());
            let delta_y = if tick < 180 { 80.0 } else { -80.0 };
            ui.window().dispatch_event(WindowEvent::PointerScrolled { position: LogicalPosition::new(640.0, 450.0), delta_x: 0.0, delta_y });
            return;
        }
        let mut gaps: Vec<f64> = ticks.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0).collect();
        gaps.sort_by(|a, b| a.total_cmp(b));
        let pick = |q: f64| gaps[((gaps.len() as f64 - 1.0) * q) as usize];
        let total = (*ticks.last().unwrap() - ticks[0]).as_secs_f64();
        println!("bench: end, chat log content-y = {:.0}px", ui.get_log_y());
        println!("bench: {} wheel steps in {:.2} s; gap between steps in ms: median {:.1}, p95 {:.1}, max {:.1}", ticks.len(), total, pick(0.5), pick(0.95), pick(1.0));
        slint::quit_event_loop().ok();
    });
}
