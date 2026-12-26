# Design tokens for the reference chat screen

All numbers on this page were read from the rendered page in the capture run
(`capture.spec.mjs`, Chromium, 1280x800, device scale factor 1, default dark theme
"OLED Midnight"). They are not guesses. The raw numbers are in `measurements.json`.
Sizes are in CSS pixels. At scale factor 1, one CSS pixel is one screen pixel.

The root font size is 14px. The CSS uses `rem`, so many sizes are fractions (for
example 0.8rem = 11.2px).

Sources in the repository:

- `client/frontend/src/style.css` (base variables and layout)
- `client/frontend/src/midnight.css` (the default dark theme, message rows, link card)
- `client/frontend/src/scrollbars.css`, `chat-tabs.css`, `workspace.css`, `client-usability.css`
- `DESIGN.md` in the repository root, section "Connected workspace - OLED Midnight"

## 1. Colours

These are the CSS variables on `:root` with their live values.

| Variable | Hex | Role |
|---|---|---|
| `--bg` | `#03070a` | Window background and the centre column (chat) |
| `--bg-raised` | `#070d12` | Top bar, left sidebar, right panel. Also the **message hover** background |
| `--bg-panel` | `#0c141c` | Cards and inputs: composer box, voice bar card, link card, reaction chip, reply quote chip, search button |
| `--bg-hover` | `#13222c` | Hover background of sidebar rows and buttons; resting background of the bell button |
| `--border` | `#20313e` | All 1px lines: between columns, under headers, around cards and chips |
| `--text` | `#edf4f8` | Main text: message text, author names, headings, selected rows |
| `--text-dim` | `#b5c4d1` | Second level text: channel names, topic, menu items, icons |
| `--text-faint` | `#8a9dad` | Third level text: timestamps, section headings, member state, placeholder, `#` icon |
| `--accent` | `#34d9ef` | Cyan: own author name, links, selected tab text and its 2px underline, send icon, focus ring |
| `--accent-dim` | `#0b2833` | **Selected row** background in the sidebar (the open channel) |
| `--border-accent` | `#34d9ef` | Accent border: focused inputs, hovered and active icon buttons |
| `--danger` | `#ff8294` | Errors and destructive actions |
| `--warn` | `#f2c078` | Warnings and the "away" presence dot |
| `--shadow` | `0 12px 36px #0007` | Shadow of menus and popups (none is open in the picture) |

Other colours that are not variables:

| Hex | Role |
|---|---|
| `#58d68d` | Presence dot "online" |
| `#f2c078` | Presence dot "away" (same as `--warn`) |
| `#101820` | Letter on a message avatar and on a sidebar avatar |
| `#091016` | Letter on a member avatar in the right panel |
| `#70b7f5`, `#aa92e8`, `#73c590`, `#ec91b3`, `#efb36f` | Avatar background palette. The colour is picked from the member's `unique_id` (rule in `chat-data.json`, `avatar_rule`) |
| `#bd905e` | Own avatar in the voice bar card (a darker mix of the palette colour), with a `#ffffff` letter |
| `#020405` | Background behind the link card picture |

## 2. Fonts

| Use | CSS family | Font file |
|---|---|---|
| All text on this screen, also the "noXa" wordmark and the channel title (checked: Chromium drew them with Outfit) | `"Outfit Variable", sans-serif` (`--font-body`) | `client/frontend/node_modules/@fontsource-variable/outfit/files/outfit-latin-wght-normal.woff2` (and `outfit-latin-ext-wght-normal.woff2` for letters such as ž or ő) |
| **Not used by any text on this screen.** The CSS uses it on the login screen and in dialog headings | `"Sora Variable", sans-serif` (`--font-display`) | `client/frontend/node_modules/@fontsource-variable/sora/files/sora-latin-wght-normal.woff2` |
| The key cap `Ctrl K` in the search button (checked), and code in messages | `"JetBrains Mono Variable"` (`--font-mono`) | `client/frontend/node_modules/@fontsource-variable/jetbrains-mono/files/jetbrains-mono-latin-wght-normal.woff2` |

