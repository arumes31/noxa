# Reference screen for the Rust UI spikes

We want to rebuild the desktop UI as a native Rust UI. Three toolkits will be
compared. Every spike builds the **same screen with the same data**, so the
results can be put side by side. This folder is that shared reference.

The screen is the main window with a text channel open: channel sidebar on the
left, chat log and message composer in the middle, member list on the right.

## What is in this folder

| File | What it is |
|---|---|
| `chat-1280x800.png` | **The reference picture.** Today's UI (web frontend in Chromium), 1280x800, default dark theme. |
| `chat-voice-1280x800.png` | **Second reference picture.** The same screen after the user joined the voice channel "Lobby" and voice is connected. |
| `chat-hover-1280x800.png` | The same screen with the pointer over one message (hover background and the small tool bar). |
| `chat-plain-rows-1280x800.png` | The same screen scrolled up a little. It shows seven plain one-line messages, to compare the row rhythm. |
| `chat-data.json` | The exact data on the screen: channels, members, 30 messages, the link card, UI texts, and the rule to make 10,000 messages. |
| `link-thumb.jpg` | The picture of the link card (320x180 JPEG, drawn by the capture script, not a real video thumbnail). |
| `tokens.md` | Design tokens: colours, fonts, text sizes, spacing, radii, scrollbar, hover and selected colours, and the bounding box of every region. Section 8: latency button and window buttons. Section 9: what changes when voice is connected. |
| `icons.md` | Every icon in the pictures: where it is, size, colour, source. Also the things that look like icons but are text or CSS. |
| `icons/` | The icon artwork: one SVG file per icon with the path data copied from the app source, `logo.png`, and `index.json` (every icon in every picture with position, size and colour). |
| `measurements.json` | The raw numbers behind `tokens.md`, as read from the page. Look here when `tokens.md` does not list something. |
| `capture.spec.mjs`, `playwright.config.mjs` | The throwaway script that made all of the above. Not part of the test suite. |

## How the picture was made

The script loads the real frontend (`client/frontend`) in Chromium, the same way
the Playwright suite in `client/frontend/tests` does: the native Go calls are
replaced by a stub. The stub is the one from `tests/virtual-log.spec.js` with a few more answers, and the
`test` object comes from `tests/fixtures.js` (it fails the run on any browser
error). The script then seeds the app from `chat-data.json` through the normal
paths (server snapshot event, chat history call, link preview call), opens the
text channel by clicking it, checks the result, takes the pictures and measures
the page.

Command (PowerShell, from the repository root):

```powershell
cd client\frontend
& "C:\Program Files\nodejs\node.exe" node_modules/@playwright/test/cli.js test --config ../../rust/spikes/reference/playwright.config.mjs
```

The same in Git Bash:

```sh
cd client/frontend
"/c/Program Files/nodejs/node.exe" node_modules/@playwright/test/cli.js test --config ../../rust/spikes/reference/playwright.config.mjs
```

Notes on the run:

- It needs `client/frontend/node_modules` (already installed) and Playwright's Chromium.
- It starts its own Vite dev server on `127.0.0.1:12391` and stops it at the end. If that port is taken, set `REFERENCE_PORT` to a free one.
- It overwrites the four PNG files, `measurements.json` and the `icons/` folder. It keeps `link-thumb.jpg` if the file exists. `tokens.md` and `icons.md` were built once from `measurements.json` and `icons/index.json`; update them if the numbers change.
- It blocks every request that does not go to `127.0.0.1`, so nothing is loaded from the internet.
- Fixed for a stable picture: clock `2026-12-18T20:00:00Z`, time zone UTC, locale en-GB, device scale factor 1, reduced motion.
- Playwright hides scrollbars in headless mode. The config turns that off, because the app draws its own thin scrollbar and the spikes must copy it.
- It was run on Windows 11. Emoji come from the system font (Segoe UI Emoji), so a run on another system shows other emoji glyphs.

## What the picture shows, and what it does not

Shown:

- 30 messages from 6 authors are loaded in the channel `general`. The chat log is scrolled to the end.
- A message with a link and a **link preview card** (message 27).
- A **multi-line** message (message 28, two lines).
- A message with **emoji**, one with a skin tone: 👍🏽 😀 (message 29).
- A message with **reactions**: 👍 3 and 🎉 1 (also message 29).
- A **reply**: message 30 quotes message 28 (the chip "↪ Daniel:").
- Top bar, complete: logo and wordmark, menu, server tab, ALPHA badge, search button, **latency button ("24 ms" with a green dot)**, bell, and the **three window buttons** (minimise, maximise, close). The Windows client has no native title bar; the page draws these buttons itself, so they are part of the screen.
- Sidebar: one voice channel with four members (online, away, muted, deafened), then the text list: the linked chat of the voice channel and two text channels, the open one selected.
- Member list on the right: six members with avatars and a state line.

Different from the request, because the real UI works that way:

1. **Only four messages are in view, not about thirty.** At the default density a one-line message row is 69px high and the chat log is 496px high. Seven or eight plain rows fit; the four rows at the end are taller (link card, two lines, reactions). All 30 messages are loaded and can be scrolled. `chat-plain-rows-1280x800.png` shows seven plain rows.
2. **The link preview card is the YouTube card.** The app shows inline cards only for YouTube, X and video portal links. For any other link the preview is a popup that appears while the pointer is over the link, so it cannot be part of a still picture with a free pointer. The card has a provider line, a title, an author line and the site name. It has no description field. In `chat-data.json` the author line is stored as `description`.
3. **No offline members.** The app lists only connected members. The right panel has the sections "In voice" and "Online"; there is no offline section anywhere. The picture shows the states that exist: online, away, muted, deafened.
4. **Avatars are letters on a colour.** No member has an avatar image. The colour rule is in `chat-data.json` (`avatar_rule`).
5. **Emoji and reactions are on the same message.** This was needed so that all special messages fit in the chat log at once.
6. **One setting is not the default:** the push-to-talk key is set to F8. All other settings are the app defaults from `client/settings.go` (theme midnight, font Outfit, size 14, effects on; they are listed in `chat-data.json`, `settings`). With no key the voice bar shows a three-line orange warning that pushes the text channel list out of view at this window height.
7. **The voice bar card is part of the screen.** It is in today's main window, so it is in the pictures and the spikes must draw it with its real icons.

