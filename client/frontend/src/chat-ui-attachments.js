import { openExternalURL } from "./external-url.js";
import { AUDIO_MIME, TEXT_MAX_B64, decodeTextPreview, previewKind } from "./attachment-preview.js";
import { setPreviewConversation } from "./preview-privacy.js";
import { fileCardText } from "./dm-model.js";
import { openChatMediaLightbox, setFullImageSource } from "./chat-media-lightbox.js";
import { inlineThumbnail } from "./image-thumbs.js";
import { mountContextMenu, closeContextMenu, contextMenuKey } from "./context-menu.js";
import { renderMarkdown } from "./markdown.js";
import { parseFileRef } from "./chat-parsers.js";
import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { copyToClipboard } from "./clipboard.js";
import { V, app, applyCustomEmoji } from "./chat-ui.js";
import { readAttachmentSaveScope, attachmentSaveScopeIsCurrent, readInlineAttachmentScope, inlineAttachmentScopeIsCurrent } from "./chat-ui-helpers.js";
import { markMentions } from "./chat-ui-mentions.js";
import { closeReactStrip } from "./chat-ui-render.js";
import { bindLinkCardHover } from "./chat-ui-link-cards.js";

const IMAGE_EXTS = ["png", "jpg", "jpeg", "gif", "webp"];
// (99) inline video. Only container formats the webview can actually decode
// are listed — a .mov would render a dead player, so it stays a download chip.
const VIDEO_EXTS = ["mp4", "webm", "ogv"];
const VIDEO_MIME = { mp4: "video/mp4", webm: "video/webm", ogv: "video/ogg" };

// (98/100) staging and inline-preview caps. Everything crosses the Wails
// bridge base64-encoded and is held in memory twice (blob + data URL), so an
// unbounded attachment takes the renderer down with it.
const ATTACH_MAX_BYTES = 25 * 1024 * 1024;
const INLINE_MAX_B64 = 8 * 1024 * 1024; // ~6 MB of media rendered inline

// attachFileRef takes the RAW capture and parses it here rather than in
// renderBody, so the file key never crosses the split boundary. The key goes
// straight into the Go call: never into textContent, an attribute or a src.
// Automatic previews share one in-flight request per (server, scope,
// storage, key): repeating one attachment in a message must not multiply the
// native download and decryption work. A small concurrency cap bounds the
// aggregate work a burst of preview references can start at once.
const PREVIEW_DOWNLOAD_CONCURRENCY = 3;
const previewDownloads = new Map();
const previewQueue = [];
let previewActive = 0;

function runPreviewDownload(task, wanted = () => true) {
    return new Promise((resolve, reject) => {
        const start = (queued = false) => {
            // A queued preview whose every requester left the view (tab or
            // server switch) never takes a download slot from current ones.
            if (queued && !wanted()) {
                resolve(null);
                previewQueue.shift()?.();
                return;
            }
            previewActive++;
            Promise.resolve().then(task).then(resolve, reject).finally(() => {
                previewActive--;
                previewQueue.shift()?.();
            });
        };
        if (previewActive < PREVIEW_DOWNLOAD_CONCURRENCY) start();
        else previewQueue.push(() => start(true));
    });
}

function sharedPreviewDownload(source, ref, isCurrent = () => true) {
    const key = source.previewKey?.(ref);
    const pending = key && previewDownloads.get(key);
    if (pending) {
        pending.waiters.add(isCurrent);
        return pending.request;
    }
    const waiters = new Set([isCurrent]);
    const request = runPreviewDownload(() => source.download(ref), () => [...waiters].some(current => current()));
    if (key) {
        const entry = { request, waiters };
        previewDownloads.set(key, entry);
        const forget = () => { if (previewDownloads.get(key) === entry) previewDownloads.delete(key); };
        request.then(forget, forget);
    }
    return request;
}

