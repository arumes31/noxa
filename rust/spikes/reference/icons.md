# Icon inventory for the reference screen

Every icon that can be seen in the reference pictures is listed here, with its
place, size, colour and source. The artwork is exported to `icons/`, one SVG
file per icon, so the Rust spikes load the same shapes. The path data in the
files is copied from the source files by `capture.spec.mjs`; it is not redrawn.

The machine readable form of this page is `icons/index.json` (one entry per icon
per picture, with position, size, colour, opacity and file name).

## 1. How the app draws its icons

- Almost all icons come from one table: `client/frontend/src/icons.js`, function `icon(name)`.
- They are outline icons in a 24 x 24 view box: no fill, stroke 1.7, round line caps, round line joins.
- The stroke colour is `currentColor`. An icon has the text colour of the element it sits in. That is why the same icon has different colours in different places.
- The drawn size is set by CSS, from 12px to 20px. The stroke scales with the icon: at 20px a 1.7 stroke is about 1.4px on screen, at 14px about 1px.
- Two icons have a red slash: `headphonesOff` and `phoneOff`. In the page the slash has the CSS class `icon-off-slash` (`stroke: #ff8294; stroke-width: 2`, from `client/frontend/src/workspace.css`). In the exported files the class is replaced by these two values, so the files look right on their own. `micOff` and `cameraOff` have their slash in the normal stroke colour.
- The window buttons are a separate small set in `client/frontend/src/window-controls.js`: 16 x 16 view box, stroke 1, plain line caps, drawn at 12px.
- `client/frontend/src/channel-icon-ui.js` and `client/frontend/src/role-icons.js` draw **no icon on this screen**. The first is the dialog for uploading a custom channel picture (no channel in the data has one). The second draws role badges, which show in the role list and in dialogs, not in these pictures.

## 2. Exported files

38 SVG files and one PNG.

