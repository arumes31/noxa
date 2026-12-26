// Throwaway capture script for the Rust UI spikes. Not part of the test suite.
// It seeds the real frontend from chat-data.json and writes the three PNG files
// and measurements.json next to this file. See README.md for the command.
import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { expect, test } from "../../../client/frontend/tests/fixtures.js";

const here = name => fileURLToPath(new URL(name, import.meta.url));
const data = JSON.parse(readFileSync(here("chat-data.json"), "utf8"));

test.describe.configure({ mode: "serial" });

// Loads the app, seeds it from chat-data.json and opens the text channel.
// voice = true also joins the voice channel (data.voice_state).
async function openScreen(page, context, voice) {
    const selfChannel = voice ? data.voice_state.self_voice_channel_id : data.self.voice_channel_id;
    // Nothing may leave this machine: the page must render from local files only.
    await context.route(url => url.hostname !== "127.0.0.1", route => route.abort());
    await page.clock.setFixedTime(new Date(data.clock.now));

    // Native call stub, the same shape as tests/virtual-log.spec.js uses.
    await page.addInitScript(({ extraSettings, pingMs, clientID, voice }) => {
        window.__events = {};
        window.runtime = { EventsOn: (name, fn) => { (window.__events[name] ||= []).push(fn); return () => {}; }, EventsEmit() {}, WindowIsFullscreen: async () => false,
            // The Windows client has no native title bar: with this answer the page draws its own window buttons (window-controls.js).
            Environment: async () => ({ platform: "windows" }), WindowIsMaximised: async () => false, WindowMinimise() {}, WindowToggleMaximise() {}, Quit() {} };
        if (voice) {
            // Same stand-ins as the "Voice connected" tests in tests/workflows.spec.js: a silent microphone and a peer connection that is connected at once.
            window.RTCPeerConnection = class extends EventTarget {
                constructor() { super(); this.senders = []; this.transceivers = []; this.iceConnectionState = "connected"; this.connectionState = "connected"; }
                addTransceiver(track, options = {}) {
                    const sender = { track: typeof track === "string" ? null : track, getParameters: () => ({ encodings: [{}] }), setParameters: async () => {}, replaceTrack: async next => { sender.track = next; } };
                    const transceiver = { sender, receiver: { track: { kind: typeof track === "string" ? track : track.kind } }, direction: options.direction || "sendrecv", currentDirection: options.direction || "sendrecv" };
                    this.senders.push(sender); this.transceivers.push(transceiver); return transceiver;
                }
                getSenders() { return this.senders; } getTransceivers() { return this.transceivers; } getReceivers() { return []; } async getStats() { return new Map(); }
                async createOffer() { return { type: "offer", sdp: "test-offer" }; } async setLocalDescription(d) { this.localDescription = d; } async setRemoteDescription(d) { this.remoteDescription = d; }
                async addIceCandidate() {} close() { this.iceConnectionState = "closed"; }
            };
        }
        // A microphone exists, so the voice bar shows no device warning.
        Object.defineProperty(navigator, "mediaDevices", { configurable: true, value: { enumerateDevices: async () => [{ kind: "audioinput", deviceId: "mic", label: "Mic" }], getUserMedia: async () => { if (!voice) throw new Error("not needed"); return (window.__micContext ||= new AudioContext()).createMediaStreamDestination().stream; }, addEventListener() {}, removeEventListener() {} } });
        window.go = { main: { App: new Proxy({}, { get(_target, method) { return async (...args) => {
            if (method === "GetSettings") return { language: "en", onboarding_done: true, alpha_dismissed: "test", bookmarks: [], ...extraSettings };
            if (["ListTabs", "GetPermissions", "ListStreamsForTab"].includes(method)) return [];
            if (["IdentityInfo", "GetAvatar", "GetMediaLimitsForTab"].includes(method)) return {};
            if (["Connected", "IsGuest", "GamingOverlayAvailable"].includes(method)) return false;
            if (["ClientVersion", "ClientVersionShort"].includes(method)) return "test";
            if (method === "ChatPinsForTab") return { pins: [] };
            // The latency button shows the ping_ms of this answer (connection-quality.js).
            if (method === "GetClientInfoForTab") return { client_id: clientID, ping_ms: pingMs };
            if (method === "GetICEServersForTab") return [];
            if (method === "MediaE2EEStatusForTab") return { supported: true, principal: "self", device: "dev-self", client_id: clientID };
            if (method === "SendMediaKeyForTab") return { state: "accepted" };
            if (method === "ConversationForTab") return { conversations: [] };
            if (method === "SubscribeChannelsForTab") { for (const fn of window.__events.subscriptions || []) fn(JSON.stringify({ channel_ids: args[1] })); return ""; }
            return "";
        }; } }) } };
    }, { extraSettings: { ...data.settings.defaults, ...data.settings.changed }, pingMs: data.connection.latency_ms, clientID: data.self.client_id, voice });
    await page.goto("/");
    await page.waitForFunction(() => !!window.__noxaShell && !!window.__noxaChat);

    // The link card only accepts an inline JPEG. Make one once and keep it as a file.
    if (!existsSync(here("link-thumb.jpg"))) {
        const jpeg = await page.evaluate(() => {
            const c = Object.assign(document.createElement("canvas"), { width: 320, height: 180 }), g = c.getContext("2d");
            const sky = g.createLinearGradient(0, 0, 0, 180); sky.addColorStop(0, "#123a5c"); sky.addColorStop(1, "#e08a4a");
            g.fillStyle = sky; g.fillRect(0, 0, 320, 180);
            g.fillStyle = "#0b1c2a"; g.beginPath(); g.moveTo(0, 180); g.lineTo(90, 70); g.lineTo(150, 130); g.lineTo(220, 50); g.lineTo(320, 180); g.fill();
            g.fillStyle = "#ffe9b0"; g.beginPath(); g.arc(255, 45, 16, 0, 7); g.fill();
            return c.toDataURL("image/jpeg", 0.85).split(",")[1];
        });
        writeFileSync(here("link-thumb.jpg"), Buffer.from(jpeg, "base64"));
    }
    const thumb = "data:image/jpeg;base64," + readFileSync(here("link-thumb.jpg")).toString("base64");

    await page.evaluate(({ data, thumb, selfChannel }) => {
        const v = window.__noxa;
        const names = Object.fromEntries(data.members.map(m => [m.unique_id, m.name]));
        const history = data.messages.map(m => ({ id: m.id, from_unique_id: m.author, from_nickname: names[m.author], body: m.text, sent_at: m.sent_at,
            reactions: m.reactions, reply_to_id: m.reply_to_id, enc_verified: true, enc_mode: "server" })).reverse(); // newest first
        const preview = data.messages.find(m => m.link_preview).link_preview;
        window.go.main.App = new Proxy(window.go.main.App, { get(target, key) {
            if (key === "ChatHistoryForTab") return async (_tab, channel, before) => ({ messages: channel === data.open_channel_id && !before ? history : [] });
            if (key === "YouTubePreviewForTab") return async () => ({ title: preview.title, author: preview.description, thumbnail: thumb });
            return target[key];
        } });
        const me = data.members.find(m => m.unique_id === data.self.unique_id);
        Object.assign(v.state, { activeTabID: data.server.tab_id, myClientID: me.client_id, myUniqueID: me.unique_id, myNickname: me.name,
            myChannelID: selfChannel, lastConnect: { addr: data.server.address } });
        v.showWorkspace(false);
        const members = data.members.map(m => m.unique_id === me.unique_id ? { ...m, voice_channel_id: selfChannel } : m);
        const client = m => ({ client_id: m.client_id, unique_id: m.unique_id, nickname: m.name, channel_id: m.voice_channel_id,
            status: m.status === "away" ? "away" : "", is_speaking: m.voice === "speaking", self_muted: m.voice === "muted", self_deafened: m.voice === "deafened" });
        const snapshot = { unassigned_clients: members.filter(m => !m.voice_channel_id).map(client), root_channels: data.channels.map(c => ({ ChannelID: c.id, Name: c.name, Topic: c.topic || "", TextOnly: c.kind === "text",
            clients: members.filter(m => m.voice_channel_id === c.id).map(client) })) };
        for (const callback of window.__events.snapshot) callback(JSON.stringify(snapshot));
        for (const callback of window.__events.tab_update || []) callback([{ id: data.server.tab_id, active: true, connected: true, addr: data.server.name, nickname: me.name }]);
        // Tests mark the connection as up the same way (tests/workflows.spec.js).
        const pill = document.getElementById("conn-pill"); pill.textContent = data.server.address; pill.classList.add("up");
        // The app starts this sampler on every connect (main-connect.js). It asks GetClientInfoForTab and un-hides #voice-latency.
        v.startQualitySampler();
        v.setDetailsOpen(true);
    }, { data, thumb, selfChannel });
    await expect(page.locator("#voice-latency")).toHaveText(data.connection.latency_ms + " ms");
    await expect(page.locator("#window-controls button")).toHaveCount(3);
    if (voice) await expect(page.locator("#voice-status")).toHaveText("Voice connected");

    await page.locator(`#text-channels [data-chid="${data.open_channel_id}"]`).click();
    await expect(page.locator('#chat-log .msg[data-msg-id="30"]')).toBeVisible();
    await expect(page.locator(".youtube-title")).toHaveText(data.messages.find(m => m.link_preview).link_preview.title);
    await expect(page.locator(".youtube-preview img").first()).toBeVisible();
    await page.evaluate(() => document.fonts.ready);
    expect(await page.evaluate(() => document.fonts.check('14px "Outfit Variable"')), "Outfit must be loaded").toBe(true);
    expect(await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue("--bg").trim()), "default dark theme").toBe("#03070a");
    await page.evaluate(voice => { if (!voice) document.getElementById("sidebar-scroll").scrollTop = 0; const log = document.getElementById("chat-log"); log.scrollTop = log.scrollHeight; }, voice);
    await page.mouse.move(640, 60);
    await page.waitForTimeout(voice ? 1500 : 500);
}