function attachFileRef(container, m, cap, source = null) {
    const ref = parseFileRef(cap);
    if (!ref.valid) {
        container.appendChild(document.createTextNode(`[file:${cap}]`));
        return;
    }
    if (!source) {
        const isDM = m.isDM || !m.channelID || m.channelID === "0" || m.channelID === 0;
        source = chatAttachmentSource(isDM ? 0 : Number(m.channelID));
    }
    const name = ref.name;
    const ext = (name.split(".").pop() || "").toLowerCase();
    const wrap = document.createElement("span");
    wrap.className = "msg-file";
    const previewIsCurrent = () => source.previewCurrent(wrap);
    const inlineImage = IMAGE_EXTS.includes(ext);
    const inlineVideo = VIDEO_EXTS.includes(ext);
    if (inlineImage || inlineVideo) {
        wrap.textContent = t(inlineVideo ? "chat.loadingVideo" : "chat.loadingImage", { name });
        sharedPreviewDownload(source, ref, previewIsCurrent).then(async (b64) => {
            // Check before touching the wrapper or constructing a renderer data
            // URL: a completed request belongs to the scope that launched it.
            if (!previewIsCurrent()) return;
            wrap.textContent = "";
            if (!b64) {
                wrap.textContent = "📎 " + name + t("desktop.unavailable");
                return;
            }
            // A data: URL costs ~4/3 of the payload again in the renderer, so
            // oversized media stays a download chip rather than wedging the
            // webview (100).
            if (b64.length > INLINE_MAX_B64) {
                wrap.appendChild(downloadChip(source, ref, name, t("chat.tooLargePreview")));
                return;
            }
            const el = inlineVideo
                ? document.createElement("video")
                : document.createElement("img");
            if (inlineVideo) {
                el.className = "msg-video";
                el.controls = true;
                el.preload = "none";
                el.src = `data:${VIDEO_MIME[ext]};base64,${b64}`;
            } else {
                el.className = "msg-img";
                el.alt = name;
                el.loading = "lazy";
                el.decoding = "async";
                const mime = `image/${ext === "jpg" ? "jpeg" : ext}`, full = `data:${mime};base64,${b64}`;
                // Any thumbnail failure keeps the full-size image.
                const thumb = await inlineThumbnail(source.previewKey?.(ref), full, mime, previewIsCurrent).catch(() => null);
                el.src = thumb || full;
                if (thumb) {
                    setFullImageSource(el, full);
                    el.addEventListener("error", () => { el.src = full; }, { once: true }); // an evicted, revoked thumbnail
                }
            }
            if (!previewIsCurrent()) return;
            el.title = inlineVideo ? name : name + t("desktop.click.to.zoom");
            wrap.appendChild(el);
            const zoom = document.createElement("button");
            zoom.className = "media-zoom";
            zoom.textContent = "⤢";
            zoom.title = t("chat.openFull", { name });
            zoom.onclick = () => { if (previewIsCurrent()) openLightbox(el); };
            wrap.appendChild(zoom);
            if (!inlineVideo) el.onclick = () => { if (previewIsCurrent()) openLightbox(el); }; // controls own the click on a video
        }).catch((err) => {
            if (!previewIsCurrent()) return;
            wrap.textContent = "";
            if (String(err).includes("too large to preview")) {
                wrap.appendChild(downloadChip(source, ref, name, t("chat.tooLargePreview")));
            } else {
                wrap.textContent = "📎 " + name + t("chat.downloadFailed");
            }
        });
    } else if (previewKind(ext) && !(ref.meta?.size > (previewKind(ext) === "text" ? TEXT_MAX_B64 * 0.75 : INLINE_MAX_B64 * 0.75))) {
        attachFilePreview(wrap, source, ref, name, ext, previewIsCurrent);
    } else {
        wrap.appendChild(downloadChip(source, ref, name, ""));
    }
    mountAttachmentMenu(wrap, source, ref, name);
    container.appendChild(wrap);
}

// (575) Audio plays inline; text and code show their first lines, expandable
// to the whole file. Decryption happens in the native layer as for images;
// text is rendered only through textContent. The download chip stays below.
// Expanded text previews by preview key, bounded so a long session does not
// grow without limit.
const expandedTextPreviews = new Set();
function rememberExpandedPreview(key) {
    expandedTextPreviews.delete(key);
    expandedTextPreviews.add(key);
    if (expandedTextPreviews.size > 200) expandedTextPreviews.delete(expandedTextPreviews.values().next().value);
}

// Recently shown text attachments (base64, at most TEXT_MAX_B64 each): a
// refreshed row renders them again without another download.
const textPreviewCache = new Map();
function rememberTextPreview(key, b64) {
    textPreviewCache.delete(key);
    textPreviewCache.set(key, b64);
    if (textPreviewCache.size > 16) textPreviewCache.delete(textPreviewCache.keys().next().value);
}