| File | Source | Name in the source | View box | Stroke | Drawn at | Used in |
|---|---|---|---|---|---|---|
| `icons/attach.svg` | `client/frontend/src/icons.js` | `icon("attach")` | 0 0 24 24 | 1.7px | 20px | composer |
| `icons/bell.svg` | `client/frontend/src/icons.js` | `icon("bell")` | 0 0 24 24 | 1.7px | 16px | top bar |
| `icons/bookmark.svg` | `client/frontend/src/icons.js` | `icon("bookmark")` | 0 0 24 24 | 1.7px | 20px | chat header |
| `icons/cameraOff.svg` | `client/frontend/src/icons.js` | `icon("cameraOff")` | 0 0 24 24 | 1.7px | 20px | voice bar |
| `icons/chat.svg` | `client/frontend/src/icons.js` | `icon("chat")` | 0 0 24 24 | 1.7px | 20px | Chat / Files tab row; right panel (member list) |
| `icons/chevron.svg` | `client/frontend/src/icons.js` | `icon("chevron")` | 0 0 24 24 | 1.7px | 12px, 14px, 16px | sidebar; conversation tab strip |
| `icons/close.svg` | `client/frontend/src/icons.js` | `icon("close")` | 0 0 24 24 | 1.7px | 20px | right panel (member list) |
| `icons/copy.svg` | `client/frontend/src/icons.js` | `icon("copy")` | 0 0 24 24 | 1.7px | 16px | message tool bar |
| `icons/disconnect.svg` | `client/frontend/src/icons.js` | `icon("disconnect")` | 0 0 24 24 | 1.7px | 20px | voice bar |
| `icons/file.svg` | `client/frontend/src/icons.js` | `icon("file")` | 0 0 24 24 | 1.7px | 20px | Chat / Files tab row; right panel (member list) |
| `icons/hash.svg` | `client/frontend/src/icons.js` | `icon("hash")` | 0 0 24 24 | 1.7px | 14px | sidebar |
| `icons/headphones.svg` | `client/frontend/src/icons.js` | `icon("headphones")` | 0 0 24 24 | 1.7px | 20px | voice bar |
| `icons/headphonesOff.svg` | `client/frontend/src/icons.js` | `icon("headphonesOff")` | 0 0 24 24 | 1.7px | 16px | sidebar |
| `icons/lock.svg` | `client/frontend/src/icons.js` | `icon("lock")` | 0 0 24 24 | 1.7px | 16px | voice bar |
| `icons/messages.svg` | `client/frontend/src/icons.js` | `icon("messages")` | 0 0 24 24 | 1.7px | 16px | sidebar |
| `icons/mic.svg` | `client/frontend/src/icons.js` | `icon("mic")` | 0 0 24 24 | 1.7px | 16px, 20px | voice bar; composer; right panel (member list); sidebar |
| `icons/micOff.svg` | `client/frontend/src/icons.js` | `icon("micOff")` | 0 0 24 24 | 1.7px | 16px, 20px | sidebar; right panel (member list) |
| `icons/more.svg` | `client/frontend/src/icons.js` | `icon("more")` | 0 0 24 24 | 1.7px | 20px | chat header |
| `icons/phone.svg` | `client/frontend/src/icons.js` | `icon("phone")` | 0 0 24 24 | 1.7px | 16px | voice bar |
| `icons/phoneOff.svg` | `client/frontend/src/icons.js` | `icon("phoneOff")` | 0 0 24 24 | 1.7px | 16px | voice bar |
| `icons/pin.svg` | `client/frontend/src/icons.js` | `icon("pin")` | 0 0 24 24 | 1.7px | 16px, 20px | right panel (member list); message tool bar |
| `icons/plus.svg` | `client/frontend/src/icons.js` | `icon("plus")` | 0 0 24 24 | 1.7px | 14px | sidebar |
| `icons/reply.svg` | `client/frontend/src/icons.js` | `icon("reply")` | 0 0 24 24 | 1.7px | 16px | message tool bar |
| `icons/screen.svg` | `client/frontend/src/icons.js` | `icon("screen")` | 0 0 24 24 | 1.7px | 20px | voice bar |
| `icons/search.svg` | `client/frontend/src/icons.js` | `icon("search")` | 0 0 24 24 | 1.7px | 14px, 16px, 20px | top bar; sidebar; chat header |
| `icons/send.svg` | `client/frontend/src/icons.js` | `icon("send")` | 0 0 24 24 | 1.7px | 20px | composer |
| `icons/server.svg` | `client/frontend/src/icons.js` | `icon("server")` | 0 0 24 24 | 1.7px | 16px | voice bar |
| `icons/settings.svg` | `client/frontend/src/icons.js` | `icon("settings")` | 0 0 24 24 | 1.7px | 20px | voice bar |
| `icons/shield.svg` | `client/frontend/src/icons.js` | `icon("shield")` | 0 0 24 24 | 1.7px | 14px | chat log |
| `icons/smile.svg` | `client/frontend/src/icons.js` | `icon("smile")` | 0 0 24 24 | 1.7px | 16px, 20px | composer; message tool bar |
| `icons/speaker.svg` | `client/frontend/src/icons.js` | `icon("speaker")` | 0 0 24 24 | 1.7px | 12px, 14px | sidebar |
| `icons/thread.svg` | `client/frontend/src/icons.js` | `icon("thread")` | 0 0 24 24 | 1.7px | 16px | message tool bar |
| `icons/transfer.svg` | `client/frontend/src/icons.js` | `icon("transfer")` | 0 0 24 24 | 1.7px | 20px | Chat / Files tab row |
| `icons/users.svg` | `client/frontend/src/icons.js` | `icon("users")` | 0 0 24 24 | 1.7px | 20px | chat header |
| `icons/window-close.svg` | `client/frontend/src/window-controls.js` | `shapes.close` | 0 0 16 16 | 1px | 12px | window buttons |
| `icons/window-maximise.svg` | `client/frontend/src/window-controls.js` | `shapes.maximise` | 0 0 16 16 | 1px | 12px | window buttons |
| `icons/window-minimise.svg` | `client/frontend/src/window-controls.js` | `shapes.minimise` | 0 0 16 16 | 1px | 12px | window buttons |
| `icons/window-restore.svg` | `client/frontend/src/window-controls.js` | `shapes.restore` | 0 0 16 16 | 1px | 12px | window buttons, only while the window is maximised (not in a picture) |
| `icons/logo.png` | `client/frontend/public/branding/logo.png` | image file | 732 x 732 pixels | - | 22px | top bar, left of the "noXa" wordmark. The sidebar server header shows the same logo artwork, larger, in a rounded square (see the picture) |