test("reference chat screen", async ({ page, context }) => {
    await openScreen(page, context, false);

    // The messages that carry the special content must be fully inside the chat log.
    const special = [data.messages.find(m => m.link_preview), data.messages.find(m => m.text.includes("\n")), data.messages.find(m => m.text.includes("😀")),
        data.messages.find(m => m.reactions), data.messages.find(m => m.reply_to_id)].map(m => m.id);
    const rows = await page.evaluate(() => { const log = document.getElementById("chat-log").getBoundingClientRect();
        return [...document.querySelectorAll("#chat-log .msg[data-msg-id]")].map(el => { const r = el.getBoundingClientRect();
            return { id: Number(el.dataset.msgId), y: Math.round(r.y), height: Math.round(r.height), fully_visible: r.top >= log.top - 8 && r.bottom <= log.bottom /* 8px: a row may lose part of its empty top padding */, partly_visible: r.bottom > log.top && r.top < log.bottom }; }); });
    await page.screenshot({ path: here("chat-1280x800.png") });
    for (const id of special) expect(rows.find(row => row.id === id)?.fully_visible, `message ${id} is fully visible: ${JSON.stringify(rows.slice(-8))}`).toBe(true);

    // ---- measurements for tokens.md ------------------------------------------------
    const cdp = await context.newCDPSession(page);
    const { root } = await cdp.send("DOM.getDocument");
    await cdp.send("CSS.enable");
    const platformFonts = async selector => {
        const { nodeId } = await cdp.send("DOM.querySelector", { nodeId: root.nodeId, selector });
        return nodeId ? (await cdp.send("CSS.getPlatformFontsForNode", { nodeId })).fonts.map(f => `${f.familyName} (${f.glyphCount} glyphs${f.isCustomFont ? ", bundled web font" : ", system font"})`) : null;
    };
    const emojiID = special[2], reactID = special[3];
    const fontsUsed = {
        message_text: await platformFonts(`.msg[data-msg-id="30"] .msg-text`),
        emoji_message_text: await platformFonts(`.msg[data-msg-id="${emojiID}"] .msg-text`),
        reaction_chip: await platformFonts(`.msg[data-msg-id="${reactID}"] .react-chip`),
        timestamp: await platformFonts(`.msg[data-msg-id="30"] .msg-timestamp`),
        server_name: await platformFonts("#server-name"),
        top_bar_wordmark: await platformFonts("#topbar .topbar-wordmark"),
        chat_title: await platformFonts("#chat-head-title"),
        search_key_cap: await platformFonts("#quick-switch-open kbd, #quick-switch-open .mono"),
    };

    const selectors = {
        regions: { window: "#app", top_bar: "#topbar", menu_bar: "#menubar", server_tabs: "#server-tabs", sidebar: "#sidebar", sidebar_server_header: "#server-name", sidebar_scroll_area: "#sidebar-scroll",
            voice_channel_tree: "#channel-tree", text_channel_list: "#text-channels", voice_bar: "#voice-bar", sidebar_resize_grip: "#sidebar-resize", center: "#center", chat_header: "#chat-head",
            workspace_tabs: "#center-tabs", conversation_tabs: "#pm-tabs", chat_log: "#chat-log", composer_row: "#chat-input-row", composer_text: "#chat-text", composer_send: "#chat-send",
            details_panel: "#details", details_heading: "#member-heading", room_hero_image: ".room-hero", room_overview: "#room-overview", member_list_online: ".room-members:last-of-type" },
        elements: { body: "body", message_row: '.msg[data-msg-id="30"]', message_avatar: '.msg[data-msg-id="30"] .msg-avatar', message_author: '.msg[data-msg-id="30"] .msg-from', message_author_self: ".msg.own .msg-from",
            message_time: '.msg[data-msg-id="30"] .msg-time', message_timestamp: '.msg[data-msg-id="30"] .msg-timestamp', message_lock_icon: '.msg[data-msg-id="30"] .msg-lock', message_text: '.msg[data-msg-id="30"] .msg-text',
            message_text_multiline: `.msg[data-msg-id="${special[1]}"] .msg-text`, message_row_multiline: `.msg[data-msg-id="${special[1]}"]`, message_row_link: `.msg[data-msg-id="${special[0]}"]`, message_row_reaction: `.msg[data-msg-id="${reactID}"]`,
            reply_quote: ".msg-quote", reaction_row: `.msg[data-msg-id="${reactID}"] .msg-reacts`, reaction_chip: ".react-chip", link: "#chat-log .md-link",
            link_card: ".youtube-preview", link_card_image_box: ".youtube-preview > :first-child", link_card_image: ".youtube-preview img", link_card_info: ".youtube-info", link_card_provider: ".youtube-provider",
            link_card_title: ".youtube-title", link_card_author: ".youtube-author", link_card_domain: ".youtube-domain",
            server_name: "#server-name", server_summary: "#server-summary", server_icon: "#server-icon", section_heading_channels: "#channels-heading", section_heading_voice: "#voice-heading", section_heading_text: "#text-heading",
            direct_messages_row: "#direct-messages", voice_channel_row: "#channel-tree .channel", voice_channel_name: "#channel-tree .ch-name", voice_channel_count: "#channel-tree .ch-count",
            tree_member_row: "#channel-tree .client", tree_member_avatar: "#channel-tree .client .avatar", tree_member_name: "#channel-tree .client-name", tree_member_row_away: "#channel-tree .client.away",
            presence_dot_online: '.presence-dot:not([data-presence="away"])', presence_dot_away: '.presence-dot[data-presence="away"]',
            text_channel_row: `#text-channels [data-chid="12"]`, text_channel_row_selected: `#text-channels [data-chid="${data.open_channel_id}"]`, text_channel_name: `#text-channels [data-chid="12"] .ch-name`,
            text_channel_name_selected: `#text-channels [data-chid="${data.open_channel_id}"] .ch-name`, text_channel_icon: `#text-channels [data-chid="12"] .ch-icon`,
            voice_self_name: "#voice-self", voice_button: "#voice-mute", chat_title: "#chat-head-title", chat_topic: "#chat-topic", workspace_tab_selected: "#tab-chat", workspace_tab: "#tab-files",
            conversation_tab_selected: "#chat-conversation-0", composer_scope_select: "#chat-scope", composer_button: "#chat-emoji",
            details_room_name: ".room-name", details_room_topic: ".room-topic", details_action_button: ".room-action", member_section_heading: ".room-members h4", member_row: ".room-member",
            member_avatar: ".room-member .avatar", member_name: ".room-member-name", member_state: ".room-member-state", member_microphone_icon: ".room-microphone", top_bar_wordmark: "#topbar .topbar-wordmark", top_bar_logo: "#topbar .topbar-brand img", details_toggle_tab: "#details-toggle", message_avatar_self: ".msg.own .msg-avatar", voice_bar_avatar: "#voice-self .avatar, #voice-self :first-child", details_close_button: "#details-close", notification_button: "#notif-bell",
            menu_item: "#menubar .menu-item", server_tab: "#server-tabs button", search_button: "#quick-switch-open" },
    };
    const measured = await page.evaluate(selectors => {
        const hex = value => value.replace(/rgba?\(([^)]+)\)/g, (_all, inner) => { const [r, g, b, a] = inner.split(/[,/ ]+/).filter(Boolean).map(Number);
            const h = "#" + [r, g, b].map(n => Math.round(n).toString(16).padStart(2, "0")).join(""); return a === undefined || a === 1 ? h : a === 0 ? "transparent" : `${h} at ${Math.round(a * 100)}% alpha`; });
        const box = el => { const r = el.getBoundingClientRect(); return { x: +r.x.toFixed(1), y: +r.y.toFixed(1), width: +r.width.toFixed(1), height: +r.height.toFixed(1) }; };
        const props = ["color", "backgroundColor", "fontFamily", "fontSize", "fontWeight", "lineHeight", "letterSpacing", "textTransform", "padding", "margin", "gap", "borderRadius", "border", "borderTop", "borderBottom", "borderLeft", "borderRight", "boxShadow", "opacity", "display", "whiteSpace"];
        const style = el => { const s = getComputedStyle(el), out = {}; for (const p of props) { const value = hex(s[p]); if (!["normal", "none", "0px", "1", ""].includes(value) && !/^0px none/.test(value)) out[p] = value; } return out; };
        const out = { regions: {}, elements: {} };
        for (const [name, selector] of Object.entries(selectors.regions)) { const el = document.querySelector(selector); out.regions[name] = el ? { selector, ...box(el), style: style(el) } : { selector, missing: true }; }
        for (const [name, selector] of Object.entries(selectors.elements)) { const el = document.querySelector(selector); out.elements[name] = el ? { selector, box: box(el), style: style(el) } : { selector, missing: true }; }
        // Every custom property declared on :root by the app's style sheets, with its live value.
        const names = new Set();
        const walk = rules => { for (const rule of rules) { if (rule.cssRules?.length) walk(rule.cssRules); if (rule.style && /(^|,)\s*(:root|html|body)\s*(,|$)/.test(rule.selectorText || "")) for (const p of rule.style) if (p.startsWith("--")) names.add(p); } };
        for (const sheet of document.styleSheets) { try { walk(sheet.cssRules); } catch { /* cross-origin */ } }
        const root = getComputedStyle(document.documentElement), body = getComputedStyle(document.body);
        out.css_variables = Object.fromEntries([...names].sort().map(n => [n, (body.getPropertyValue(n) || root.getPropertyValue(n)).trim()]));
        out.root_font_size = root.fontSize;
        out.loaded_fonts = [...document.fonts].filter(f => f.status === "loaded").map(f => `${f.family} ${f.weight} ${f.style} ${f.unicodeRange.slice(0, 40)}`);
        const log = document.getElementById("chat-log"), text = document.getElementById("chat-text");
        out.chat_log_scroll = { clientHeight: log.clientHeight, scrollHeight: log.scrollHeight, scrollbar_width_px: log.offsetWidth - log.clientWidth, style: style(log), scrollbarWidth: getComputedStyle(log).scrollbarWidth, scrollbarColor: hex(getComputedStyle(log).scrollbarColor), overflowY: getComputedStyle(log).overflowY };
        const thumb = getComputedStyle(log, "::-webkit-scrollbar-thumb"), bar = getComputedStyle(log, "::-webkit-scrollbar");
        out.chat_log_scroll.scrollbar = { width: bar.width, thumb_color: hex(thumb.backgroundColor), thumb_radius: thumb.borderRadius, thumb_min_height: thumb.minHeight, track_color: hex(getComputedStyle(log, "::-webkit-scrollbar-track").backgroundColor) };
        const row = getComputedStyle(document.querySelector('.msg[data-msg-id="30"]'));
        out.message_row_grid = { gridTemplateColumns: row.gridTemplateColumns, gridTemplateRows: row.gridTemplateRows, columnGap: row.columnGap, rowGap: row.rowGap };
        const floating = document.elementFromPoint(985, 421)?.closest("button, [role=button], a") || document.elementFromPoint(985, 421);
        out.floating_button = floating ? { id: floating.id, className: String(floating.className), label: floating.getAttribute("aria-label") || floating.title, parent: floating.parentElement?.id, box: box(floating), style: style(floating) } : null;
        out.composer_placeholder = { text: text.placeholder, color: hex(getComputedStyle(text, "::placeholder").color) };
        return out;
    }, selectors);
    measured.message_rows = rows;
    measured.fonts_used_by_chromium = fontsUsed;

    // Hover states: read them, and keep a second screenshot of the hovered message.
    const hoverStyle = selector => page.evaluate(selector => { const el = document.querySelector(selector), s = getComputedStyle(el); return { backgroundColor: s.backgroundColor, color: s.color, borderRadius: s.borderRadius }; }, selector);
    const hoverRow = `.msg[data-msg-id="${special[2]}"]`;
    measured.hover = { message_row_before: await hoverStyle(hoverRow) };
    await page.locator(`${hoverRow} .msg-text`).hover();
    await page.waitForTimeout(400);
    measured.hover.message_row_hover = await hoverStyle(hoverRow);
    measured.hover.message_actions = await page.evaluate(selector => { const el = document.querySelector(selector + " .msg-actions"), r = el.getBoundingClientRect(), s = getComputedStyle(el);
        return { visible: el.checkVisibility({ opacityProperty: true, visibilityProperty: true }), x: r.x, y: r.y, width: r.width, height: r.height, backgroundColor: s.backgroundColor, border: s.border, borderRadius: s.borderRadius, buttons: el.querySelectorAll("button").length }; }, hoverRow);
    await page.screenshot({ path: here("chat-hover-1280x800.png") });
    // A third picture: the plain one-line rows further up, for row rhythm.
    await page.mouse.move(640, 60);
    await page.evaluate(() => { const log = document.getElementById("chat-log"); log.scrollTop = log.scrollHeight - log.clientHeight - 560; log.dispatchEvent(new Event("scroll")); });
    await page.waitForTimeout(500);
    await page.screenshot({ path: here("chat-plain-rows-1280x800.png") });
    await page.evaluate(() => { const log = document.getElementById("chat-log"); log.scrollTop = log.scrollHeight; });
    measured.hover.text_channel_row_before = await hoverStyle('#text-channels [data-chid="12"]');
    await page.locator('#text-channels [data-chid="12"]').hover();
    await page.waitForTimeout(400);
    measured.hover.text_channel_row_hover = await hoverStyle('#text-channels [data-chid="12"]');
    measured.hover.member_row_before = await hoverStyle(".room-member");
    await page.locator(".room-member").first().hover();
    await page.waitForTimeout(400);
    measured.hover.member_row_hover = await hoverStyle(".room-member");
    await page.mouse.move(640, 60);
    await page.waitForTimeout(300);
    measured.top_bar_and_voice_bar = { text_channel_only: await barDetails(page) };
    measured.icons = { "chat-1280x800.png": await collectIcons(page) };
    await page.locator(`${hoverRow} .msg-text`).hover();
    await page.waitForTimeout(400);
    measured.icons["chat-hover-1280x800.png (message tool bar only)"] = (await collectIcons(page)).filter(i => i.region === "message tool bar");
    // Window buttons and latency button: hover colours.
    measured.hover.window_buttons = {};
    for (const action of ["minimise", "maximise", "close"]) {
        const selector = `#window-controls [data-window-action="${action}"]`;
        const before = await hoverStyle(selector);
        await page.locator(selector).hover();
        await page.waitForTimeout(300);
        measured.hover.window_buttons[action] = { before, hover: await hoverStyle(selector) };
    }
    measured.hover.latency_before = await hoverStyle("#voice-latency");
    await page.locator("#voice-latency").hover();
    await page.waitForTimeout(300);
    measured.hover.latency_hover = await hoverStyle("#voice-latency");
    writeFileSync(here("measurements.json"), JSON.stringify(measured, null, 2) + "\n");
});

