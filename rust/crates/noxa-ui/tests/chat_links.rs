//! Links and preview cards in rendered chat (offline, no window).

use egui::{Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, vec2};
use noxa_ui::{
    ChannelKind, ChannelTreeItem, ChatMessageItem, NoxaUiShell, ServerTabState, Theme, UiAction,
    UiState,
};

const SIZE: egui::Vec2 = vec2(1280.0, 800.0);

struct Harness {
    ctx: egui::Context,
    shell: NoxaUiShell,
    state: UiState,
    time: f64,
}

impl Harness {
    fn new(texts: &[&str]) -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let messages = texts
            .iter()
            .enumerate()
            .map(|(i, text)| ChatMessageItem {
                id: i as u64 + 1,
                author_uid: format!("u{i}"),
                author_name: "Alice".to_owned(),
                text: (*text).to_owned(),
                ..Default::default()
            })
            .collect();
        let server = ServerTabState {
            tab_id: "t1".to_owned(),
            connected: true,
            active_channel_id: 5,
            channels: vec![ChannelTreeItem {
                id: 5,
                name: "general".to_owned(),
                kind: ChannelKind::Text,
                ..Default::default()
            }],
            messages,
            ..Default::default()
        };
        let mut harness = Self {
            ctx,
            shell: NoxaUiShell::new(Theme::default()),
            state: UiState {
                show_login: false,
                servers: vec![server],
                ..Default::default()
            },
            time: 0.0,
        };
        for _ in 0..3 {
            harness.frame(vec![]);
        }
        harness
    }

    fn frame(&mut self, events: Vec<Event>) -> (egui::FullOutput, Vec<UiAction>) {
        self.time += 0.1;
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SIZE)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let out = self.ctx.run_ui(raw, |ui| {
            actions.extend(self.shell.render_ui(ui, &mut self.state, 0.1));
        });
        (out, actions)
    }

    /// Bounds of the accessible node with this role and name.
    fn node(&mut self, role: egui::accesskit::Role, name: &str) -> Option<Rect> {
        let (out, _) = self.frame(vec![]);
        let update = out.platform_output.accesskit_update?;
        update.nodes.iter().find_map(|(_, node)| {
            let matches =
                node.role() == role && (node.label() == Some(name) || node.value() == Some(name));
            let b = node.bounds().filter(|_| matches)?;
            Some(Rect::from_min_max(
                Pos2::new(b.x0 as f32, b.y0 as f32),
                Pos2::new(b.x1 as f32, b.y1 as f32),
            ))
        })
    }

    fn click(&mut self, pos: Pos2, button: PointerButton) -> Vec<UiAction> {
        let press = |pressed| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(pos)]);
        let mut actions = self.frame(vec![press(true)]).1;
        actions.extend(self.frame(vec![press(false)]).1);
        actions
    }

    fn click_node(&mut self, role: egui::accesskit::Role, name: &str) -> Vec<UiAction> {
        let rect = self
            .node(role, name)
            .unwrap_or_else(|| panic!("no {role:?} {name:?}"));
        self.click(rect.center(), PointerButton::Primary)
    }
}

use egui::accesskit::Role::{Button, Link};

fn opened(actions: &[UiAction]) -> Vec<&str> {
    actions
        .iter()
        .filter_map(|a| match a {
            UiAction::OpenLinkUrl(url) => Some(url.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn links_open_by_mouse_and_keyboard_and_can_be_copied() {
    let mut h = Harness::new(&[
        "Read https://example.org/docs, then [our page](https://example.com/a).",
        "Not links: javascript:alert(1) file:///etc/passwd https://user@evil.example/ noxa://h/invite/1#x",
    ]);
    let actions = h.click_node(Link, "https://example.org/docs");
    assert_eq!(opened(&actions), ["https://example.org/docs"]);
    let actions = h.click_node(Link, "our page");
    assert_eq!(opened(&actions), ["https://example.com/a"]);

    // The hand cursor shows on hover, and the clicked link keeps the keyboard focus.
    let rect = h.node(Link, "our page").unwrap();
    let (out, _) = h.frame(vec![Event::PointerMoved(rect.center())]);
    assert_eq!(
        out.platform_output.cursor_icon,
        egui::CursorIcon::PointingHand
    );
    let key = |pressed| Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    let actions = h.frame(vec![key(true)]).1;
    assert_eq!(opened(&actions), ["https://example.com/a"]);
    h.frame(vec![key(false)]);

    h.click(rect.center(), PointerButton::Secondary);
    let actions = h.click_node(Button, "Copy Link");
    assert!(actions.contains(&UiAction::CopyText("https://example.com/a".to_owned())));

    let (out, _) = h.frame(vec![]);
    let links = out
        .platform_output
        .accesskit_update
        .unwrap()
        .nodes
        .iter()
        .filter(|(_, n)| n.role() == Link)
        .count();
    assert_eq!(links, 2, "unsafe targets stay plain text");
}