To use a file: draw it at the size from the tables below and set the stroke
colour to the colour from the tables (`currentColor` in the file).

## 3. Icons in `chat-1280x800.png`

x, y is the top left corner of the icon in the window. Size is the drawn size.

**Window buttons**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Minimise | `icons/window-minimise.svg` | 1169, 15.5 | 12 x 12 | `#b5c4d1` |
| Maximise | `icons/window-maximise.svg` | 1211, 15.5 | 12 x 12 | `#b5c4d1` |
| Close window | `icons/window-close.svg` | 1253, 15.5 | 12 x 12 | `#b5c4d1` |

**Top bar**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Connect to another server | text symbol `+` | 586.7, 5.5 | 36 x 32 | `#34d9ef` |
| Disconnect and close crew.example | text symbol `✕` | 547.7, 7.5 | 24 x 28 | `#8a9dad` |
| App logo | `icons/logo.png` | 12, 10.5 | 22 x 22 | `#edf4f8` |
| Search or jump to | `icons/search.svg` | 839.3, 13.5 | 16 x 16 | `#b5c4d1` |
| Notifications, 0 unread | `icons/bell.svg` | 1119, 13.5 | 16 x 16 | `#b5c4d1` |

**Voice bar**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Server connected | `icons/server.svg` | 217, 649 | 16 x 16 | `#75d6a6` |
| Voice disconnected | `icons/phoneOff.svg` | 246, 649 | 16 x 16 | `#b5c4d1` |
| Mute microphone | `icons/mic.svg` | 30.5, 750 | 20 x 20 | `#edf4f8` |
| Deafen | `icons/headphones.svg` | 78.5, 750 | 20 x 20 | `#edf4f8` |
| Camera off — click to turn on | `icons/cameraOff.svg` | 134.5, 750 | 20 x 20 | `#edf4f8` at 55% opacity |
| Start sharing | `icons/screen.svg` | 190.5, 750 | 20 x 20 | `#edf4f8` |
| More voice options | `icons/settings.svg` | 238.5, 750 | 20 x 20 | `#edf4f8` |

**Sidebar**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Server menu for noXa | `icons/chevron.svg` | 249, 73.5 | 16 x 16 | `#b5c4d1` |
| Messages | `icons/messages.svg` | 16, 163 | 16 x 16 | `#8a9dad` |
| Find channels, groups or people | `icons/search.svg` | 226, 212 | 14 x 14 | `#8a9dad` |
| Create channel | `icons/plus.svg` | 260, 212 | 14 x 14 | `#8a9dad` |
| channel Lobby | `icons/speaker.svg` | 36, 242 | 14 x 14 | `#8a9dad` |
| channel Lobby | `icons/chevron.svg` | 17, 243 | 12 x 12 | `#b5c4d1` |
| Microphone muted | `icons/micOff.svg` | 234, 278 | 16 x 16 | `#b5c4d1` |
| Speakers and microphone muted | `icons/headphonesOff.svg` | 258, 278 | 16 x 16 | `#b5c4d1` |
| away | text symbol `🕐` | 210.9, 278.5 | 15.1 x 15 | `#b5c4d1` |
| Microphone muted | `icons/micOff.svg` | 258, 352 | 16 x 16 | `#b5c4d1` |
| Linked chat for voice channel Lobby | `icons/hash.svg` | 16, 481 | 14 x 14 | `#8a9dad` |
| Linked chat for voice channel Lobby | `icons/speaker.svg` | 261, 482 | 12 x 12 | `#8a9dad` |
| Text channel general | `icons/hash.svg` | 16, 511 | 14 x 14 | `#8a9dad` |
| Text channel screenshots | `icons/hash.svg` | 16, 541 | 14 x 14 | `#8a9dad` |

**Chat header**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Search chat | `icons/search.svg` | 820.9, 71.5 | 20 x 20 | `#b5c4d1` |
| More channel actions | `icons/more.svg` | 854.9, 71.5 | 20 x 20 | `#b5c4d1` |
| Saved messages | `icons/bookmark.svg` | 952, 71.5 | 20 x 20 | `#edf4f8` |
| Room details | `icons/users.svg` | 975.5, 412 | 20 x 20 | `#34d9ef` |