test("reference chat screen, voice connected", async ({ page, context }) => {
    await openScreen(page, context, true);
    await page.screenshot({ path: here("chat-voice-1280x800.png") });
    const measured = JSON.parse(readFileSync(here("measurements.json"), "utf8"));
    measured.top_bar_and_voice_bar.voice_connected = await barDetails(page);
    measured.icons["chat-voice-1280x800.png"] = await collectIcons(page);
    measured.voice_state = await page.evaluate(() => ({
        member_indicators: [...document.querySelectorAll(".member-media-indicator")].map(e => ({ client: e.dataset.mediaClient, state: e.dataset.state, hidden: e.hidden, label: e.title })),
        chat_header_count: document.getElementById("channel-member-count")?.textContent,
    }));
    writeFileSync(here("measurements.json"), JSON.stringify(measured, null, 2) + "\n");
    exportIcons(measured.icons);
});

const toHex = `value => value.replace(/rgba?\\(([^)]+)\\)/g, (_all, inner) => { const [r, g, b, a] = inner.split(/[,/ ]+/).filter(Boolean).map(Number);
    const h = "#" + [r, g, b].map(n => Math.round(n).toString(16).padStart(2, "0")).join(""); return a === undefined || a === 1 ? h : a === 0 ? "transparent" : h + " at " + Math.round(a * 100) + "% alpha"; })`;

