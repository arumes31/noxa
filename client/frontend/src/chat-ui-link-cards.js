import { previewConversationFor } from "./preview-privacy.js";
import { blockedPreviewPlaceholder, resolvePreviewImage } from "./preview-source-policy.js";
import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { youtubeVideo } from "./youtube-previews.js";
import { xPost } from "./x-previews.js";
import { videoPortal } from "./video-portal-previews.js";
import { V } from "./chat-ui.js";
import { readExportScope, exportScopeIsCurrent } from "./chat-ui-helpers.js";

// ---------------------------------------------------------------------------
// Link preview cards (94)
// ---------------------------------------------------------------------------
// Metadata and raster thumbnails are fetched by the connected server only.

const linkCards = new Map(); // url -> {title: string | null}
const LINK_CARDS_MAX = 200;
let linkCardEl = null;
let linkCardTimer = null;
let linkCardGeneration = 0;
let linkCardRequest = null;
let linkCardAnchor = null;
let linkCardObserver = null;

function closeLinkCard() {
    linkCardGeneration++;
    linkCardRequest?.abort();
    linkCardRequest = null;
    linkCardAnchor = null;
    linkCardObserver?.disconnect();
    linkCardObserver = null;
    if (linkCardTimer) {
        clearTimeout(linkCardTimer);
        linkCardTimer = null;
    }
    if (linkCardEl) {
        linkCardEl.remove();
        linkCardEl = null;
    }
}

async function linkPreview(url, controller) {
    if (linkCards.has(url)) return linkCards.get(url);
    let card = { title: null, desc: null, image: null };
    let fetched = false;
    const owner = captureScope(readExportScope);
    try {
        const data = await window.go.main.App.LinkPreviewForTab(owner.tabID, url);
        if (data) {
            // (181) Only server-transcoded bytes become an <img src>; a
            // third-party URL is shown as a visible blocked marker instead.
            const image = resolvePreviewImage(data);
            card = { title: data.title, desc: data.description, image: image.src, imageBlocked: image.blocked, imageHost: image.host };
            if (image.blocked) {
                card.blockedLabel = t("midnight.previewBlocked");
                card.blockedTitle = t("midnight.previewBlockedHelp", { host: image.host || t("midnight.previewBlockedUnknownHost") });
            }
        }
        fetched = true;
    } catch { /* unavailable: domain-only card, never a direct HTTP fallback */ }
    // A failure (e.g. "link preview busy") shows a domain-only card now and is retried next time.
    if (fetched && !controller.signal.aborted && exportScopeIsCurrent(owner)) {
        linkCards.set(url, card);
        // Thumbnails are data URLs; keep the newest 200 like the PWA does.
        if (linkCards.size > LINK_CARDS_MAX) linkCards.delete(linkCards.keys().next().value);
    }
    return card;
}

function bindLinkCardHover(root) {
    root.addEventListener("mouseover", (event) => {
        const link = event.target.closest(".md-link");
        if (link && root.contains(link) && link !== linkCardAnchor) scheduleLinkCard(link);
    });
    root.addEventListener("mouseout", (event) => {
        const link = event.target.closest(".md-link");
        if (link && !link.contains(event.relatedTarget)) closeLinkCard();
    });
}

function initLinkCardDismissal() {
    window.addEventListener("scroll", closeLinkCard, true);
    window.addEventListener("resize", closeLinkCard);
    window.addEventListener("blur", closeLinkCard);
    document.addEventListener("mouseleave", closeLinkCard);
    document.addEventListener("pointerdown", closeLinkCard, true);
    document.addEventListener("mousemove", event => {
        if (linkCardAnchor && !linkCardAnchor.contains(event.target)) closeLinkCard();
    });
    document.addEventListener("visibilitychange", () => { if (document.hidden) closeLinkCard(); });
    document.addEventListener("keydown", event => { if (event.key === "Escape") closeLinkCard(); });
}

function scheduleLinkCard(linkEl) {
    closeLinkCard();
    const settings = V().state.settings || {};
    if (settings.link_previews === false || previewConversationFor(linkEl) !== "channel") return;
    const url = linkEl.getAttribute("data-url");
    if (!url || youtubeVideo(url)) return;
    const video = videoPortal(url);
    if (video && [...(linkEl.closest(".msg-text")?.querySelectorAll(".video-portal-preview") || [])].some(card => card.dataset.portalKey === video.key)) return;
    const post = xPost(url);
    if (post && linkEl.closest(".msg-text")?.querySelector(`.x-post-preview[data-post-id="${post.id}"]`)) return;
    const generation = linkCardGeneration;
    linkCardAnchor = linkEl;
    // Chat rerenders can remove/hide a hovered link without a mouseout event.
    linkCardObserver = new MutationObserver(() => {
        if (!linkEl.isConnected || !linkEl.getClientRects().length) closeLinkCard();
    });
    linkCardObserver.observe(document, { childList: true, subtree: true });
    // Watch visibility on this link's ancestors without observing unrelated
    // per-frame style changes (for example microphone meters) across the app.
    for (let node = linkEl; node; node = node.parentElement) {
        linkCardObserver.observe(node, { attributes: true, attributeFilter: ["hidden", "class", "style"] });
    }
    linkCardTimer = setTimeout(async () => {
        linkCardTimer = null;
        if (previewConversationFor(linkEl) !== "channel") return;
        const controller = new AbortController();
        linkCardRequest = controller;
        let domain = url;
        try {
            domain = new URL(url).host;
        } catch { /* show the raw URL */ }
        const card = await linkPreview(url, controller);
        if (generation !== linkCardGeneration || !linkEl.isConnected ||
            !linkEl.matches(":hover") || !linkEl.getClientRects().length) return;
        linkCardRequest = null;
        linkCardEl = document.createElement("div");
        linkCardEl.className = "link-card";
        if (card.image) {
            const im = document.createElement("img");
            im.className = "link-card-img";
            im.src = card.image;
            im.onerror = () => im.remove();
            linkCardEl.appendChild(im);
        } else if (card.imageBlocked) {
            // Labels were translated in linkPreview(); `t` is shadowed below.
            const marker = blockedPreviewPlaceholder(document, {
                label: card.blockedLabel, title: card.blockedTitle, className: "link-card-blocked", host: card.imageHost,
            });
            if (marker) linkCardEl.appendChild(marker);
        }
        const t = document.createElement("div");
        t.className = "link-card-title";
        t.textContent = card.title || domain;
        linkCardEl.appendChild(t);
        if (card.desc) {
            const ds = document.createElement("div");
            ds.className = "link-card-desc";
            ds.textContent = card.desc;
            linkCardEl.appendChild(ds);
        }
        const d = document.createElement("div");
        d.className = "link-card-domain";
        d.textContent = card.title ? domain : url;
        linkCardEl.appendChild(d);
        const r = linkEl.getBoundingClientRect();
        linkCardEl.style.left = Math.min(r.left, window.innerWidth - 300) + "px";
        linkCardEl.style.top = Math.max(8, r.top - 64) + "px";
        document.body.appendChild(linkCardEl);
    }, 350);
}

export { linkCards, closeLinkCard, linkPreview, bindLinkCardHover, initLinkCardDismissal };