**Chat / Files tab row**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Chat | `icons/chat.svg` | 322, 130.5 | 20 x 20 | `#34d9ef` |
| Files | `icons/file.svg` | 410.7, 130.5 | 20 x 20 | `#b5c4d1` |
| Open transfers | `icons/transfer.svg` | 956, 131.5 | 20 x 20 | `#b5c4d1` |

**Conversation tab strip**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Close # general | text symbol `✕` | 379.8, 187 | 13 x 15 | `#8a9dad` |
| All chats | `icons/chevron.svg` | 964, 187.5 | 14 x 14 | `#b5c4d1` |

**Composer**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Threads and forum | text symbol `☷` | 825, 736.2 | 36 x 36 | `#b5c4d1` |
| Create poll | text symbol `▥` | 865, 736.2 | 36 x 36 | `#b5c4d1` |
| Attach files | `icons/attach.svg` | 755, 744.2 | 20 x 20 | `#b5c4d1` |
| Record voice message | `icons/mic.svg` | 793, 744.2 | 20 x 20 | `#b5c4d1` |
| Open emoji picker | `icons/smile.svg` | 911, 744.2 | 20 x 20 | `#b5c4d1` |
| Send message | `icons/send.svg` | 947, 744.2 | 20 x 20 | `#34d9ef` |

**Chat log**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Encryption mark after the time | `icons/shield.svg` | 441.2, 225.3 | 14 x 14 | `#b5c4d1` at 70% opacity |
| Watch Second boss in five minutes on YouTube | text symbol `▶` | 446.4, 324.3 | 36 x 36 | `#ffffff` |
| Encryption mark after the time | `icons/shield.svg` | 448.4, 432.2 | 14 x 14 | `#b5c4d1` at 70% opacity |
| Encryption mark after the time | `icons/shield.svg` | 442.5, 526.4 | 14 x 14 | `#b5c4d1` at 70% opacity |
| Encryption mark after the time | `icons/shield.svg` | 433.5, 637.5 | 14 x 14 | `#b5c4d1` at 70% opacity |

**Right panel (member list)**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Close details | `icons/close.svg` | 1230, 62.5 | 20 x 20 | `#b5c4d1` |
| Chat | `icons/chat.svg` | 1044.5, 311.5 | 20 x 20 | `#edf4f8` |
| Files | `icons/file.svg` | 1127.5, 311.5 | 20 x 20 | `#edf4f8` |
| Pinned messages | `icons/pin.svg` | 1210.5, 311.5 | 20 x 20 | `#edf4f8` |
| Microphone state of a member row | `icons/mic.svg` | 1238, 469.3 | 20 x 20 | `#8a9dad` |
| Microphone state of a member row | `icons/micOff.svg` | 1238, 520.3 | 20 x 20 | `#8a9dad` |
| Microphone state of a member row | `icons/mic.svg` | 1238, 571.3 | 20 x 20 | `#8a9dad` |
| Microphone state of a member row | `icons/mic.svg` | 1238, 622.3 | 20 x 20 | `#8a9dad` |
| Microphone state of a member row | `icons/mic.svg` | 1238, 673.3 | 20 x 20 | `#8a9dad` |
| Microphone state of a member row | `icons/micOff.svg` | 1238, 724.3 | 20 x 20 | `#8a9dad` |

## 4. Icons of the message tool bar (`chat-hover-1280x800.png`)

The tool bar shows while the pointer is over a message row. Its six buttons are
about 26px wide each; the icons are 16px.

**Message tool bar**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Copy message | `icons/copy.svg` | 813, 510 | 16 x 16 | `#b5c4d1` |
| react | `icons/smile.svg` | 839, 510 | 16 x 16 | `#b5c4d1` |
| reply | `icons/reply.svg` | 865, 510 | 16 x 16 | `#b5c4d1` |
| Save message | `icons/pin.svg` | 891, 510 | 16 x 16 | `#b5c4d1` |
| Start a thread | `icons/thread.svg` | 917, 510 | 16 x 16 | `#b5c4d1` |
| pin | `icons/pin.svg` | 943, 510 | 16 x 16 | `#b5c4d1` |

The fourth button ("Save message") and the sixth ("pin") use the same pin shape in the app today.

## 5. Icons that differ in `chat-voice-1280x800.png`