// Every control in the top bar tools and the voice bar card: text, box and style.
function barDetails(page) {
    return page.evaluate(toHexSource => {
        const hex = (0, eval)(toHexSource);
        const describe = el => { const r = el.getBoundingClientRect(), s = getComputedStyle(el);
            return { id: el.id || undefined, class: String(el.className?.baseVal ?? el.className) || undefined, label: el.getAttribute("aria-label") || el.title || undefined, text: el.innerText?.trim().slice(0, 60) || undefined,
                x: +r.x.toFixed(1), y: +r.y.toFixed(1), width: +r.width.toFixed(1), height: +r.height.toFixed(1), color: hex(s.color), background: hex(s.backgroundColor), border: hex(s.border) || undefined,
                borderRadius: s.borderRadius, font: `${s.fontWeight} ${s.fontSize} ${s.fontFamily}`, letterSpacing: s.letterSpacing, padding: s.padding, quality: el.dataset.quality, state: el.dataset.state }; };
        const visible = el => el.checkVisibility({ opacityProperty: true, visibilityProperty: true }) && el.getBoundingClientRect().width > 0;
        const list = selector => [...document.querySelectorAll(selector)].filter(visible).map(describe);
        const latency = document.getElementById("voice-latency"), dot = getComputedStyle(latency, "::before");
        return {
            top_bar_tools: list("#topbar .topbar-tools > *, #window-controls button"),
            latency_dot: { width: dot.width, height: dot.height, background: hex(dot.backgroundColor), boxShadow: hex(dot.boxShadow), borderRadius: dot.borderRadius, marginRight: dot.marginRight },
            latency_title: latency.title, latency_label: latency.getAttribute("aria-label"),
            voice_bar: describe(document.getElementById("voice-bar")),
            voice_bar_parts: list("#voice-bar button, #voice-bar [role=status], #voice-bar .status-icon, #voice-bar #voice-self, #voice-bar #voice-context, #voice-bar #voice-shortcut-hint, #voice-bar summary"),
            sidebar_rows: list("#channel-tree .channel, #channel-tree .client, #text-channels .text-channel"),
            sidebar_scroll_top: document.getElementById("sidebar-scroll").scrollTop,
        };
    }, toHex);
}

