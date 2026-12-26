//! `--selftest`: feeds input events into egui (no real mouse or keyboard is touched)
//! and prints what the app did. It proves spike tasks (b), (c), (d) and text selection.

use eframe::egui::{self, pos2, vec2, Event, Modifiers, PointerButton, Pos2};

use crate::App;

#[derive(Default)]
pub struct State {
    pub ui_times: Vec<std::time::Duration>,
    frame_at: Vec<std::time::Instant>,
    mark: f32,
    drag_from: Pos2,
    select: Option<(Pos2, Pos2)>,
    copied: Option<String>,
}

fn press(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

pub fn drive(app: &mut App, ctx: &egui::Context, raw: &mut egui::RawInput) {
    let window = || ctx.input(|i| (i.viewport().maximized, i.content_rect().size()));
    let bar = pos2(720.0, 22.0); // an empty part of the top bar
    let (f, log, (offset, max)) = (app.frame, app.log_rect, app.scroll);
    let Some(st) = &mut app.st else { return };
    st.frame_at.push(std::time::Instant::now());
    let ev = &mut raw.events;
    match f {
        20 => {
            println!(
                "start: {} messages, scroll offset {offset:.0} of {max:.0}, at end: {}",
                app.msgs.len(),
                max - offset < 1.0
            );
            st.mark = offset;
            ev.push(Event::PointerMoved(log.center()));
        }
        // (b) mouse wheel: 30 wheel steps up, one per frame
        30..=59 => ev.push(Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, 1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        }),
        110 => {
            let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
            let ui = &st.ui_times[29..109];
            let gaps: Vec<f64> = st.frame_at[29..109]
                .windows(2)
                .map(|w| ms(w[1] - w[0]))
                .collect();
            println!(
                "(b) wheel: scrolled {:.0}px up in 80 frames",
                st.mark - offset
            );
            println!(
                "(b) time to build one frame: avg {:.2} ms, max {:.2} ms",
                ui.iter().map(|d| ms(*d)).sum::<f64>() / ui.len() as f64,
                ui.iter().map(|d| ms(*d)).fold(0.0, f64::max)
            );
            println!(
                "(b) time between frames: avg {:.2} ms, max {:.2} ms",
                gaps.iter().sum::<f64>() / gaps.len() as f64,
                gaps.iter().cloned().fold(0.0, f64::max)
            );
            // (b) scrollbar: grab the handle and drag it 100px up
            let len = (log.height() * log.height() / (max + log.height())).max(28.0);
            st.drag_from = pos2(
                log.right() - 3.0,
                log.top() + offset / max.max(1.0) * (log.height() - len) + len / 2.0,
            );
            st.mark = offset;
            ev.push(Event::PointerMoved(st.drag_from));
        }
        112 => ev.push(press(st.drag_from, true)),
        113..=132 => ev.push(Event::PointerMoved(
            st.drag_from - vec2(0.0, (f - 112) as f32 * 5.0),
        )),
        133 => ev.push(press(st.drag_from - vec2(0.0, 100.0), false)),
        140 => {
            println!(
                "(b) scrollbar drag of 100px: offset {:.0} -> {offset:.0} (of {max:.0})",
                st.mark
            );
            ev.push(Event::PointerMoved(pos2(
                log.center().x,
                log.bottom() + 40.0,
            ))); // composer
        }
        // (c) click the composer, type, press Enter
        142 => ev.push(press(pos2(log.center().x, log.bottom() + 40.0), true)),
        143 => ev.push(press(pos2(log.center().x, log.bottom() + 40.0), false)),
        146 => ev.push(Event::Text("Hello from the self test".into())),
        150 => println!("(c) composer shows: {:?}", app.draft),
        151 | 152 => ev.push(Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: f == 151,
            repeat: false,
            modifiers: Modifiers::NONE,
        }),
        190 => {
            let last = app.msgs.last().expect("messages");
            println!("(c) after Enter: {} messages, last = {:?} by {} at {}, composer = {:?}, at end: {}", app.msgs.len(), last.text, last.author, &last.sent_at[11..16], app.draft, max - offset < 1.0);
            // (d) hover the last but one row
            let (_, text) = app.visible[app.visible.len() - 2];
            ev.push(Event::PointerMoved(text.center()));
        }
        194 => {
            println!(
                "(d) pointer over a row: hovered message id = {:?}",
                app.hovered
            );
            ev.push(Event::PointerMoved(pos2(100.0, 300.0)));
        }
        198 => {
            println!(
                "(d) pointer in the sidebar: hovered message id = {:?}",
                app.hovered
            );
            // text selection: drag from the start of one message to the end of the next
            let n = app.visible.len();
            let (a, b) = (app.visible[n - 2].1, app.visible[n - 1].1);
            st.select = Some((
                a.left_center() + vec2(1.0, 0.0),
                b.right_center() - vec2(1.0, 0.0),
            ));
            ev.push(Event::PointerMoved(st.select.expect("set").0));
        }
        200 => ev.push(press(st.select.expect("set").0, true)),
        201..=210 => {
            let (a, b) = st.select.expect("set");
            ev.push(Event::PointerMoved(a + (b - a) * ((f - 200) as f32 / 10.0)));
        }
        211 => ev.push(press(st.select.expect("set").1, false)),
        214 => ev.push(Event::Copy),
        // (11) the S key toggles the speaking animation (blocked while the text field has focus)
        136 | 138 => {
            println!(
                "(11) speaking before S key: {}, text field focused: {}",
                app.speaking,
                ctx.text_edit_focused()
            );
            ev.push(Event::Key {
                key: egui::Key::S,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            });
        }
        139 => println!("(11) speaking after two S presses: {}", app.speaking),
        220 => {
            println!(
                "selection across two messages, copied text: {:?}",
                st.copied
            );
            println!(
                "(e) before double-click on the top bar: maximized, size = {:?}",
                window()
            );
            ev.push(Event::PointerMoved(bar));
        }
        // (e) double-click on the top bar: maximize, then restore
        222 | 224 | 262 | 264 => ev.push(press(bar, true)),
        223 | 225 | 263 | 265 => ev.push(press(bar, false)),
        260 => println!("(e) after double-click: maximized, size = {:?}", window()),
        300 => {
            println!(
                "(e) after second double-click: maximized, size = {:?}",
                window()
            );
            println!("frames painted: {f}");
            std::process::exit(0);
        }
        _ => {}
    }
}

pub fn watch(app: &mut App, out: &mut egui::FullOutput) {
    let Some(st) = &mut app.st else { return };
    // Keep the self test away from the real clipboard.
    out.platform_output.commands.retain(|c| match c {
        egui::OutputCommand::CopyText(text) => {
            st.copied = Some(text.clone());
            false
        }
        _ => true,
    });
}