function attachFilePreview(wrap, source, ref, name, ext, previewIsCurrent) {
    const kind = previewKind(ext);
    wrap.textContent = t("chat.loadingFile", { name });
    const cacheKey = kind === "text" ? source.previewKey?.(ref) || "" : "";
    const cached = cacheKey ? textPreviewCache.get(cacheKey) : undefined;
    (cached !== undefined ? Promise.resolve(cached) : sharedPreviewDownload(source, ref, previewIsCurrent)).then((b64) => {
        if (cacheKey && cached === undefined && b64 && b64.length <= TEXT_MAX_B64) rememberTextPreview(cacheKey, b64);
        if (!previewIsCurrent()) return;
        wrap.textContent = "";
        const chip = downloadChip(source, ref, name, "");
        if (!b64 || b64.length > (kind === "text" ? TEXT_MAX_B64 : INLINE_MAX_B64)) {
            wrap.appendChild(chip);
            return;
        }
        if (kind === "audio") {
            const audio = document.createElement("audio");
            audio.className = "msg-audio";
            audio.controls = true;
            audio.preload = "metadata";
            audio.src = `data:${AUDIO_MIME[ext]};base64,${b64}`;
            audio.title = name;
            wrap.append(audio, chip);
            return;
        }
        const text = decodeTextPreview(b64);
        if (!text) {
            wrap.appendChild(chip); // binary despite its extension
            return;
        }
        const pre = document.createElement("pre");
        pre.className = "msg-text-file";
        pre.setAttribute("aria-label", t("chat.filePreview", { name }));
        wrap.appendChild(pre);
        // A message refresh (edit, reaction) rebuilds the row: a preview the
        // user expanded stays expanded.
        const expandKey = source.previewKey?.(ref) || "";
        if (text.truncated && expandKey && expandedTextPreviews.has(expandKey)) {
            pre.textContent = text.text;
            pre.classList.add("expanded");
        } else {
            pre.textContent = text.head;
        }
        if (text.truncated && !pre.classList.contains("expanded")) {
            const more = document.createElement("button");
            more.type = "button";
            more.className = "msg-text-more";
            more.textContent = t("chat.showAllLines", { count: text.lines });
            more.onclick = () => {
                if (!previewIsCurrent()) return;
                pre.textContent = text.text;
                pre.classList.add("expanded");
                if (expandKey) rememberExpandedPreview(expandKey);
                more.remove();
            };
            wrap.appendChild(more);
        }
        wrap.appendChild(chip);
    }).catch((err) => {
        if (!previewIsCurrent()) return;
        wrap.textContent = "";
        wrap.appendChild(downloadChip(source, ref, name, String(err).includes("too large to preview") ? t("chat.tooLargePreview") : ""));
    });
}

// (647) Attachment actions: save, open full size (loaded images and videos)
// and copy the file name. Inside a message with its own context menu they are
// added to the top of that menu (quick reactions stay one right-click away);
// elsewhere the attachment opens a menu of its own.
function mountAttachmentMenu(wrap, source, ref, name) {
    wrap.dataset.attachment = "true";
    wrap.attachmentActions = () => {
        if (!source.saveCurrent()) return [];
        const actions = [{ label: t("chat.attachmentSave"), run: async () => {
            try {
                const path = await source.save(ref, name);
                if (path && source.saveCurrent()) V().toast(t("chat.saved", { name }));
            } catch (e) {
                if (source.saveCurrent()) V().toast(t("chat.saveFailed", { error: String(e) }), "warn");
            }
        } }];
        const media = wrap.querySelector("img.msg-img, video.msg-video");
        if (media) actions.push({ label: t("chat.attachmentOpen"), run: () => openLightbox(media) });
        actions.push({ label: t("chat.attachmentCopyName"), run: () => { void copyToClipboard(name, { success: t("chat.attachmentNameCopied") }); } });
        return actions;
    };
    const openMenu = event => {
        if (wrap.closest('.msg[aria-haspopup="menu"]')) return; // the message menu includes these actions
        event.preventDefault();
        event.stopPropagation();
        const actions = wrap.attachmentActions();
        if (!actions.length) return;
        closeReactStrip();
        const menu = document.createElement("div");
        menu.className = "ctx-menu attachment-context-menu";
        menu.setAttribute("aria-label", t("chat.attachmentMenu", { name }));
        appendContextActions(menu, actions, () => wrap.isConnected && source.saveCurrent());
        mountContextMenu(menu, { trigger: wrap.querySelector("button, img, video") || wrap, x: event.clientX, y: event.clientY });
    };
    wrap.addEventListener("contextmenu", openMenu);
    wrap.addEventListener("keydown", event => { if (contextMenuKey(event)) openMenu(event); });
}

