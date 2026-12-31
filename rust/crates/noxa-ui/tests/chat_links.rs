//! Links and preview cards in rendered chat (offline, no window).

use std::sync::Arc;

use egui::accesskit::Role::{self, Button, Link};
use egui::{Color32, ColorImage, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, vec2};
use noxa_ui::{
    CenterViewMode, ChannelKind, ChannelTreeItem, ChatMessageItem, ComposerPanel,
    DmConversationItem, LinkPreviews, NoxaUiShell, PollForm, PreviewContent, PreviewState,
    ServerTabState, Theme, UiAction, UiState,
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

    fn previews(&mut self) -> &mut LinkPreviews {
        &mut self.state.active_server_mut().unwrap().link_previews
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
        let mut out = self.ctx.run_ui(raw, |ui| {
            actions.extend(self.shell.render_ui(ui, &mut self.state, 0.1));
        });
        out.textures_delta.clear();
        (out, actions)
    }

    /// Id and bounds of the topmost accessible node with this role and name.
    fn find(&mut self, role: Role, name: &str) -> Option<(egui::accesskit::NodeId, Rect)> {
        let (out, _) = self.frame(vec![]);
        let update = out.platform_output.accesskit_update?;
        let nodes = update.nodes.iter().filter_map(|(id, node)| {
            let matches =
                node.role() == role && (node.label() == Some(name) || node.value() == Some(name));
            let b = node.bounds().filter(|_| matches)?;
            let rect = Rect::from_min_max(
                Pos2::new(b.x0 as f32, b.y0 as f32),
                Pos2::new(b.x1 as f32, b.y1 as f32),
            );
            Some((*id, rect))
        });
        nodes.min_by(|(_, a), (_, b)| a.top().total_cmp(&b.top()))
    }

    fn node(&mut self, role: Role, name: &str) -> Option<Rect> {
        self.find(role, name).map(|(_, rect)| rect)
    }

    /// Moves the keyboard focus like Tab does.
    fn focus(&mut self, role: Role, name: &str) {
        let (target_node, _) = self.find(role, name).unwrap();
        self.frame(vec![Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Focus,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node,
                data: None,
            },
        )]);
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

    fn click_node(&mut self, role: Role, name: &str) -> Vec<UiAction> {
        let rect = self
            .node(role, name)
            .unwrap_or_else(|| panic!("no {role:?} {name:?}"));
        self.click(rect.center(), PointerButton::Primary)
    }
}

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

    // The hand cursor shows on hover.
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
    h.focus(Link, "our page");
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

fn requested(actions: &[UiAction]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            UiAction::LoadLinkPreview { key, .. } => {
                Some(format!("{}:{}", key.provider.wire(), key.resource))
            }
            _ => None,
        })
        .collect()
}

const VIDEO: &str = "Watch https://youtu.be/dQw4w9WgXcQ";
const PICTURE: &str = "![cat](https://img.example/cat.jpg)";

#[test]
fn cards_ask_once_and_keep_their_size_while_loading() {
    let mut h = Harness::new(&[VIDEO, "the message below"]);
    assert!(h.node(Link, "Watch YouTube video on YouTube").is_none());

    h.previews().enabled = true;
    let actions = h.frame(vec![]).1;
    assert_eq!(requested(&actions), ["youtube:dQw4w9WgXcQ"]);
    assert_eq!(requested(&h.frame(vec![]).1), [""; 0], "asked for once");
    let loading = h.node(Link, "Watch YouTube video on YouTube").unwrap();

    let entry = h.previews().entries.values_mut().next().unwrap();
    entry.state = PreviewState::Ready(PreviewContent {
        title: "A title that is long enough to need more than one line in the card".repeat(3),
        author: "Channel".to_owned(),
        ..Default::default()
    });
    entry.image = Some(Arc::new(ColorImage::filled([64, 36], Color32::RED)));
    let name = format!(
        "Watch {} on YouTube",
        "A title that is long enough to need more than one line in the card".repeat(3)
    );
    h.frame(vec![]);
    assert_eq!(
        h.node(Link, &name).unwrap(),
        loading,
        "the log must not jump"
    );
    let actions = h.click_node(Link, &name);
    assert_eq!(opened(&actions), ["https://youtu.be/dQw4w9WgXcQ"]);
}