// Every icon a user can see right now: inline SVG, images, and single symbols used as icons.
function collectIcons(page) {
    return page.evaluate(toHexSource => {
        const hex = (0, eval)(toHexSource);
        const regions = [["window buttons", "#window-controls"], ["message tool bar", ".msg-actions"], ["top bar", "#topbar"], ["voice bar", "#voice-bar"], ["sidebar", "#sidebar"], ["chat header", "#chat-head"],
            ["Chat / Files tab row", "#center-tabs"], ["conversation tab strip", "#pm-tabs"], ["composer", "#chat-input-row"], ["chat log", "#chat-log"], ["right panel (member list)", "#details"]];
        const seen = el => { const r = el.getBoundingClientRect(); if (r.width < 1 || r.height < 1 || r.right < 0 || r.bottom < 0 || r.left > innerWidth || r.top > innerHeight) return false;
            if (!el.checkVisibility({ opacityProperty: true, visibilityProperty: true })) return false;
            const hit = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2); return !!hit && (el.contains(hit) || hit.contains(el)); };
        const base = el => { const r = el.getBoundingClientRect(), owner = el.closest("button, summary, [role=button], [role=treeitem], [role=img], [role=status], [title], [aria-label]");
            let opacity = 1; for (let n = el; n; n = n.parentElement) opacity *= Number(getComputedStyle(n).opacity);
            return { region: (regions.find(([, selector]) => el.closest(selector)) || ["other"])[0], owner: owner ? `${owner.id ? "#" + owner.id : owner.tagName.toLowerCase() + (owner.classList[0] ? "." + owner.classList[0] : "")}` : "",
                label: owner ? (owner.getAttribute("aria-label") || owner.title || owner.innerText || "").trim().replace(/\s+/g, " ").slice(0, 70) : "", x: +r.x.toFixed(1), y: +r.y.toFixed(1), width: +r.width.toFixed(1), height: +r.height.toFixed(1),
                color: hex(getComputedStyle(el).color), opacity: +opacity.toFixed(2) }; };
        const out = [];
        for (const el of document.querySelectorAll("svg")) if (seen(el)) { const s = getComputedStyle(el);
            out.push({ kind: "svg", ...base(el), viewBox: el.getAttribute("viewBox"), strokeWidth: s.strokeWidth, attributes: Object.fromEntries([...el.attributes].filter(a => !["class", "aria-hidden"].includes(a.name)).map(a => [a.name, a.value])), markup: el.innerHTML }); }
        for (const el of document.querySelectorAll("img")) if (seen(el)) out.push({ kind: "image", ...base(el), src: el.getAttribute("src").slice(0, 80), natural: `${el.naturalWidth}x${el.naturalHeight}` });
        for (const el of document.querySelectorAll("#app button, #app span, #app summary, #app kbd")) { const text = el.textContent.trim();
            if (el.childElementCount || !text || [...text].length > 2 || /^[\p{L}\p{N}]+$/u.test(text) || !seen(el)) continue;
            out.push({ kind: "text symbol", ...base(el), text, font: `${getComputedStyle(el).fontSize} ${getComputedStyle(el).fontFamily}` }); }
        return out.sort((a, b) => regions.findIndex(r => r[0] === a.region) - regions.findIndex(r => r[0] === b.region) || a.y - b.y || a.x - b.x);
    }, toHex);
}