// appendContextActions adds { label, run } items that close the menu first and
// run only while current() still holds.
function appendContextActions(menu, actions, current) {
    for (const action of actions) {
        const button = document.createElement("button");
        button.type = "button";
        button.className = "ctx-action";
        button.textContent = action.label;
        button.onclick = event => {
            event.stopPropagation();
            const live = menu.isConnected && current();
            closeContextMenu(menu, true);
            if (live) action.run();
        };
        menu.append(button);
    }
}

// chatAttachmentSource binds channel and DM attachments (scope 0) to the chat
// view that rendered them. Private groups supply their own source with the
// same shape, bound to their folder-scoped storage and workspace view.
function chatAttachmentSource(chID) {
    const previewScope = captureScope(() => readInlineAttachmentScope(chID));
    const saveScope = captureScope(() => readAttachmentSaveScope(chID));
    return {
        download: ref => app().DownloadChatAttachmentForTab(previewScope.tabID, chID, ref.storage, ref.key),
        previewKey: ref => JSON.stringify([previewScope, chID, ref.storage, ref.key]),
        previewCurrent: wrap => inlineAttachmentScopeIsCurrent(previewScope, wrap),
        save: (ref, name) => app().SaveChatAttachmentForTab(saveScope.tabID, chID, ref.storage, ref.key, name),
        saveCurrent: () => attachmentSaveScopeIsCurrent(saveScope),
    };
}

// renderSharedRichText renders a message body through the exact pipeline of
// channel and DM rows: escaped markdown with autolinks and remote GIF/image
// embeds, server emoji, mentions and encrypted [file:...] attachments with
// inline image/GIF/video previews. Callers handle voice messages first.
export function renderSharedRichText(container, text, source) {
    setPreviewConversation(container, "private");
    const parts = String(text ?? "").split(/\[file:([^\]]+)\]/);
    let html = "";
    for (let i = 0; i < parts.length; i += 2) html += renderMarkdown(parts[i]);
    container.innerHTML = applyCustomEmoji(html);
    markMentions(container);
    for (let i = 1; i < parts.length; i += 2) attachFileRef(container, null, parts[i], source);
}

// bindSharedLinks gives another message surface the chat log's link policy:
// links open through the native browser, never by navigating the webview, and
// hovering shows the same privacy-preserving preview card.
export function bindSharedLinks(root) {
    root.addEventListener("click", (e) => {
        const link = e.target.closest(".md-link");
        if (!link || !root.contains(link)) return;
        e.preventDefault();
        const url = link.getAttribute("data-url");
        if (url) void openExternalURL(url).catch(() => {});
    });
    bindLinkCardHover(root);
}

// downloadChip builds the "📎 name" button. ref carries the attachment key,
// which is read straight into the Go call and never written to the DOM. Native
// Go saves the decrypted bytes, so an attachment never becomes a base64 data
// URL or plaintext buffer in the JavaScript download path.
function downloadChip(source, ref, name, suffix) {
    const b = document.createElement("button");
    b.className = "file-chip";
    // The Messages view (arctic-dm.css) draws this as a file card; the meta
    // line stays display:none elsewhere, so the accessible name is unchanged.
    const glyph = document.createElement("span");
    glyph.className = "file-chip-icon";
    glyph.textContent = "📎";
    const label = document.createElement("span");
    label.className = "file-chip-name";
    label.textContent = name + suffix;
    // The size comes from the sealed reference; references without metadata
    // (older senders) show none. Outside the Messages view it follows the
    // name; inside, the card's meta line carries it.
    const text = fileCardText(name, ref.meta);
    const meta = document.createElement("span");
    meta.className = "file-chip-meta";
    meta.textContent = text.meta;
    b.append(glyph, " ", label);
    if (text.size) {
        const size = document.createElement("span");
        size.className = "file-chip-size";
        size.textContent = " · " + text.size;
        b.append(size);
    }
    b.append(meta);
    b.title = text.title;
    b.onclick = async () => {
        if (!b.isConnected || b.disabled || !source.saveCurrent()) return;
        b.disabled = true;
        try {
            const path = await source.save(ref, name);
            if (!source.saveCurrent()) return;
            if (path) V().toast(t("chat.saved", { name }));
        } catch (e) {
            if (source.saveCurrent()) V().toast(t("chat.saveFailed", { error: String(e) }), "warn");
        } finally {
            if (source.saveCurrent() && b.isConnected) b.disabled = false;
        }
    };
    return b;
}

// Media owns the single-player lifecycle; attachment loading stays here.
function openLightbox(node) {
    return openChatMediaLightbox(node);
}

export { ATTACH_MAX_BYTES, attachFileRef, expandedTextPreviews, textPreviewCache, appendContextActions };