#[test]
fn pictures_load_after_a_click_and_open_full_size() {
    let mut h = Harness::new(&[PICTURE]);
    h.previews().enabled = true;
    for _ in 0..3 {
        assert!(requested(&h.frame(vec![]).1).is_empty());
    }
    let actions = h.click_node(Button, "Load cat");
    assert_eq!(requested(&actions), ["image:https://img.example/cat.jpg"]);

    let entry = h.previews().entries.values_mut().next().unwrap();
    entry.state = PreviewState::Ready(PreviewContent::default());
    entry.image = Some(Arc::new(ColorImage::filled([300, 150], Color32::RED)));
    h.frame(vec![]);
    h.click_node(Button, "Show cat full size");
    assert!(h.previews().lightbox.is_some());
    h.frame(vec![]);
    let escape = Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    // With a chat tool open as well, each Escape closes one thing.
    h.state.active_server_mut().unwrap().composer_panel = ComposerPanel::Poll(PollForm::default());
    h.frame(vec![]);
    h.frame(vec![escape.clone()]);
    assert!(h.previews().lightbox.is_none());
    let panel = |h: &Harness| h.state.active_server().unwrap().composer_panel.clone();
    assert_ne!(panel(&h), ComposerPanel::None);
    h.frame(vec![]);
    h.frame(vec![escape]);
    assert_eq!(panel(&h), ComposerPanel::None);
}

#[test]
fn resting_on_a_page_link_loads_its_card() {
    let mut h = Harness::new(&["See https://example.org/docs"]);
    h.previews().enabled = true;
    let link = h.node(Link, "https://example.org/docs").unwrap();
    let mut actions = h.frame(vec![Event::PointerMoved(link.center())]).1;
    for _ in 0..10 {
        actions.extend(h.frame(vec![]).1);
    }
    assert_eq!(requested(&actions), ["web:https://example.org/docs"]);
}

#[test]
fn private_messages_and_the_privacy_setting_load_nothing() {
    let links = format!("{VIDEO} {PICTURE} https://example.org/docs");
    for private in [true, false] {
        let mut h = Harness::new(&[&links]);
        let server = h.state.active_server_mut().unwrap();
        if private {
            server.link_previews.enabled = true;
            server.center_mode = CenterViewMode::DirectMessages;
            server.active_dm_id = Some("u0".to_owned());
            server.dm_conversations = vec![DmConversationItem {
                id: "u0".to_owned(),
                peer_uid: "u0".to_owned(),
                title: "Alice".to_owned(),
                ..Default::default()
            }];
        }
        h.frame(vec![]);
        let link = h
            .node(Link, "https://example.org/docs")
            .expect("links work");
        let mut actions = h.frame(vec![Event::PointerMoved(link.center())]).1;
        for _ in 0..10 {
            actions.extend(h.frame(vec![]).1);
        }
        assert!(requested(&actions).is_empty(), "private={private}");
        assert!(h.node(Button, "Load cat").is_none());
    }
}

#[test]
fn a_half_scrolled_out_message_keeps_its_height() {
    let texts: Vec<String> = (0..12).map(|i| format!("Message {i}: {VIDEO}")).collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let mut h = Harness::new(&texts);
    h.previews().enabled = true;
    for _ in 0..5 {
        h.frame(vec![]);
    }
    let tops = |h: &mut Harness| {
        let (out, _) = h.frame(vec![]);
        let nodes = out.platform_output.accesskit_update.unwrap().nodes;
        nodes
            .iter()
            .filter(|(_, n)| n.role() == Link)
            .filter_map(|(_, n)| n.bounds().map(|b| b.y0 as i32))
            .collect::<Vec<_>>()
    };
    let before = tops(&mut h);
    assert!(before.len() > 4);
    for _ in 0..5 {
        h.frame(vec![]);
    }
    assert_eq!(tops(&mut h), before);
}

/// Builds hostile text from pieces the parsers care about and from characters of every
/// UTF-8 length. The seed makes failures repeatable.
fn hostile_text(seed: &mut u64) -> String {
    const PIECES: [&str; 44] = [
        "http://",
        "https://",
        "HTTPS://",
        "HtTp:/",
        "http:",
        "noxa://",
        "[",
        "]",
        "](",
        ")",
        "(",
        "!",
        "![",
        "`",
        "```",
        "**",
        "*",
        "@",
        "~~",
        "|",
        "#",
        "\n",
        " ",
        "\t",
        "\\",
        "/",
        "?",
        ".",
        ":",
        "%",
        "é",
        "ä.example",
        "漢字",
        "🎉",
        "👨‍👩‍👧",
        "\u{202e}",
        "\u{301}",
        "\u{0}",
        "a.example/x.png",
        "youtu.be/dQw4w9WgXcQ",
        "x.com/i/status/12345",
        "vimeo.com/12345",
        "twitch.tv/é",
        "xn--",
    ];
    let mut next = || {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed as usize
    };
    (0..1 + next() % 14)
        .map(|_| {
            if next() % 6 == 0 {
                char::from_u32(next() as u32 % 0x11_0000)
                    .unwrap_or('\u{fffd}')
                    .to_string()
            } else {
                PIECES[next() % PIECES.len()].to_owned()
            }
        })
        .collect()
}