// Writes icons/<name>.svg with the path data copied from the source files, and names every collected icon.
function exportIcons(icons) {
    const src = name => readFileSync(here("../../../client/frontend/" + name), "utf8");
    const normal = markup => markup.replace(/<(\w+)([^>]*?)\s*\/>/g, "<$1$2></$1>").replace(/\s+/g, " ").trim();
    const sources = [];
    for (const [, name, markup] of src("src/icons.js").matchAll(/^\s{4}(\w+): '(.*)',$/gm)) sources.push({ name, file: "client/frontend/src/icons.js", export: `icon("${name}")`, markup,
        open: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">' });
    for (const [, name, markup] of src("src/window-controls.js").matchAll(/^\s{8}(\w+): '(.*)',$/gm)) sources.push({ name: "window-" + name, file: "client/frontend/src/window-controls.js", export: `shapes.${name}`, markup,
        open: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1">' });
    mkdirSync(here("icons"), { recursive: true });
    const used = new Map();
    let other = 0;
    for (const list of Object.values(icons)) for (const item of list) {
        if (item.kind !== "svg") continue;
        let source = sources.find(s => normal(s.markup) === normal(item.markup));
        if (!source) { // not from a shared table: keep the markup the page had, and say so
            source = { name: `inline-${++other}`, file: "inline in the page (see icons.md)", export: "", markup: item.markup, open: `<svg xmlns="http://www.w3.org/2000/svg" ${Object.entries(item.attributes).map(([k, v]) => `${k}="${v}"`).join(" ")}>` };
            sources.push(source);
        }
        item.name = source.name; item.source = source.file; item.export = source.export;
        used.set(source.name, source);
    }
    for (const name of ["window-restore"]) used.set(name, sources.find(s => s.name === name)); // drawn when the window is maximised
    // The page colours the slash of some "off" icons through a CSS class; a file on its own needs the same values written out.
for (const source of used.values()) writeFileSync(here(`icons/${source.name}.svg`), `${source.open}${source.markup.replaceAll('class="icon-off-slash"', 'stroke="#ff8294" stroke-width="2"')}</svg>\n`);
    copyFileSync(here("../../../client/frontend/public/branding/logo.png"), here("icons/logo.png"));
    writeFileSync(here("icons/index.json"), JSON.stringify({ about: "Made by capture.spec.mjs. One entry per icon seen in a picture; name is the file icons/<name>.svg.", icons }, null, 2) + "\n");
}