8. **The voice picture is connected, but not fully settled.** There is no server and no other client, so no audio flows and nobody sends encryption keys. The voice bar therefore says "Connected, waiting for audio", and the four other members of the voice channel show a small cyan ring ("Exchanging encryption keys…"). In a real call the ring goes away after a moment. Nobody is shown as speaking.
9. **In the voice picture the text channel "screenshots" is hidden.** The voice bar is 41px taller with the red leave bar, and the sidebar scrolls. This is what the app does at 800px height.
10. **The latency button is not a voice feature.** It shows whenever the client is connected to a server, so it is in both pictures. The capture stubs the call the app uses for it (`GetClientInfoForTab`, answer `ping_ms: 24`) and starts the app's own sampler, as a real connect does.
11. **The window buttons need one stub answer:** the runtime reports the platform "windows", as the real Windows client does. The "restore" icon (maximised window) is not in a picture; its file is in `icons/`.
12. **The server name in the sidebar is the app default "noXa"**, because no server information is stubbed.

Nothing in the pictures was edited after the capture.

## The spike task

Every toolkit must implement the same four things.

**(a) The screen, with static data.** Build the window at 1280x800 from
`chat-data.json`, using `tokens.md` for colours, fonts and sizes. Must match the
reference: the three columns and the top bar, the sidebar rows with the selected
channel, the chat header and tab rows, the message rows (avatar, author, time,
text, link, link card with picture, two-line text, emoji, reaction chips, reply
chip), the composer, and the member list.

Rules for task (a):

- **Icons must be the real ones.** Load the artwork from `icons/` and draw every icon listed in `icons.md` at its size and colour. Placeholders are not allowed. The symbols that are text or CSS in the app (section 6 of `icons.md`) must be drawn too.
- **The top bar must be complete:** logo, wordmark, menu items, server tab, ALPHA badge, search button with the key cap, the latency button with its dot, the bell, and the three window buttons. Sizes, colours and positions are in `tokens.md`, sections 7 and 8.
- **The window buttons must work** (minimise, maximise and restore, close) and must show their hover colours. The top bar must drag the window.
- The voice bar card must have its real icons and buttons. Its buttons do not need to do anything.
- Build the first state (`chat-1280x800.png`). The voice state (`chat-voice-1280x800.png`) is a bonus; it shows which parts of the top bar and voice bar change.

Also in the picture and easy to miss: the small "Room details" tab with a people icon on the edge between the chat log and the right panel (30x32px at x 970, y 406). It is the real toggle button of the right panel.

**(b) 10,000 messages with smooth scrolling.** Build the message list with the
rule in `chat-data.json` (`scaling_rule`) with N = 10000. The chat log must
start at the end, scroll smoothly with the mouse wheel and by dragging the
scrollbar, and show the 6px scrollbar from `tokens.md`.

**(c) Typing and sending.** Typing in the composer shows the text. Pressing
Enter adds a new message at the end of the chat log (author: Daniel, time: now)
and clears the composer. The log scrolls to the new message.

**(d) Hover.** Moving the pointer over a message row gives the row the hover
background (`#070d12`, radius 8px). The row loses it when the pointer leaves.
The small tool bar in `chat-hover-1280x800.png` is optional.

## What every spike must report

Use the same list, in this order, so the three reports can be compared.

1. **Screenshot** at 1280x800 of the same state as `chat-1280x800.png` (30 messages, scrolled to the end, pointer outside the chat log). Scale factor 1. The top bar with latency and window buttons and all icons must be in it.
2. **Private memory in MB**, idle, with 30 messages. Read it after the window has been still for 10 seconds.
3. **Private memory in MB**, idle, with 10,000 messages. Same way. Say how it was measured (for example Task Manager "Memory (private working set)" or `Get-Process ... | Select PrivateMemorySize64`), and use the same way for both numbers.
4. **Is text selectable?** Can the user select message text with the mouse and copy it? Across more than one message?
5. **Do emoji render in colour?** Including the skin tone emoji 👍🏽 as one glyph. Say which emoji font is used and whether it is bundled.
6. **What a screen reader sees.** Does the toolkit give an accessibility tree (UI Automation on Windows)? Check with Narrator or Accessibility Insights: are the messages, the channel list, the member list and the composer there, with names and roles?
7. **Binary size** of a release build (`cargo build --release`), in MB. Say if it was stripped and which extra files must ship with it (fonts, DLLs).
8. **Lines of code** written for the spike (Rust only, without generated code and without the data file).

Also write down anything the toolkit could not do, or could only do with a workaround.

## Added 2026-12-25: (e) no Windows title bar

The window has no OS title bar. Minimize, maximize/restore and close are
drawn in the app's own top bar and must work. The rest of the top bar drags
the window, a double-click maximizes or restores it, and the edges still
resize it. Report as item 9: which of these work, whether Windows snap
(screen edges, Win+arrow keys, the Windows 11 snap-layout flyout on the
maximize button) works, whether the window keeps its shadow and rounded
corners, and what the toolkit needed for it.