#[test]
fn no_message_text_can_crash_the_client() {
    let mut seed = 0x9e37_79b9_7f4a_7c15;
    for round in 0..16 {
        let mut texts: Vec<String> = (0..12).map(|_| hostile_text(&mut seed)).collect();
        texts.push("http://é.example [x](http://é) ![é](https://é/🎉)".to_owned());
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let mut h = Harness::new(&texts);
        h.previews().enabled = true;
        if round % 4 == 3 {
            let server = h.state.active_server_mut().unwrap();
            server.center_mode = CenterViewMode::DirectMessages;
            server.active_dm_id = Some("u0".to_owned());
            server.dm_conversations = vec![DmConversationItem {
                id: "u0".to_owned(),
                peer_uid: "u0".to_owned(),
                title: hostile_text(&mut seed),
                ..Default::default()
            }];
        }
        h.frame(vec![]);
        let links: Vec<Pos2> = {
            let (out, _) = h.frame(vec![]);
            let nodes = out.platform_output.accesskit_update.unwrap().nodes;
            let links = nodes.iter().filter(|(_, n)| n.role() == Link);
            links
                .filter_map(|(_, n)| n.bounds())
                .map(|b| Pos2::new(b.x0 as f32 + 3.0, b.y0 as f32 + 3.0))
                .collect()
        };
        for pos in links.into_iter().take(6) {
            // Long enough for the tooltip; then every card shows hostile metadata.
            h.frame(vec![Event::PointerMoved(pos)]);
            for _ in 0..8 {
                h.frame(vec![]);
            }
            for entry in h.previews().entries.values_mut() {
                entry.state = PreviewState::Ready(PreviewContent {
                    title: hostile_text(&mut seed),
                    author: hostile_text(&mut seed),
                    text: hostile_text(&mut seed),
                    broadcast: hostile_text(&mut seed),
                    image_blocked: round % 2 == 0,
                    blocked_host: hostile_text(&mut seed),
                    ..Default::default()
                });
            }
            h.frame(vec![]);
        }
    }
}

#[test]
fn an_idle_chat_asks_for_no_repaint() {
    let mut h = Harness::new(&["https://www.twitch.tv/somechannel"]);
    h.previews().enabled = true;
    h.frame(vec![]);
    // The blinking cursor of the message box asks for repaints by itself.
    let focused = h.ctx.memory(|m| m.focused());
    if let Some(id) = focused {
        h.ctx.memory_mut(|m| m.surrender_focus(id));
    }
    let long_ago = std::time::Instant::now() - std::time::Duration::from_millis(1);
    let delay = |h: &mut Harness| {
        for _ in 0..20 {
            h.frame(vec![]);
        }
        h.frame(vec![]).0.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    };
    let entry = h.previews().entries.values_mut().next().unwrap();
    entry.state = PreviewState::Ready(PreviewContent::default());
    entry.expires = Some(long_ago);
    assert_eq!(delay(&mut h), std::time::Duration::MAX);

    // A failed preview wakes the chat once, when it is time to try again.
    let entry = h.previews().entries.values_mut().next().unwrap();
    entry.state = PreviewState::Failed;
    entry.expires = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
    let wait = delay(&mut h).as_secs();
    assert!((50..=60).contains(&wait), "{wait}");
}

#[test]
fn a_picture_without_extension_waits_for_the_click_also_on_hover() {
    let mut h = Harness::new(&["![photo](https://example.org/media?id=42)"]);
    h.previews().enabled = true;
    let link = h.node(Link, "photo").unwrap();
    let mut actions = h.frame(vec![Event::PointerMoved(link.center())]).1;
    for _ in 0..10 {
        actions.extend(h.frame(vec![]).1);
    }
    assert!(requested(&actions).is_empty());
}

#[test]
fn cards_of_two_providers_with_the_same_id_open_their_own_page() {
    let mut h = Harness::new(&["https://vimeo.com/12345 https://x.com/i/status/12345"]);
    h.previews().enabled = true;
    h.frame(vec![]);
    let actions = h.click_node(Link, "Watch Vimeo video on Vimeo");
    assert_eq!(opened(&actions), ["https://vimeo.com/12345"]);
    let post = h.node(Link, "Open post on X: X post").unwrap();
    let actions = h.click(post.center(), PointerButton::Primary);
    assert_eq!(opened(&actions), ["https://x.com/i/status/12345"]);
}