All other icons are the same as in section 3. Sidebar icons sit 26px higher and
6px further left in this picture, because the sidebar is scrolled and shows a
scrollbar.

**Voice bar**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| Voice connected | `icons/phone.svg` | 182, 608 | 16 x 16 | `#b5c4d1` |
| Connected, waiting for audio | `icons/phone.svg` | 217, 608 | 16 x 16 | `#b5c4d1` |
| E2EE ready · alone in channel | `icons/lock.svg` | 246, 608 | 16 x 16 | `#34d9ef` |
| Camera off — click to turn on | `icons/cameraOff.svg` | 134.5, 710.5 | 20 x 20 | `#edf4f8` |
| Leave voice channel | `icons/disconnect.svg` | 76.1, 752 | 20 x 20 | `#ff8294` |

**Sidebar**

| Icon of | Artwork | x, y | Size | Colour |
|---|---|---|---|---|
| channel Lobby | `icons/speaker.svg` | 38, 216 | 14 x 14 | `#34d9ef` |
| channel Lobby | `icons/chevron.svg` | 19, 217 | 12 x 12 | `#edf4f8` |
| Daniel, online | `icons/mic.svg` | 252, 326 | 16 x 16 | `#b5c4d1` |
| Linked chat for voice channel Lobby, You are in this voice channel | `icons/speaker.svg` | 255, 493 | 12 x 12 | `#34d9ef` |

Gone in this picture:

- voice bar: Voice disconnected (`icons/phoneOff.svg`)
- sidebar: Text channel screenshots (`icons/hash.svg`)

## 6. Things that look like icons but are not SVG

These are drawn with text or CSS. A spike must draw them itself.

| What | Where | How the app draws it |
|---|---|---|
| `+` | top bar, after the server tab | the character "+", 20px, `#34d9ef`, in a 36 x 32 button |
| `✕` | server tab close, conversation tab close | the character U+2715, `#8a9dad`, 14px in the server tab and 11px in the conversation tab |
| `☷` and `▥` | composer: "Threads and forum" and "Create poll" | the characters U+2637 and U+25A5, 15px, `#b5c4d1`, each in a 36 x 36 button with a thin border (see the picture). Outfit has no such glyphs, so they come from a system font |
| `▶` on the link card | centre of the card picture | the character U+25B6, 16px, white, in a 36px circle: background black at 67% opacity, 1px border white at 63% opacity |
| `▶ YouTube` | first line of the link card | text; the triangle is part of the text and is red in the picture |
| `🕐` | sidebar, after the name of a member who is away | the clock emoji, 11px, from the system emoji font |
| `↪` | reply chip | the character U+21AA, part of the chip text |
| `⌄` | voice bar, right of the gear icon | the character U+2304, added by CSS to the "More voice options" button |
| Arrow of "This channel" | composer, scope select | the arrow of a native select box (drawn by the browser) |
| Presence dot | sidebar avatars | 10px circle with a 2px `#0c141c` ring: `#58d68d` online, `#f2c078` away (with a dark cut that makes a moon) |
| Latency dot | top bar, left of "24 ms" | 7px circle, colour by quality (see `tokens.md`, section 8) |
| Key exchange ring | sidebar, voice picture only, members of the own channel | 10px circle, 2px border `#34d9ef`, right quarter open |
| Server tab dot | top bar, left of "crew.example" | small green circle (connected) |
| Unread badge on the bell | top bar | hidden while the count is 0 |
| Room picture | right panel, 273 x 110 | CSS gradients and two clipped mountain shapes (`client/frontend/src/midnight.css`, `.room-hero`): sky from `#081224` to `#203347`, moon `#dcecf8`, mountains `#101d2b` and `#080f18` |
| Avatars | everywhere | a letter on a coloured circle (rule in `chat-data.json`) |
| Emoji in messages and reactions | chat log | text, from the system emoji font |

## 7. Window buttons

The three window buttons are drawn by the page (the Windows client is
frameless). They are in both pictures, at the right end of the top bar. Files:
`icons/window-minimise.svg`, `icons/window-maximise.svg`,
`icons/window-close.svg`, and `icons/window-restore.svg` for the maximised
state. Sizes, colours, hover colours and behaviour are in `tokens.md`, section 8.