Facts about the fonts:

- The three fonts are variable fonts (one file holds all weights: Outfit 100-900, Sora and JetBrains Mono 100-800).
- They come from the npm packages `@fontsource-variable/*` (see `client/frontend/package.json`). Vite bundles them into the app. The files are **not** checked in under `client/`. They exist after `npm install`. Each package has its licence file (`LICENSE`, SIL Open Font License).
- One Outfit file is checked in: `website/public/assets/fonts/outfit-latin-variable.woff2` (used by the website).
- The files are WOFF2. A Rust toolkit that cannot read WOFF2 needs the TTF version of the same fonts (Outfit, Sora and JetBrains Mono are all on Google Fonts under the same licence).
- The weights used on this screen are 400, 500, 600, 650 and 700.
- **Emoji are not in the bundled fonts.** Chromium took them from the system font **Segoe UI Emoji** (colour emoji on Windows). The arrow `↪` in the reply chip came from Segoe UI Symbol. A spike must bring or find its own colour emoji font.

## 3. Text styles

Font family is Outfit Variable everywhere in this table. "normal" line height means the CSS does not set one; the box height shows what Chromium used.

| Text | Size | Weight | Line height | Colour | Other |
|---|---|---|---|---|---|
| Message text | 14px | 400 | 23.1px | `#edf4f8` |  |
| Message author name | 14px | 600 | normal (box is 18px high) | `#edf4f8` |  |
| Message author name, own messages | 14px | 600 | normal (box is 18px high) | `#34d9ef` |  |
| Message timestamp | 11.2px | 400 | 16px | `#8a9dad` |  |
| Avatar letter in a message | 14px | 600 | normal (box is 32px high) | `#101820` |  |
| Reply quote chip ("↪ Daniel:") | 12px | 400 | 19.8px | `#b5c4d1` |  |
| Reaction chip | 11.9px | 400 | normal (box is 28px high) | `#edf4f8` |  |
| Link in a message | 14px | 400 | 23.1px | `#34d9ef` | underline: 1px dotted #34d9ef |
| Link card: provider line | 10.9px | 400 | 18px | `#b5c4d1` |  |
| Link card: title | 14.6px | 700 | 19.7px | `#edf4f8` |  |
| Link card: author line | 12.2px | 400 | 20.1px | `#b5c4d1` |  |
| Link card: site line | 10.9px | 400 | 18px | `#8a9dad` |  |
| Chat header: channel name | 19.6px | 650 | normal (box is 25px high) | `#edf4f8` |  |
| Chat header: topic | 13px | 400 | normal (box is 16px high) | `#b5c4d1` |  |
| Chat / Files tab | 14px | 500 | normal (box is 43px high) | `#b5c4d1` |  |
| Conversation tab (# general) | 12px | 400 | normal (box is 25px high) | `#edf4f8` |  |
| Sidebar: server name | 15.4px | 600 | normal (box is 25px high) | `#edf4f8` |  |
| Sidebar: "6 online" | 12px | 400 | normal (box is 15px high) | `#b5c4d1` |  |
| Sidebar: section heading (Direct, Voice, Text) | 11px | 600 | normal (box is 14px high) | `#8a9dad` | letter spacing 0.5px |
| Sidebar: voice channel name | 14px | 500 | normal (box is 18px high) | `#b5c4d1` |  |
| Sidebar: member count of a voice channel | 11.9px | 400 | normal (box is 15px high) | `#b5c4d1` |  |
| Sidebar: member name in the tree | 14px | 400 | normal (box is 18px high) | `#b5c4d1` | opacity 0.6 |
| Sidebar: text channel name | 13.5px | 500 | normal (box is 18px high) | `#b5c4d1` |  |
| Sidebar: text channel name, selected | 13.5px | 500 | normal (box is 18px high) | `#edf4f8` |  |
| Right panel: heading "Room details" | 13.3px | 600 | normal (box is 16px high) | `#edf4f8` |  |
| Right panel: room name | 21.7px | 700 | normal (box is 28px high) | `#edf4f8` | letter spacing -0.5px |
| Right panel: room topic | 12.3px | 400 | 18.5px | `#b5c4d1` |  |
| Right panel: section heading "Online (6)" | 12.9px | 700 | normal (box is 16px high) | `#edf4f8` |  |
| Right panel: member name | 14px | 600 | normal (box is 18px high) | `#edf4f8` |  |
| Right panel: member state line | 11.2px | 400 | normal (box is 14px high) | `#8a9dad` |  |
| Composer text | 14px | 400 | 19.6px | `#edf4f8` |  |
| Menu bar item | 13.3px | 400 | normal (box is 26px high) | `#b5c4d1` |  |
| Search button text | 12px | 500 | normal (box is 30px high) | `#b5c4d1` |  |

More text facts:

- The author name is shown with a colon after it ("Mia:").
- The timestamp is "HH:MM" in 24 hour form. A small shield icon (14x14, colour `#b5c4d1` at 70% opacity) follows it with a 6px gap.
- Message text wraps at the text column width. A line break in the text makes a new line; the line height stays 23.1px (two lines = 46.2px).
- Member names in the sidebar tree are drawn at 60% opacity when the member is away; online members use full opacity.
- Placeholder text of the composer ("Message general…"): `#8a9dad`.

## 4. Sizes, spacing and corner radii

"-" means none (zero).

| Part | Size (w x h) | Padding | Margin | Gap | Radius | Background | Border | Note |
|---|---|---|---|---|---|---|---|---|
| Top bar | 1280 x 44 | - | - | - | - | `#070d12` | bottom `1px solid #20313e` |  |
| Left sidebar | 290 x 756 | - | - | - | - | `#070d12` | right `1px solid #20313e` | width can be dragged from 220 to 420; 290 is the default |
| Voice bar card | 269 x 195 | 12px | 10px | 8px | 12px | `#0c141c` | `1px solid #20313e` |  |
| Centre column | 710 x 756 | - | - | - | - | `#03070a` | none |  |
| Chat header | 710 x 76 | 14px 20px | - | 12px | - | none | bottom `1px solid #20313e` |  |
| Chat / Files tab row | 710 x 44 | 0px 18px | - | 2px | - | none | bottom `1px solid #20313e` |  |
| Chat / Files tab, selected | 86.7 x 43 | 10px 14px | - | 8px | 7px 7px 0px 0px | none | bottom `2px solid #34d9ef` |  |
| Conversation tab strip | 682 x 47 | - | 7px 14px 0px | 4px | - | none | none |  |
| Chat log | 710 x 496.4 | 18px 24px | - | - | - | none | none | scrolls; the bottom is pinned to the newest message |
| Message row, one line of text | 656 x 69.1 | 11px 2px | 2px 0px | 6px 12px | 8px | none | none | grid: avatar column, then 12px, then text column |
| Message row, two lines of text | 656 x 92.2 | 11px 2px | 2px 0px | 6px 12px | 8px | none | none |  |
| Message row with reactions | 656 x 109.1 | 11px 2px | 2px 0px | 6px 12px | 8px | none | none |  |
| Message row with link card | 656 x 204.9 | 11px 2px | 2px 0px | 6px 12px | 8px | none | none |  |
| Message avatar | 32 x 32 | - | - | - | 50% | `#ec91b3` | none | circle |
| Reply quote chip | 64.3 x 19.8 | 0px 6px | 0px 6px 0px 0px | - | 3px | `#0c141c` | left `2px solid #8a9dad` | inside the text line |
| Reaction row | 598 x 34 | 3px 0px | 0px 0px 0px 8px | 6px | - | none | none |  |
| Reaction chip | 45.2 x 28 | 3px 9px | - | 4px | 999px | `#0c141c` | `1px solid #20313e` | pill |
| Link card | 484.8 x 119.8 | - | 12px 0px 4px | - | 12px | `#0c141c` | `1px solid #20313e` | width is min(544px, 80% of the text column) |
| Link card picture | 202.8 x 114 | - | - | - | - | none | none | 16:9, 42% of the card width |
| Link card text block | 280 x 117.8 | 12px | - | 6px | - | none | none |  |
| Composer box | 674 x 55.6 | 8px | 12px 18px 18px | 4px | 12px | `#0c141c` | `1px solid #20313e` |  |
| Composer text field | 303 x 37.6 | 8px | - | - | 4px | none | `1px solid transparent` | one line high; grows with more lines |
| Composer scope select | 121 x 36 | 8px | - | - | 4px | `#0c141c` | `1px solid #20313e` |  |
| Composer icon button | 32 x 36 | 5px | - | - | 4px | none | none |  |
| Send button | 32 x 36 | 5px | - | - | 4px | none | none |  |
| Sidebar: voice channel row | 273 x 30 | 4px 8px | - | 7px | 4px | none | left `1px solid transparent` |  |
| Sidebar: member row in the tree | 248 x 36 | 4px 7px | 0px 0px 0px 6px | 8px | 4px | none | none |  |
| Sidebar: member avatar | 26 x 26 | - | - | - | 50% | `#ec91b3` | none | circle |
| Sidebar: presence dot, online | 10 x 10 | - | - | - | 50% | `#58d68d` | `2px solid #0c141c` |  |
| Sidebar: presence dot, away | 10 x 10 | - | - | - | 50% | `#f2c078` | `2px solid #0c141c` | a dark inset shadow cuts a moon shape |
| Sidebar: text channel row | 273 x 30 | 4px 8px | - | 8px | 4px | none | none |  |
| Sidebar: text channel row, selected | 273 x 30 | 4px 8px | - | 8px | 4px | `#0b2833` | none |  |
| Sidebar: Messages row | 273 x 30 | 4px 8px | - | 8px | 6px | none | none |  |
| Right panel | 280 x 756 | 0px 16px 16px | - | - | - | `#070d12` | left `1px solid #20313e` |  |
| Right panel: room picture | 273 x 110 | - | 0px -16px 20px | - | - | none | none |  |
| Right panel: action button | 75 x 38 | 1px 6px | - | - | 9px | `#0c141c` | `1px solid #20313e` |  |
| Right panel: member row | 241 x 51 | 8px 0px | - | 10px | - | none | none |  |
| Right panel: member avatar | 34 x 34 | - | - | - | 50% | `#73c590` | `1px solid #20313e` | circle |
| Search button (at x 829.3, y 6.5) | 202.7 x 30 | 5px 9px | - | 8px | 8px | `#0c141c` | `1px solid #20313e` |  |
| Bell button (at x 1113, y 7.5) | 28 x 28 | - | - | - | 4px | `#13222c` | `1px solid #20313e` |  |

Layout rules worth knowing:

- Three columns: left sidebar 290px, right panel 280px, the centre column takes the rest (710px at 1280). The top bar is 44px high and spans the whole width.
- Message row: it is a grid. 2px left padding, a 34px avatar column (the 32px avatar starts at its left edge), a 12px column gap, then the text. So the avatar starts 2px and the text starts 48px from the left edge of the row. Author and time sit side by side in the first grid row, also 12px apart. The row has 11px padding above and below and 2px margin above and below, so one-line rows repeat every 71px (69px row + 2px collapsed margin).
- Inside a row: the header line (author, time) is 18px high, then a 6px row gap, then the text.
- The chat log has 18px padding at the top and bottom and 24px left and right. Rows are 656px wide when the scrollbar shows.
- Avatar sizes: 32px in messages and in the voice bar card, 26px in the sidebar tree, 34px in the right panel.
- Composer: the outer box is 55.6px high (8px padding, 1px border, 36-37.6px controls). It sits 18px from the bottom and 18px from the sides of the centre column.

Heights of the last message rows (y is the top edge in the window; the chat log shows y from 218 to 714):

| Message id | y | Height | In view |
|---|---|---|---|
| 23 | -72 | 69 | no |
| 24 | -1 | 69 | no |
| 25 | 70 | 69 | no |
| 26 | 141 | 69 | no |
| 27 | 212 | 205 | yes |
| 28 | 419 | 92 | yes |
| 29 | 513 | 109 | yes |
| 30 | 625 | 69 | yes |

So four messages are in view in `chat-1280x800.png`. Seven or eight one-line rows fit when no tall row is in view (see `chat-plain-rows-1280x800.png`).

## 5. Scrollbar

From `client/frontend/src/scrollbars.css`, checked on the page:

- Width: **6px** (also the height of a horizontal bar). No arrow buttons.
- Track: transparent.
- Thumb: `#8a9dad` (`--text-faint`) at 35% opacity, fully round ends (radius 999px), minimum length 28px.
- Thumb when the pointer is over it: `#8a9dad` at 55% opacity. Thumb while dragged: `#34d9ef` (`--accent`).
- The scrollbar takes space: the chat log content is 6px narrower when it shows.

## 6. Hover and selected states

| State | What changes | Measured |
|---|---|---|
| Pointer over a message row | Background of the whole row (radius 8px) | from none to `#070d12` (`--bg-raised`) |
| Pointer over a message row | A small tool bar appears at the top right of the row | 160 x 28px, 6 icon buttons, background `#0c141c`, border `1px solid #20313e`, radius 7px. Its right edge is 6px inside the row and its top is 10px above the row top (see `chat-hover-1280x800.png`) |
| Pointer over a sidebar text channel row | Background and text colour | background from none to `#13222c` (`--bg-hover`), text from `#b5c4d1` to `#edf4f8` |
| Selected (open) text channel row | Background and text colour | background `#0b2833` (`--accent-dim`), text `#edf4f8` |
| Selected Chat / Files tab | Text colour and underline | text `#34d9ef`, 2px bottom border `#34d9ef` |
| Selected conversation tab (`# general`) | Border | a thin cyan border, radius 7px (read from the picture, not measured) |
| Pointer over a member row in the right panel | Nothing | no background change |
| Own messages | Author name colour | `#34d9ef` instead of `#edf4f8` |

For spike task (d) the required part is the message row background. The tool bar is optional.

## 7. Regions and their bounding boxes at 1280x800

x and y are the top left corner, in pixels from the top left of the window.

| Region | CSS selector | x | y | width | height |
|---|---|---|---|---|---|
| Whole window | `#app` | 0 | 0 | 1280 | 800 |
| Top bar (logo, menu, server tabs, search, bell) | `#topbar` | 0 | 0 | 1280 | 44 |
| Menu bar inside the top bar | `#menubar` | 82.8 | 0 | 334.3 | 43 |
| Server tabs inside the top bar | `#server-tabs` | 417.2 | 0 | 347.2 | 43 |
| Left sidebar (server and channels) | `#sidebar` | 0 | 44 | 290 | 756 |
| Server name in the sidebar header | `#server-name` | 58 | 58.5 | 171 | 25 |
| Scrolling part of the sidebar | `#sidebar-scroll` | 0 | 120 | 289 | 465 |
| Voice channel tree with members | `#channel-tree` | 0 | 234 | 289 | 203 |
| Text channel list | `#text-channels` | 8 | 473 | 273 | 90 |
| Voice bar card (own user and voice buttons) | `#voice-bar` | 10 | 595 | 269 | 195 |
| Sidebar resize grip (invisible) | `#sidebar-resize` | 285 | 44 | 7 | 756 |
| Centre column | `#center` | 290 | 44 | 710 | 756 |
| Chat header (channel name and topic) | `#chat-head` | 290 | 44 | 710 | 76 |
| Chat / Files tab row | `#center-tabs` | 290 | 120 | 710 | 44 |
| Conversation tab strip (# general) | `#pm-tabs` | 304 | 171 | 682 | 47 |
| Chat log (scrolls) | `#chat-log` | 290 | 218 | 710 | 496.4 |
| Message composer (rounded box) | `#chat-input-row` | 308 | 726.4 | 674 | 55.6 |
| Composer text field | `#chat-text` | 442 | 735.4 | 303 | 37.6 |
| Send button | `#chat-send` | 941 | 736.2 | 32 | 36 |
| Right panel (room details and member list) | `#details` | 1000 | 44 | 280 | 756 |
| Right panel heading | `#member-heading` | 1017 | 64.5 | 77.6 | 16 |
| Room picture | `.room-hero` | 1001 | 102 | 273 | 110 |
| Room overview (name, topic, actions, members) | `#room-overview` | 1017 | 102 | 241 | 657.5 |
| Member list section "Online (6)" | `.room-members:last-of-type` | 1017 | 407.5 | 241 | 352 |
| Top bar logo picture | `#topbar .topbar-brand img` | 12 | 10.5 | 22 | 22 |
| Top bar wordmark "noXa" | `#topbar .topbar-wordmark` | 42 | 12.5 | 32.8 | 18 |
| "Room details" toggle tab (people icon on the edge between chat and right panel; background `#0b2833`, icon `#34d9ef`, radius 6px on the left side) | `#details-toggle` | 970 | 406 | 30 | 32 |

## 8. Top bar tools: latency button and window buttons

The right end of the top bar holds, from left to right (same in both pictures):

| Part | CSS selector | x | y | width | height |
|---|---|---|---|---|---|
| "ALPHA" badge | `#alpha-badge` | 772.3 | 11.5 | 48 | 20 |
| Search button | `#quick-switch-open` | 829.3 | 6.5 | 202.7 | 30 |
| Latency button | `#voice-latency` | 1041 | 9.5 | 63 | 24 |
| Bell button | `#notif-bell` | 1113 | 7.5 | 28 | 28 |
| Window buttons (group) | `#window-controls` | 1154 | 4 | 126 | 35 |
| Minimise | `#window-controls [data-window-action="minimise"]` | 1154 | 4 | 42 | 35 |
| Maximise | `#window-controls [data-window-action="maximise"]` | 1196 | 4 | 42 | 35 |
| Close | `#window-controls [data-window-action="close"]` | 1238 | 4 | 42 | 35 |

"ALPHA" badge: text `#f2c078`, 9px, weight 500, upper case, 1px border `#20313e`, pill shape, no background.

### Latency button

It shows the round trip time to the server. It is visible whenever the client is
connected and a value exists, with or without voice. The app asks for the value
every 5 seconds (`client/frontend/src/connection-quality.js`).

| Property | Value |
|---|---|
| Text | `<number> ms`, for example `24 ms`. No decimals |
| Text before the first value | `— ms` (with the grey dot) |
| Text when the value is older than 15 seconds | `24 ms · stale` (with the grey dot) |
| Font | JetBrains Mono Variable, 12px (0.8571rem), weight 400 |
| Text colour | `#b5c4d1` for every quality level |
| Layout | a 7px round dot, a 6px gap, then the text. Padding 4px, radius 6px, no border, no background |
| Box at 1280x800 with "24 ms" | x 1041, y 9.5, 63 x 24 |
| Pointer over it | background `#13222c`, text colour unchanged |
| Click | opens the server information dialog |
| Tooltip | "Server round-trip latency, good. Sampled just now. Open server information." |

Dot colour by quality level:

| Level | Rule | Dot | Glow |
|---|---|---|---|
| good | below 100 ms | `#54dfac` | `0 0 8px` of `#54dfac` at 40% opacity |
| fair | 100 to 249 ms | `#f2c078` (`--warn`) | none |
| poor | 250 ms and more | `#ff8294` (`--danger`) | none |
| waiting or stale | no fresh value | `#8a9dad` (`--text-faint`) | none |

Only "good" was rendered and measured. The other three rows are read from
`client/frontend/src/midnight.css` (lines 282-286).

### Window buttons

The Windows client has no native title bar. The page draws the three buttons
itself (`client/frontend/src/window-controls.js` and `window-controls.css`) when
the runtime reports the platform "windows". On other systems the native title
bar stays and the page draws no buttons.

| Property | Value |
|---|---|
| Button size | 42 x 35 (CSS: 42px wide, stretched to the tools row, at least 32px high). 36px wide when the window is narrower than 900px |
| Icon | 12 x 12, drawn in a 16 x 16 view box, stroke 1px, no fill, colour `#b5c4d1` |
| Shape | no radius, no border, no background, no gap between the buttons |
| Pointer over minimise or maximise | background `#13222c`, icon `#edf4f8` |
| Pressed minimise or maximise | background `#20313e` |
| Pointer over close, and pressed close | background `#c42b1c`, icon `#ffffff` |
| Keyboard focus | 2px outline `#34d9ef`, 3px inside the button |

Behaviour:

- Minimise minimises the window. Maximise toggles between maximised and normal; while maximised its icon is the "restore" icon (`icons/window-restore.svg`).
- Close asks the app to quit through the normal close path, so "close to tray" still works.
- The top bar is the drag area of the window: the logo and the empty part of the server tab row. Buttons and menus in the top bar do not drag.
- A double click on the drag area toggles maximise.
- Before login and in compact mode the top bar is hidden. Then a 36px caption bar (background `#070d12`, text "noXa" in `#b5c4d1`, 11.2px) holds the same buttons. It is not in the pictures.

## 9. What changes when voice is connected (`chat-voice-1280x800.png`)

The top bar does not change: the latency button is the same in both states.

Voice bar card:

| Part | Text channel only | Voice connected |
|---|---|---|
| Card box | x 10, y 595, 269 x 195 | x 10, y 554, 269 x 236 |
| Status line under the name | "crew.example:9987 · Not in a voice channel" | "crew.example:9987 · Lobby" |
| Status icons right of that line (16px icons in 24px boxes) | server (`#75d6a6`), phone-off (`#b5c4d1`) | server (`#75d6a6`), phone (`#b5c4d1`, "Voice connected"), phone (`#b5c4d1`, "Connected, waiting for audio"), lock (`#34d9ef`, encryption ready) |
| Camera button icon | 55% opacity (disabled outside voice) | full opacity |
| Leave bar | not there | "Leave voice channel": x 23, y 747, 243 x 30, background `#8a2635`, border `1px solid #b43d50`, radius 7px, text and icon `#ff8294`, 12.6px |

Sidebar:

| Part | Text channel only | Voice connected |
|---|---|---|
| Voice channel row "Lobby" | text `#b5c4d1`, no background, count 4 | own channel: background `#0b2833`, 3px left border `#34d9ef`, text `#edf4f8`, speaker icon `#34d9ef`, count 5 |
| Own row in the tree | not there | "Daniel (you)" with a microphone icon at the right |
| Other members of the own channel | no mark | a small cyan ring at the right (10px, 2px border `#34d9ef`, one quarter open). It means "Exchanging encryption keys…" and turns in the real app |
| Linked chat row "Lobby" in the text list | no background, speaker mark `#8a9dad` | background `#34d9ef` at 9% opacity, speaker mark `#34d9ef` |
| Sidebar scroll | at the top | scrolled down by 26px, and a 6px scrollbar shows, so rows are 267px wide instead of 273px |
| Text channel row "screenshots" | visible | hidden behind the taller voice bar card |

Chat header: "0 in voice" becomes "5 in voice".

Right panel: the member order changes (Daniel is now first, because he is in a voice channel). The section "In voice (0)" stays empty, because it counts the open text channel.