#[test]
fn a_video_plays_in_the_chat_only_after_the_click() {
    let mut h = Harness::new(&[VIDEO, "https://youtu.be/aqz-KE-bpKQ"]);
    assert!(h.node(Role::Button, "Play YouTube video").is_none(), "off");
    h.previews().enabled = true;
    h.frame(vec![]);
    let first = h.node(Role::Button, "Play YouTube video").unwrap();
    h.frame(vec![Event::PointerMoved(first.center())]);
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert_eq!(h.previews().player, None, "resting on it plays nothing");

    let actions = h.click(first.center(), PointerButton::Primary);
    assert!(opened(&actions).is_empty(), "the browser stays closed");
    let playing = h.previews().player.clone().unwrap();
    assert_eq!(playing.message_id, 1);
    h.previews().player_area = None;
    h.frame(vec![]);
    let area = h.previews().player_area.take().unwrap();
    assert!((area.rect.aspect_ratio() - 16.0 / 9.0).abs() < 0.01 && area.rect.width() <= 640.0);
    assert!(area.rect.contains_rect(area.clip));

    // Only one video plays: starting the other one ends this one.
    h.click_node(Role::Button, "Play YouTube video");
    let second = h.previews().player.clone().unwrap();
    assert_eq!(second.video_id, "aqz-KE-bpKQ");
    h.frame(vec![]);
    h.click_node(Role::Button, "Stop video");
    assert_eq!(h.previews().player, None);
    h.previews().player_area = None;
    h.frame(vec![]);
    assert_eq!(h.previews().player_area, None);

    h.click_node(Role::Button, "Play YouTube video");
    h.frame(vec![]);
    let actions = h.click_node(Role::Button, "Open in browser");
    assert_eq!(opened(&actions).len(), 1);
    assert_eq!(h.previews().player, None);
}

#[test]
fn a_video_follows_scrolling_and_ends_at_the_edge_of_the_chat() {
    let mut texts = vec![VIDEO];
    texts.extend(["filler"; 40]);
    texts.push(VIDEO);
    let mut h = Harness::new(&texts);
    h.previews().enabled = true;
    for _ in 0..5 {
        h.frame(vec![]);
    }
    h.click_node(Role::Button, "Play YouTube video");
    for _ in 0..5 {
        h.frame(vec![]);
    }
    let start = h.previews().player_area.take().unwrap();
    let mut cut = false;
    let mut last_top = start.rect.top();
    for _ in 0..60 {
        h.frame(vec![
            Event::PointerMoved(start.rect.center()),
            Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 40.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Modifiers::NONE,
            },
        ]);
        let Some(area) = h.previews().player_area.take() else {
            break;
        };
        assert!(area.rect.top() >= last_top, "follows the messages");
        last_top = area.rect.top();
        cut |= area.clip.is_positive() && area.clip.height() < area.rect.height();
    }
    assert!(cut, "is cut off at the edge");
    h.frame(vec![]);
    let area = h.previews().player_area.take();
    assert!(area.is_none_or(|a| !a.clip.is_positive()), "scrolled away");
    assert!(h.previews().player.is_some(), "but not stopped");
    // Full screen ends with this, also when the chat is at its end.
    h.frame(vec![Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -100_000.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    }]);
    for _ in 0..60 {
        h.frame(vec![]);
    }
    h.previews().player.as_mut().unwrap().message_id = 1;
    h.previews().player_area = None;
    h.frame(vec![]);
    let area = h.previews().player_area.take();
    assert!(area.is_none_or(|a| !a.clip.is_positive()), "at the end");
    h.previews().reveal_player = true;
    h.frame(vec![]);
    h.frame(vec![]);
    let area = h.previews().player_area.take().unwrap();
    assert!(area.clip.height() > 100.0, "back in view");
}

#[test]
fn headings_and_tables_keep_their_links() {
    let mut h = Harness::new(&[
        "# See [docs](https://a.example/docs)\n| Name | Page |\n|---|---|\n| **one** | https://a.example/one |",
    ]);
    let title = h.node(Link, "docs").unwrap();
    let cell = h.node(Link, "https://a.example/one").unwrap();
    assert!(title.height() > cell.height(), "headings are larger");
    let actions = h.click(cell.center(), PointerButton::Primary);
    assert_eq!(opened(&actions), ["https://a.example/one"]);
    let one = h.node(Role::Label, "one").unwrap();
    assert!((one.center().y - cell.center().y).abs() < 3.0, "same row");
    assert!(one.right() < cell.left());
}
